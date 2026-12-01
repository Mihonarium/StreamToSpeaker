//! Geometry from the painter, hit targets from the flyout, expectations from
//! the model. Drive egui with the same pointer and keyboard events as a window.
use egui::{pos2, vec2, Event, Key, Modifiers, Pos2, Rect, Shape};
use stream_to_speaker::{
    model::{
        panel::*,
        samples::{self, Sample},
        Command,
    },
    surface::panel::{show, Control, Drawn, PanelUi, WIDTH},
    ui::{preview, theme::Mode},
};

const MAX_TEXT_SCALE: f32 = 2.25;
const SCALES: [f32; 6] = [1.0, 1.25, 1.5, 1.75, 2.0, MAX_TEXT_SCALE];

struct Text {
    words: String,
    rect: Rect,
    rows: Vec<String>,
    /// Each row where it is drawn: a link can follow a paragraph's last,
    /// shorter row.
    row_rects: Vec<Rect>,
    cut: bool,
}
struct Frame {
    out: Drawn,
    tree: Option<egui::accesskit::TreeUpdate>,
    texts: Vec<Text>,
    focused: Vec<String>,
    circles: Vec<Pos2>,
    shapes: Vec<Shape>,
}
struct Window {
    ctx: egui::Context,
    view: Panel,
    state: PanelUi,
    scale: f32,
    native_scale: f32,
    frame: u32,
    cap: f32,
}
fn collect(shape: &Shape, texts: &mut Vec<Text>, circles: &mut Vec<Pos2>) {
    match shape {
        Shape::Vec(v) => v.iter().for_each(|s| collect(s, texts, circles)),
        Shape::Text(t) if !t.galley.text().trim().is_empty() => texts.push(Text {
            words: t.galley.text().into(),
            rect: t.galley.rect.translate(t.pos.to_vec2()),
            rows: t.galley.rows.iter().map(|r| r.text()).collect(),
            row_rects: t.galley.rows.iter().map(|r| r.rect.translate(t.pos.to_vec2())).collect(),
            cut: t.galley.elided,
        }),
        Shape::Circle(c) if (3.0..=5.0).contains(&c.radius) => circles.push(c.center),
        _ => {}
    }
}
impl Window {
    fn new(s: &Sample, scale: f32) -> Self {
        // The regular headless suite uses the app's built-in font stack.
        // PANEL_PREVIEW_FONTS runs these checks with fonts from that directory, such as Windows’ own.
        static FONTS: std::sync::OnceLock<egui::FontDefinitions> = std::sync::OnceLock::new();
        let fonts = FONTS
            .get_or_init(|| match std::env::var_os("PANEL_PREVIEW_FONTS") {
                Some(dir) => preview::fonts_from_dir(std::path::Path::new(&dir)),
                None => stream_to_speaker::fonts::definitions(&[], &mut |_| None).0,
            })
            .clone();
        let ctx = preview::context(fonts, Mode::Light);
        // At the largest Windows text size, enlarge the UI on a 100% display.
        let native_scale = if scale == MAX_TEXT_SCALE {
            ctx.set_zoom_factor(scale);
            1.0
        } else {
            scale
        };
        Self {
            ctx,
            view: panel(&s.scene),
            scale,
            native_scale,
            state: PanelUi::default(),
            frame: 0,
            // The long lists as on a display that leaves them 640 points.
            cap: if s.name.starts_with("many-speakers") || s.name.starts_with("thirty-") { 640.0 } else { f32::INFINITY },
        }
    }
    fn frame(&mut self, events: Vec<Event>) -> Frame {
        self.frame += 1;
        let mut input = preview::input(vec2(WIDTH, 1800.0), self.native_scale, self.frame as f64 * 0.05);
        input.events = events;
        let mut drawn = None;
        let output = self.ctx.run(input, |ctx| {
            assert_eq!(ctx.pixels_per_point(), self.scale);
            egui::CentralPanel::default()
                .frame(egui::Frame::none())
                .show(ctx, |ui| {
                    drawn = Some(show(ui, &self.view, &mut self.state, self.cap));
                });
        });
        let focused = output
            .platform_output
            .events
            .iter()
            .filter_map(|event| match event {
                egui::output::OutputEvent::FocusGained(info) => info.label.clone(),
                _ => None,
            })
            .collect();
        let mut circles = vec![];
        let mut texts = vec![];
        // What can be seen: a row scrolled out of the list's view is drawn,
        // clipped away.
        for s in output.shapes.iter().filter(|s| s.clip_rect.intersects(s.shape.visual_bounding_rect())) {
            collect(&s.shape, &mut texts, &mut circles);
        }
        let shapes: Vec<_> = output.shapes.into_iter().map(|s| s.shape).collect();
        Frame {
            out: drawn.unwrap(),
            tree: output.platform_output.accesskit_update,
            texts,
            focused,
            circles,
            shapes,
        }
    }
    fn settle(&mut self) -> Frame {
        self.frame(vec![]);
        self.frame(vec![]);
        self.frame(vec![])
    }
    fn click(&mut self, at: Pos2) -> Vec<Command> {
        [
            vec![Event::PointerMoved(at)],
            vec![press(at, true)],
            vec![press(at, false)],
        ]
        .into_iter()
        .flat_map(|ev| self.frame(ev).out.commands)
        .collect()
    }
}
fn press(at: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}
fn each(test: impl FnMut(&str, &mut Window)) {
    each_at(&SCALES, test);
}

fn each_at(scales: &[f32], mut test: impl FnMut(&str, &mut Window)) {
    for s in samples::all() {
        for &scale in scales {
            test(s.name, &mut Window::new(&s, scale));
        }
    }
}
fn named(name: &str, scale: f32) -> Window {
    Window::new(
        &Sample {
            name: "",
            scene: samples::named(name),
        },
        scale,
    )
}
fn spoken(a: &Act) -> &str {
    a.spoken.as_deref().unwrap_or(&a.label)
}
fn get<'a>(f: &'a Frame, name: &str) -> &'a Control {
    f.out
        .controls
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("missing control {name}"))
}
fn small_diff(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1.0
}

/// The parts drawn, in order: the notice line's only while there is one.
fn parts(f: &Frame) -> Vec<Rect> {
    f.out.parts.into_iter().filter(|r| r.is_positive()).collect()
}
#[test]
fn part_heights_and_dividers() {
    each(|name, h| {
        let f = h.settle();
        let [place, _, about, notice, links] = f.out.parts;
        assert_eq!(place.height(), 116.0, "{name}");
        assert_eq!(links.height(), 44.0, "{name}");
        if h.cap.is_finite() {
            // Where the list scrolls, the part about the place is as tall as
            // what it shows (as tall as ever while a row connects), and
            // what whole rows leave goes to it.
            assert!(about.height() > 0.0 && about.height() < 232.0, "{name} at {}: {}", h.scale, about.height());
        } else if matches!(&h.view.about, About::Delay(d) if d.reset.is_some() || d.offer.is_some() || d.recovery.is_some()
            || matches!(&d.head, DelayHead::Ways { lines, .. } if lines.len() > 2 || lines.iter().any(|l| !l.history.is_empty()))) {
            // These controls may extend the usual part. Every control must stay inside it.
            assert!(about.height() >= 192.0);
            for rect in buttons(&h.view, &f).into_iter().filter(|r| about.contains(r.center())) {
                assert!(about.expand(0.6).contains_rect(rect), "{name}");
            }
        } else {
            assert_eq!(about.height(), 192.0, "{name} at {}", h.scale);
        }
        // A notice reserves one line per row of text and, if needed, one for its link.
        assert_eq!(notice.is_positive(), h.view.notice.is_some(), "{name}");
        if let Some(n) = &h.view.notice {
            let words = f.texts.iter().find(|t| t.words == n.text).unwrap();
            let rows = words.rows.len() as f32;
            let extra = n.link.as_ref().is_some_and(|a| {
                let link = get(&f, spoken(a));
                link.rect.center().y > words.row_rects.last().unwrap().bottom()
            });
            let y = |a: &Act| get(&f, spoken(a)).rect.center().y;
            let links: Vec<_> = n.link.iter().chain(&n.other_links).map(y).collect();
            let wraps = links.windows(2).filter(|ys| ys[1] > ys[0] + 1.0).count();
            assert_eq!(notice.height(), 26.0 + 18.0 * (rows + f32::from(extra)) + wraps as f32 * 24.0, "{name}");
        }
        let parts = parts(&f);
        for pair in parts.windows(2) {
            assert_eq!(pair[0].bottom() + 1.0, pair[1].top(), "{name}");
        }
        let divider = stream_to_speaker::ui::theme::Theme::of(&h.ctx).c.divider;
        let pixel = |y: f32| (y * h.scale).round() / h.scale;
        let rules: Vec<_> = f
            .shapes
            .iter()
            .filter_map(|shape| match shape {
                Shape::Rect(r) if r.fill == divider && r.rect.width() > WIDTH - 1.0 => Some(r.rect),
                _ => None,
            })
            .filter(|r| parts.iter().any(|p| (r.top() - pixel(p.bottom())).abs() < 0.001))
            .collect();
        assert_eq!(rules.len(), parts.len() - 1, "{name} at {}", h.scale);
        for (rule, part) in rules.iter().zip(&parts) {
            assert!((rule.top() - pixel(part.bottom())).abs() < 0.001);
            assert!((rule.bottom() - pixel(part.bottom() + 1.0)).abs() < 0.001);
        }
        for r in &parts {
            assert_eq!(r.width(), 382.0);
        }
        if h.cap.is_finite() {
            assert_eq!(links.bottom() - place.top(), h.cap, "{name}");
            assert!(f.out.natural_height > h.cap, "{name}");
        } else {
            assert_eq!(links.bottom() - place.top(), f.out.natural_height, "{name}");
        }
    });
}

// Enumerate independently of the renderer, including disabled actions and twins.
fn expected(p: &Panel, tab: bool) -> Vec<(String, bool, Option<Command>)> {
    let mut v = vec![];
    let action = |a: &Act, enabled| {
        (
            spoken(a).into(),
            enabled,
            Some(a.command.clone()).filter(|_| enabled),
        )
    };
    if let Some(vol) = &p.place.volume {
        let owner = vol.owner.clone().filter(|_| !vol.dimmed);
        v.push((
            vol.mute_spoken.clone(),
            owner.is_some(),
            owner.clone().map(|owner| Command::SetMuted {
                owner,
                muted: !vol.muted,
            }),
        ));
        v.push((vol.spoken.clone(), owner.is_some(), None));
    }
    if let Some(a) = &p.place.state.link {
        v.push(action(a, true));
    }
    let pc = &p.list.this_pc;
    if !tab || pc.marked {
        v.push((
            pc.spoken.clone(),
            tab || pc.command.is_some(),
            pc.command.clone(),
        ));
    }
    if !tab {
        for r in &pc.outputs {
            v.push((r.spoken.clone(), true, Some(r.command.clone())));
        }
    }
    let row = |v: &mut Vec<_>, r: &Row| {
        if !tab || r.marked {
            v.push((
                r.spoken.clone(),
                tab || r.command.is_some(),
                r.command.clone(),
            ));
            if let Some(a) = &r.link {
                v.push(action(a, true));
            }
            v.push(action(&r.gear, true));
        }
    };
    for r in &p.list.rows {
        row(&mut v, r);
    }
    if let Some(a) = p.list.search.as_ref().and_then(|s| s.link.as_ref()) {
        v.push(action(a, true));
    }
    match &p.about {
        About::Delay(d) => {
            if let DelayHead::Ways { lines, .. } = &d.head {
                for w in lines {
                    v.push((
                        w.spoken.clone(),
                        !d.dimmed && if tab { w.chosen } else { w.chosen || w.command.is_some() },
                        w.command.clone().filter(|_| !d.dimmed),
                    ));
                    if let Some(a) = &w.connecting {
                        v.push(action(a, true));
                    }
                }
            }
            if let Some((_, a)) = &d.recovery { v.push(action(a, true)); }
            for r in &d.rows {
                for a in [&r.small, &r.large] {
                    v.push(action(a, r.enabled && !d.dimmed));
                }
            }
            for a in d.offer.iter().chain(&d.reset) { v.push(action(a, true)); }
        }
        About::Note(n) => {
            for a in [&n.button, &n.close].into_iter().flatten() {
                v.push(action(a, true));
            }
        }
        About::Question(q) => {
            v.push(action(&q.yes, true));
            v.push(action(&q.no, true));
        }
        About::Line { link: Some(a), .. } | About::Search(SearchLine { link: Some(a), .. }) => v.push(action(a, true)),
        _ => {}
    }
    if let Some(n) = &p.notice {
        for a in n.link.iter().chain(&n.other_links) { v.push(action(a, true)); }
        if let Some(a) = &n.close {
            v.push(action(a, true));
        }
    }
    for a in &p.links {
        v.push(action(a, true));
    }
    v
}
#[test]
fn every_hit_target_sends_its_own_command() {
    each(|name, h| {
        let f = h.settle();
        // Each click in a panel as it opened: a click on a speaker's row
        // where the list scrolls opens the part under the list, which may
        // cover the rows after it.
        let fresh = |h: &Window| {
            let mut w = Window::new(&Sample { name: "", scene: samples::named(name) }, h.scale);
            w.view = h.view.clone();
            w.cap = h.cap;
            w.settle();
            w
        };
        let expected = expected(&h.view, false);
        // A long list shows the rows that fit; the others are reached by
        // scrolling (`every_speaker_is_reached_by_scrolling_alone`).
        let expected: Vec<_> = expected
            .into_iter()
            .filter(|(label, ..)| !h.cap.is_finite() || f.out.controls.iter().any(|c| &c.name == label))
            .collect();
        assert_eq!(f.out.controls.len(), expected.len(), "{name}");
        for (c, (label, enabled, cmd)) in f.out.controls.iter().zip(expected) {
            assert_eq!(
                (&c.name, c.enabled, &c.command),
                (&label, enabled, &cmd),
                "{name}"
            );
            // The slider's command depends on where the pointer lands.
            let mut cmd = cmd;
            if let Some(v) = h
                .view
                .place
                .volume
                .as_ref()
                .filter(|v| enabled && v.spoken == label)
            {
                if (i32::from(v.level) - 50).abs() > 3 && v.limit.unwrap_or(100).min(50) != v.level
                {
                    cmd = Some(Command::SetVolume {
                        owner: v.owner.clone().unwrap(),
                        level: v.limit.unwrap_or(100).min(50),
                    });
                }
            }
            assert_eq!(
                fresh(h).click(c.rect.center()),
                cmd.into_iter().collect::<Vec<_>>(),
                "{name}, {label} at {:?}",
                c.rect
            );
        }
    });
}

fn buttons(p: &Panel, f: &Frame) -> Vec<Rect> {
    let acts: Vec<_> = match &p.about {
        About::Delay(d) => d.rows.iter().flat_map(|r| [&r.small, &r.large]).collect(),
        About::Note(n) => n.button.iter().collect(),
        About::Question(q) => vec![&q.yes, &q.no],
        _ => vec![],
    };
    acts.into_iter().map(|a| get(f, spoken(a)).rect).collect()
}
#[test]
fn control_columns_and_amount_rows() {
    each(|name, h| {
        let f = h.settle();
        let p = &h.view;
        let plate = |r: Rect| assert_eq!((r.left(), r.right()), (4.0, 378.0), "{name} {r:?}");
        let pixel = |x: f32| (x * h.scale).round() / h.scale;
        let side = |r: Rect| {
            assert_eq!(
                (r.center().x, r.size()),
                (358.0, vec2(32.0, 32.0)),
                "{name}"
            )
        };
        if let Some(v) = &p.place.volume {
            assert_eq!(get(&f, &v.mute_spoken).rect.center().x, 24.0);
        }
        let pc = &p.list.this_pc;
        plate(get(&f, &pc.spoken).rect);
        for r in pc.outputs.iter().filter(|r| f.out.controls.iter().any(|c| c.name == r.spoken)) {
            plate(get(&f, &r.spoken).rect);
        }
        for r in p.list.rows.iter().filter(|r| f.out.controls.iter().any(|c| c.name == r.spoken)) {
            plate(get(&f, &r.spoken).rect);
            side(get(&f, &r.gear.label).rect);
        }
        if let Some(n) = &p.notice {
            // The link on the text column or after the words; the × on the
            // action column, on the first line's axis.
            let link = n.link.as_ref().map(|a| get(&f, spoken(a)).rect);
            let line = f.out.parts[3];
            assert!(link.is_none_or(|r| r.left() >= 45.5 && r.right() <= line.left() + 366.5), "{name} {link:?}");
            if let Some(a) = &n.close {
                let close = get(&f, spoken(a)).rect;
                side(close);
                assert!(link.is_none_or(|r| r.right() <= close.left()), "{name}: the link runs under the ×");
                assert!((close.center().y - (line.top() + 22.0)).abs() <= 1.0, "{name}");
            }
        }
        let b = buttons(p, &f);
        match &p.about {
            About::Delay(_) if !b.is_empty() => {
                for (i, r) in b.iter().enumerate() {
                    assert!((r.width() - 56.0).abs() < 0.001 && (r.height() - 28.0).abs() < 0.001);
                    assert!((r.right() - pixel([304.0, 366.0][i % 2])).abs() < 0.001);
                }
                assert_eq!(b[0].top(), b[1].top());
                assert_eq!(b[2].top(), b[3].top());
                assert!((b[2].top() - b[0].bottom() - 12.0).abs() < 0.001);
            }
            About::Note(n) => {
                if !b.is_empty() {
                    assert!(
                        (b[0].left() - pixel(46.0)).abs() < 0.001
                            && (b[0].height() - 32.0).abs() < 0.001
                    );
                }
                if let Some(a) = &n.close {
                    side(get(&f, spoken(a)).rect);
                }
            }
            About::Question(_) => {
                assert!((b[0].left() - pixel(46.0)).abs() < 0.001);
                assert!(b.iter().all(|r| (r.height() - 32.0).abs() < 0.001));
                assert_eq!(b[0].top(), b[1].top());
                assert!((b[1].left() - b[0].right() - 8.0).abs() < 0.001);
            }
            _ => {}
        }
    });
}
#[test]
fn text_runs_share_the_grid() {
    each(|name, h| {
        let f = h.settle();
        let b = buttons(&h.view, &f);
        let mut starts = vec![16.0, 46.0];
        // A stacked status starts after its warning mark.
        if h.view.list.rows.iter().any(|row| row.mark.is_some() && f.out.controls.iter().any(|c| c.name == row.spoken && c.rect.height() >= 48.0)) { starts.push(66.0); }
        if let About::Delay(DelayControls {
            head: DelayHead::Ways { lines, .. },
            ..
        }) = &h.view.about
        {
            let font = stream_to_speaker::ui::theme::Theme::of(&h.ctx).font(13.0);
            let widest = lines
                .iter()
                .map(|w| {
                    h.ctx.fonts(|fonts| {
                        fonts
                            .layout_no_wrap(w.name.clone(), font.clone(), egui::Color32::WHITE)
                            .size()
                            .x
                            .ceil()
                    })
                })
                .fold(50.0, f32::max);
            starts.push(46.0 + widest + 8.0);
        }
        let mut fragments: Vec<_> = f
            .texts
            .iter()
            .filter(|t| {
                !b.iter().any(|r| r.contains(t.rect.center()))
                    && !matches!(&h.view.about, About::Delay(d) if d.offer.as_ref().is_some_and(|a| a.label == t.words))
                    && !(f.out.parts[4].contains(t.rect.center())
                        && t.words == h.view.links[1].label)
                    // The notice line's link follows its words, on their
                    // last line where it fits.
                    && !(f.out.parts[3].contains(t.rect.center())
                        && h.view.notice.as_ref().is_some_and(|n| n.link.iter().chain(&n.other_links).any(|a| t.words == a.label)))
            })
            .collect();
        fragments.sort_by(|a, b| a.rect.left().total_cmp(&b.rect.left()));
        while !fragments.is_empty() {
            let first = fragments.remove(0);
            let mut r = first.rect;
            let mut text = first.words.clone();
            while let Some(i) = fragments.iter().position(|t| {
                (t.rect.center().y - r.center().y).abs() <= 4.0
                    && t.rect.left() >= r.right() - 1.0
                    && t.rect.left() - r.right() <= 14.0
            }) {
                let t = fragments.remove(i);
                r = r.union(t.rect);
                text.push_str(&t.words);
            }
            assert!(
                starts.iter().any(|x| small_diff(*x, r.left()))
                    || (f.out.parts[3].contains(r.center())
                        && h.view.notice.as_ref().is_some_and(|n| n.close.is_some() && n.text == text)
                        && small_diff(38.0, r.left()))
                    || [236.0, 334.0, 366.0]
                        .iter()
                        .any(|x| small_diff(*x, r.right())),
                "{name}: {text:?} at {r:?}"
            );
        }
    });
}
fn clean(f: &Frame, p: &Panel, name: &str, orphans: bool) {
    let bounds = f.out.parts[0].union(f.out.parts[4]);
    let buttons = buttons(p, f);
    let ways_label = match &p.about {
        About::Delay(DelayControls {
            head: DelayHead::Ways { label, .. },
            ..
        }) => Some(label),
        _ => None,
    };
    for (i, t) in f.texts.iter().enumerate() {
        assert!(
            bounds.expand(0.6).contains_rect(t.rect),
            "{name} {:?} spills at {:?}",
            t.words,
            t.rect
        );
        for r in &buttons {
            if r.contains(t.rect.center()) {
                assert!(
                    r.expand(0.6).contains_rect(t.rect),
                    "{name}: {:?} spills from button",
                    t.words
                );
            }
        }
        for u in &f.texts[i + 1..] {
            let overlaps = t.row_rects.iter().any(|a| {
                u.row_rects.iter().any(|b| {
                    let overlap = a.intersect(*b);
                    overlap.width() > 1.0 && overlap.height() > 1.0
                })
            });
            assert!(
                !overlaps,
                "{name}: {:?} {:?} overlaps {:?} {:?}",
                t.words,
                t.rect,
                u.words,
                u.rect
            );
        }
        let names_twins = p.place.name.split_once(" (").is_some_and(|(_, suffix)|
            suffix.strip_suffix(')').is_some_and(|s| s.parse::<std::net::IpAddr>().is_ok()));
        if f.out.parts[..2].iter().any(|r| r.contains(t.rect.center()))
            || ways_label == Some(&t.words) && !names_twins
        {
            assert_eq!(t.rows.len(), 1, "{name}: {:?} wrapped", t.words);
        }
        if ways_label == Some(&t.words) && names_twins {
            assert!(!t.cut && t.rows.len() <= 2, "{name}: the full room and address fit");
        }
        if orphans && t.rows.len() > 1 && t.words.split_whitespace().count() >= 3 {
            assert!(
                t.rows.last().unwrap().split_whitespace().count() >= 2,
                "{name}: {:?}",
                t.rows
            );
        }
    }
}
/// The line under the place says what the sound does there, in one line:
/// a sentence that doesn't fit it loses its end.
#[test]
fn the_line_under_the_place_is_whole_in_every_sample() {
    let mut cut = Vec::new();
    each(|name, h| {
        let f = h.settle();
        let said = &h.view.place.state.text;
        if f.texts.iter().any(|t| &t.words == said && t.cut) {
            cut.push(format!("{name} at {}: {said}", h.scale));
        }
    });
    assert!(cut.is_empty(), "{cut:#?}");
}
#[test]
fn airplay_delay_controls_fit_at_three_hundred_percent() {
    for sample in samples::all().into_iter().filter(|s| s.name.contains("airplay") || s.name == "homepod-steady-only") {
        let mut window = Window::new(&sample, 3.0);
        let frame = window.settle();
        clean(&frame, &window.view, sample.name, true);
    }
}

#[test]
fn unknown_maker_way_rows_fit_from_100_to_300_percent() {
    for percent in (100..=300).step_by(25) {
        let mut window = named("airplay-upnp", percent as f32 / 100.0);
        let frame = window.settle();
        let about = frame.out.parts[2];
        for (name, delay) in [
            ("UPnP", "about 0.15 s delay"),
            ("AirPlay · Real time", "about 0.3 s delay"),
            ("AirPlay · Buffered", "about 2 s delay · cuts out less"),
        ] {
            let whole = |words: &str| {
                let t = frame.texts.iter().find(|t| t.words == words).unwrap_or_else(|| panic!("{percent}%: {words}"));
                assert!(!t.cut && t.rows.len() == 1 && about.contains_rect(t.rect), "{percent}%: {words}");
                t.rect
            };
            let (label, value) = (whole(name), whole(delay));
            assert!(label.right() < value.left() && label.y_range().contains(value.center().y));
        }
    }
}

#[test]
fn bounds_wrapping_and_truncation() {
    check_wrapping(&SCALES[..SCALES.len() - 1]);
}

#[test]
fn bounds_wrapping_and_truncation_at_windows_largest_text_size() {
    check_wrapping(&[1.0, MAX_TEXT_SCALE]);
}

#[test]
fn a_long_notice_can_save_a_line_without_covering_its_mark_or_close_button() {
    use stream_to_speaker::surface::grid;
    let mut h = named("listening-unknown", MAX_TEXT_SCALE);
    h.settle();
    let font = stream_to_speaker::ui::theme::Theme::of(&h.ctx).font(grid::SMALL);
    let word = (1..100).map(|n| "i".repeat(n)).find(|word| {
        let pair = format!("{word} {word}");
        let width = h.ctx.fonts(|f| f.layout_no_wrap(pair, font.clone(), egui::Color32::WHITE).size().x);
        (290.0..=300.0).contains(&width)
    }).unwrap();
    let text = [word.as_str(); 4].join(" ");
    let notice = h.view.notice.as_mut().unwrap();
    notice.text.clone_from(&text);
    let close = spoken(notice.close.as_ref().unwrap()).to_owned();
    let f = h.settle();
    let words = f.texts.iter().find(|t| t.words == text).unwrap();
    assert_eq!(words.rows.len(), 2);
    assert!(small_diff(words.rect.left(), grid::ICON + grid::RADIO / 2.0 + grid::TIGHT));
    assert!(words.rect.right() <= get(&f, &close).rect.left());
}

fn check_wrapping(scales: &[f32]) {
    let mut normal = Vec::new();
    each_at(scales, |name, h| {
        let f = h.settle();
        clean(&f, &h.view, name, true);
        // A name can retain one more grapheme at a different pixel scale.
        // Compare the full name and whether it needed cutting at each scale.
        let original = |t: &Text| {
            if let Some((left, right)) = t.words.split_once('…').filter(|(l, r)| !l.is_empty() && !r.is_empty()) {
                let names = std::iter::once(&h.view.place.name).chain(h.view.list.rows.iter().map(|r| &r.name))
                    .chain(h.view.list.this_pc.outputs.iter().map(|o| &o.name));
                if let Some(full) = names.into_iter().find(|n| n.starts_with(left) && n.ends_with(right)) {
                    return (full.clone(), true);
                }
            }
            (t.words.clone(), t.cut)
        };
        if h.scale == 1.0 {
            normal = f.texts.iter().map(|t| {
                let (words, cut) = original(t);
                (words, t.rows.len(), cut)
            }).collect();
        } else {
            assert_eq!(f.texts.len(), normal.len(), "{name} at {}", h.scale);
            for (t, (words, lines, cut)) in f.texts.iter().zip(&normal) {
                let (actual, elided) = original(t);
                assert_eq!(&actual, words, "{name} at {}", h.scale);
                assert!(
                    t.rows.len() <= *lines,
                    "{name} at {}: {words} gained a line",
                    h.scale
                );
                if !*cut && elided {
                    // With the preview fonts this name ends at 344 points at
                    // 175%. Office-style gear hit targets start at 342.
                    assert_eq!(
                        (name, h.scale, words.as_str()),
                        (
                            "long-names",
                            1.75,
                            "Bedroom HomePod Stereo Pair by the Window"
                        ),
                        "new ellipsis"
                    );
                    let row = h.view.list.rows.iter().find(|r| r.name == *words).unwrap();
                    let font = stream_to_speaker::ui::theme::Theme::of(&h.ctx).font(14.0);
                    let width = h.ctx.fonts(|fonts| {
                        fonts
                            .layout_no_wrap(words.clone(), font, egui::Color32::WHITE)
                            .size()
                            .x
                    });
                    assert!(t.rect.left() + width > get(&f, &row.gear.label).rect.left());
                }
            }
        }
        // Both amount labels fit their small buttons at the English sizes.
        if let About::Delay(d) = &h.view.about {
            for r in &d.rows {
                for a in [&r.small, &r.large] {
                    assert!(
                        f.texts
                            .iter()
                            .any(|t| get(&f, spoken(a)).rect.contains(t.rect.center())
                                && t.words == a.label
                                && !t.cut),
                        "{name}: {}",
                        a.label
                    );
                }
            }
        }
    });
}
fn longer(s: &mut String) {
    let extra = "x".repeat(s.chars().count().div_ceil(3));
    s.insert_str(s.find(' ').unwrap_or(s.len()), &extra);
}
fn longer_act(a: &mut Act) {
    longer(&mut a.label);
    if let Some(s) = &mut a.spoken {
        longer(s);
    }
}
fn longer_figure(f: &mut Figured) {
    for s in [&mut f.before, &mut f.figure, &mut f.after] {
        longer(s);
    }
}
fn longer_row(r: &mut Row) {
    longer(&mut r.name);
    longer(&mut r.spoken);
    for s in [&mut r.text, &mut r.tooltip].into_iter().flatten() {
        longer(s);
    }
    if let Some(a) = &mut r.link {
        longer_act(a);
    }
    longer_act(&mut r.gear);
}
fn lengthen(p: &mut Panel) {
    longer(&mut p.place.name);
    longer(&mut p.place.state.text);
    if let Some(s) = &mut p.place.output {
        longer(s);
    }
    if let Some(a) = &mut p.place.state.link {
        longer_act(a);
    }
    if let Some(v) = &mut p.place.volume {
        for s in [&mut v.number, &mut v.spoken, &mut v.mute_spoken] {
            longer(s);
        }
    }
    let pc = &mut p.list.this_pc;
    longer(&mut pc.name);
    longer(&mut pc.spoken);
    longer(&mut pc.output);
    if let Some(s) = &mut pc.tooltip {
        longer(s);
    }
    for o in &mut pc.outputs {
        longer(&mut o.name);
        longer(&mut o.tooltip);
        longer(&mut o.spoken);
    }
    for r in &mut p.list.rows {
        longer_row(r);
    }
    if let Some(n) = &mut p.notice {
        longer(&mut n.text);
        for a in n.link.iter_mut().chain(&mut n.other_links) { longer_act(a); }
        if let Some(a) = &mut n.close {
            longer_act(a);
        }
    }
    if let Some(s) = &mut p.list.search {
        longer(&mut s.text);
        if let Some(a) = &mut s.link {
            longer_act(a);
        }
    }
    match &mut p.about {
        About::Delay(d) => {
            match &mut d.head {
                DelayHead::One(f) => longer_figure(f),
                DelayHead::Ways { label, lines } => {
                    longer(label);
                    for w in lines {
                        longer(&mut w.name);
                        longer(&mut w.spoken);
                        w.history.iter_mut().for_each(longer);
                        longer_figure(&mut w.gives);
                        if let Some(a) = &mut w.connecting {
                            longer_act(a);
                        }
                    }
                }
            }
            if let Some((prefix, back)) = &mut d.recovery { longer(prefix); longer_act(back); }
            for a in d.offer.iter_mut().chain(&mut d.reset) { longer_act(a); }
            for r in &mut d.rows {
                longer(&mut r.question);
                longer(&mut r.verb);
                longer_act(&mut r.small);
                longer_act(&mut r.large);
            }
            if let Some(s) = &mut d.line {
                longer(s);
            }
        }
        About::Note(n) => {
            longer(&mut n.title);
            longer(&mut n.sentence);
            for a in [&mut n.button, &mut n.close].into_iter().flatten() {
                longer_act(a);
            }
        }
        About::Question(q) => {
            longer(&mut q.title);
            longer(&mut q.sentence);
            longer_act(&mut q.yes);
            longer_act(&mut q.no);
        }
        About::Line { text, link } | About::Search(SearchLine { text, link, .. }) => {
            longer(text);
            if let Some(a) = link {
                longer_act(a);
            }
        }
        About::Empty => {}
    }
    p.links.iter_mut().for_each(longer_act);
}
#[test]
fn translated_words_stay_in_their_rows_and_buttons() {
    each(|name, h| {
        lengthen(&mut h.view);
        let f = h.settle();
        clean(&f, &h.view, name, false);
    });
}
#[test]
fn volume_tracks_the_drag_and_obeys_owner_mute_and_limit() {
    for scale in SCALES {
        for name in [
            "kitchen-muted",
            "kitchen-volume-limit",
            "pc-plain",
            "pc-no-output",
            "music-assistant-playing",
        ] {
            let mut h = named(name, scale);
            let f = h.settle();
            let v = h.view.place.volume.clone().unwrap();
            let mute = get(&f, &v.mute_spoken).rect.center();
            assert_eq!(
                h.click(mute),
                v.owner
                    .clone()
                    .map(|owner| Command::SetMuted {
                        owner,
                        muted: !v.muted
                    })
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            let track = get(&f, &v.spoken).rect;
            let y = track.center().y;
            let start = pos2(46.0, y);
            h.frame(vec![Event::PointerMoved(start)]);
            let down = h.frame(vec![press(start, true)]);
            let expected = v
                .owner
                .clone()
                .filter(|_| !v.dimmed && v.level != 0)
                .map(|owner| Command::SetVolume { owner, level: 0 });
            assert_eq!(down.out.commands, expected.into_iter().collect::<Vec<_>>());
            let mut levels = vec![];
            for x in [60.0, 90.0, 120.0, 120.0, 180.0, 250.0, 334.0, 350.0] {
                let at = pos2(x, y);
                let drag = h.frame(vec![Event::PointerMoved(at)]);
                for cmd in drag.out.commands {
                    let Command::SetVolume { owner, level } = cmd else {
                        panic!("unexpected {cmd:?}")
                    };
                    assert_eq!(Some(&owner), v.owner.as_ref());
                    assert!(level <= v.limit.unwrap_or(100));
                    // The thumb's centre runs from 10 points in at each end.
                    let thumb_x = ((track.left() + 10.0 + (track.width() - 20.0) * f32::from(level) / 100.0) * scale)
                        .round()
                        / scale;
                    assert!(
                        drag.circles.contains(&pos2(thumb_x, y)),
                        "{name}: thumb still behind the pointer"
                    );
                    levels.push(level);
                }
                assert!(
                    h.frame(vec![]).out.commands.is_empty(),
                    "duplicate value during drag"
                );
            }
            assert!(h
                .frame(vec![press(pos2(350.0, y), false)])
                .out
                .commands
                .is_empty());
            if v.dimmed {
                assert!(levels.is_empty());
            } else {
                assert!(levels.len() >= 3, "{name}: {levels:?}");
                assert!(levels.windows(2).all(|a| a[0] < a[1]));
                assert_eq!(levels.last(), Some(&v.limit.unwrap_or(100)));
            }
        }
    }
}
#[test]
fn every_speaker_is_reached_by_scrolling_alone() {
    for name in ["many-speakers", "twelve-speakers"] {
        for scale in SCALES {
            let mut h = named(name, scale);
            h.cap = 640.0;
            let f = h.settle();
            let list = f.out.parts[1];
            let rows = h.view.list.rows.clone();
            // No caption or row of its own stands for some of them.
            assert_eq!(rows.len(), samples::named(name).speakers.len());
            let mut reached = std::collections::BTreeSet::new();
            h.frame(vec![Event::PointerMoved(list.center())]);
            for _ in 0..12 {
                let f = h.frame(vec![]);
                for r in &rows {
                    // Its whole row in view, where a click works.
                    if let Some(c) = f.out.controls.iter().find(|c| c.name == r.spoken) {
                        if list.contains_rect(c.rect) && (c.rect.height() - 36.0).abs() < 0.5 {
                            reached.insert(r.spoken.clone());
                        }
                    }
                }
                h.frame(vec![Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -60.0),
                    modifiers: Modifiers::NONE,
                }]);
            }
            assert_eq!(reached.len(), rows.len(), "{name} at {scale}: {reached:?}");
            // The last row, scrolled to, plays when clicked.
            let f = h.settle();
            let last = rows.last().unwrap();
            assert_eq!(h.click(get(&f, &last.spoken).rect.center()), vec![last.command.clone().unwrap()]);
        }
    }
}
#[test]
fn a_long_list_opens_on_whole_rows_and_scrolled_to_the_place() {
    for scale in SCALES {
        // A row's plate, whole; a row cut at the edge where the list
        // scrolls has a smaller one (its hit target is clipped there).
        let whole = |c: &Control| (c.rect.height() - 36.0).abs() < 0.5;
        // At the top: whole rows, none cut.
        let mut h = named("many-speakers", scale);
        h.cap = 640.0;
        let f = h.settle();
        let visible: Vec<_> = f.out.controls.iter().filter(|c| h.view.list.rows.iter().any(|r| r.spoken == c.name)).collect();
        assert!(visible.len() >= 4, "{visible:?}");
        for c in &visible {
            assert!(whole(c), "{} cut at {:?}", c.name, c.rect);
        }
        // The place far down the list: as the panel opens, its row is in
        // view, with the row after it, and no row is cut.
        let mut h = named("many-speakers-far", scale);
        h.cap = 640.0;
        h.state.focus_place();
        let f = h.settle();
        let list = f.out.parts[1];
        let rows = &h.view.list.rows;
        let i = rows.iter().position(|r| r.marked).unwrap();
        for r in &rows[i..=i + 1] {
            let c = get(&f, &r.spoken);
            assert!(list.contains_rect(c.rect) && whole(c), "{} at {:?} not in {list:?}", r.name, c.rect);
        }
        for c in f.out.controls.iter().filter(|c| rows.iter().any(|r| r.spoken == c.name)) {
            assert!(whole(c), "{} cut at {:?}", c.name, c.rect);
        }
        // Measured first without a limit, as a panel by the clock is, the
        // list still scrolls to the place once it has one.
        let mut h = named("many-speakers-far", scale);
        h.state.focus_place();
        h.cap = f32::INFINITY;
        h.settle();
        h.cap = 640.0;
        let f = h.settle();
        let marked = rows.iter().find(|r| r.marked).unwrap();
        assert!(f.out.parts[1].contains_rect(get(&f, &marked.spoken).rect), "scale {scale}");
    }
}
#[test]
fn short_window_pins_pc_and_scrolls_to_the_last_speaker() {
    for scale in SCALES {
        let mut h = named("many-speakers", scale);
        h.cap = 640.0;
        let f = h.settle();
        let parts = f.out.parts;
        assert_eq!(parts[4].bottom() - parts[0].top(), 640.0);
        // Whole rows show; the part about the place has its line and what
        // whole rows leave.
        assert!((44.0..84.0).contains(&parts[2].height()), "{}", parts[2].height());
        assert_eq!((parts[1].height() - 52.0) % 40.0, 0.0);
        assert!(!parts[3].is_positive());
        assert_eq!(parts[4].height(), 44.0);
        assert!(f.out.natural_height > 640.0);
        let pc = get(&f, &h.view.list.this_pc.spoken).rect;
        assert_eq!(pc.top() - parts[1].top(), 8.0);
        let last = h.view.list.rows.last().unwrap().clone();
        assert!(f.out.controls.iter().all(|c| c.name != last.spoken));
        h.frame(vec![Event::PointerMoved(parts[1].center())]);
        let mut after = h.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -1200.0),
            modifiers: Modifiers::NONE,
        }]);
        for _ in 0..16 {
            after = h.frame(vec![]);
        }
        assert_eq!(after.out.parts, parts);
        assert_eq!(get(&after, &h.view.list.this_pc.spoken).rect, pc);
        let row = get(&after, &last.spoken);
        assert!(parts[1].contains_rect(row.rect));
        assert_eq!(h.click(row.rect.center()), vec![last.command.unwrap()]);
        // The click opened the part about the place: the list is shorter.
        let parts = h.settle().out.parts;
        // Drag the thumb back through its own gutter; the pinned row stays put.
        let start = pos2(375.0, parts[1].bottom() - 8.0);
        h.frame(vec![Event::PointerMoved(start)]);
        h.frame(vec![press(start, true)]);
        let top = pos2(start.x, parts[1].top() + 45.0);
        h.frame(vec![Event::PointerMoved(top)]);
        h.frame(vec![press(top, false)]);
        let back = h.settle();
        assert_eq!(get(&back, &h.view.list.this_pc.spoken).rect, pc);
        assert!(back
            .out
            .controls
            .iter()
            .any(|c| c.name == h.view.list.rows[0].spoken));
        // On the smallest display, This PC and two whole rows.
        h.cap = 300.0;
        assert_eq!(h.settle().out.parts[1].height(), 132.0);
    }
}
#[test]
fn tab_reaches_an_action_and_space_and_enter_activate_it() {
    for key in [Key::Space, Key::Enter] {
        let mut h = named("kitchen-playing", 1.0);
        let f = h.settle();
        let keys = |key| {
            [true, false].map(|pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            })
        };
        h.frame(Vec::from(keys(Key::Tab)));
        let a = h.frame(Vec::from(keys(key))).out.commands;
        assert_eq!(a, vec![f.out.controls[0].command.clone().unwrap()]);
    }
}
#[test]
fn tab_visits_the_enabled_controls_in_reading_order() {
    each(|name, h| {
        let order = expected(&h.view, true);
        h.settle();
        for (label, _, _) in order.into_iter().filter(|(_, enabled, _)| *enabled) {
            let key = |pressed| Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            let mut focused = h.frame(vec![key(true)]).focused;
            focused.extend(h.frame(vec![key(false)]).focused);
            assert_eq!(focused, [label], "{name}");
        }
    });
}
#[test]
fn a_long_question_grows_and_both_answers_stay_on_one_line() {
    for scale in SCALES {
        let mut h = named("question", scale);
        let About::Question(q) = &mut h.view.about else {
            panic!()
        };
        q.sentence = q.sentence.repeat(9);
        q.yes.label = q.yes.label.repeat(8);
        q.no.label = q.no.label.repeat(48);
        let f = h.settle();
        clean(&f, &h.view, "long question", true);
        let b = buttons(&h.view, &f);
        assert!(f.out.parts[2].height() > 192.0);
        assert_eq!(b[0].top(), b[1].top());
        assert!((b[1].right() - (365.0 * scale).round() / scale).abs() < 0.001);
        for r in b {
            assert!(f
                .texts
                .iter()
                .any(|t| r.contains(t.rect.center()) && t.cut && t.rows.len() == 1));
        }
    }
}

fn key_event(key: Key, modifiers: Modifiers, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    }
}
impl Window {
    fn key(&mut self, key: Key, modifiers: Modifiers) -> Frame {
        self.frame(vec![
            key_event(key, modifiers, true),
            key_event(key, modifiers, false),
        ])
    }
    fn at(&self, f: &Frame, name: &str) {
        let id = self.ctx.memory(|m| m.focused()).expect("keyboard focus");
        let response = self.ctx.read_response(id).unwrap();
        assert_eq!(
            response.rect,
            get(f, name).rect,
            "focus should be on {name}"
        );
    }
    fn tab_to(&mut self, name: &str, modifiers: Modifiers) {
        self.key(Key::Tab, modifiers);
        let after = self.frame(vec![]);
        self.at(&after, name);
    }
}

#[test]
fn row_navigation_type_ahead_and_activation() {
    let mut h = named("twins", 1.0);
    h.settle();
    let v = h.view.place.volume.clone().unwrap();
    let rows = h.view.list.rows.clone();
    h.tab_to(&v.mute_spoken, Modifiers::NONE);
    h.tab_to(&v.spoken, Modifiers::NONE);
    h.tab_to(&rows[2].spoken, Modifiers::NONE);
    for (key, name) in [
        (Key::ArrowDown, &rows[3].spoken),
        (Key::End, &rows.last().unwrap().spoken),
        (Key::ArrowDown, &rows.last().unwrap().spoken),
        (Key::Home, &h.view.list.this_pc.spoken.clone()),
    ] {
        let f = h.key(key, Modifiers::NONE);
        h.at(&f, name);
    }
    for key in [Key::ArrowUp, Key::ArrowRight, Key::ArrowLeft] {
        let f = h.key(key, Modifiers::NONE);
        h.at(&f, &h.view.list.this_pc.spoken);
    }
    for text in ["o", "f"] {
        let f = h.frame(vec![Event::Text(text.into())]);
        h.at(&f, "Office");
    }
    let f = h.key(Key::Enter, Modifiers::NONE);
    assert_eq!(f.out.commands, [rows.iter().find(|r| r.name == "Office").unwrap().command.clone().unwrap()]);
    h.at(&f, "Office");
    h.frame += 20; // Home starts a new prefix regardless of the pause
    let f = h.key(Key::Home, Modifiers::NONE);
    h.at(&f, &h.view.list.this_pc.spoken);
    for r in &rows[2..4] {
        let f = h.frame(vec![Event::Text("k".into())]);
        h.at(&f, &r.spoken);
    }
    h.tab_to(&v.spoken, Modifiers::SHIFT);
    h.tab_to(&rows[3].spoken, Modifiers::NONE);

    // In a long list, End reaches the last speaker itself, and Enter plays
    // there: no row stands for others.
    let mut h = named("twelve-speakers", 1.0);
    h.cap = 640.0;
    h.state.focus_place();
    h.settle();
    let last = h.view.list.rows.last().unwrap().clone();
    h.key(Key::End, Modifiers::NONE);
    let f = h.settle();
    h.at(&f, &last.spoken);
    assert!(f.out.parts[1].contains_rect(get(&f, &last.spoken).rect));
    assert_eq!(h.key(Key::Enter, Modifiers::NONE).out.commands, [last.command.unwrap()]);
}

#[test]
fn tab_visits_only_the_focused_rows_actions_in_both_directions() {
    let mut h = named("kitchen-playing", 1.25);
    h.state.focus_place();
    h.settle();
    let garage = h.view.list.rows[1].clone();
    let f = h.key(Key::ArrowUp, Modifiers::NONE);
    h.at(&f, &garage.spoken);
    let why = spoken(garage.link.as_ref().unwrap());
    let About::Delay(DelayControls {
        head: DelayHead::Ways { lines, .. },
        ..
    }) = &h.view.about
    else {
        panic!()
    };
    let chosen_way = lines.iter().find(|line| line.chosen).unwrap().spoken.clone();
    for name in [why, &garage.gear.label, &chosen_way] {
        h.tab_to(name, Modifiers::NONE);
    }
    for name in [&garage.gear.label, why, &garage.spoken] {
        h.tab_to(name, Modifiers::SHIFT);
    }
    h.tab_to(
        &h.view.place.volume.clone().unwrap().spoken,
        Modifiers::SHIFT,
    );
}

#[test]
fn focus_place_and_scroll_the_keyboard_row_into_view() {
    let mut h = named("many-speakers", 1.75);
    h.cap = 640.0;
    h.state.focus_place();
    let f = h.frame(vec![]);
    h.at(&f, &h.view.list.this_pc.spoken);
    let last = &h.view.list.rows.last().unwrap().spoken.clone();
    assert!(f.out.controls.iter().all(|c| &c.name != last));
    h.key(Key::End, Modifiers::NONE);
    let f = h.settle();
    h.at(&f, last);
    assert!(f.out.parts[1].contains_rect(get(&f, last).rect));
    h.state.focus_place();
    let f = h.frame(vec![]);
    h.at(&f, &h.view.list.this_pc.spoken);

    let mut h = named("pc-outputs-open", 1.0);
    h.state.focus_place();
    h.settle();
    for o in h.view.list.this_pc.outputs.clone() {
        let f = h.key(Key::ArrowDown, Modifiers::NONE);
        h.at(&f, &o.spoken);
        let f = h.key(Key::Space, Modifiers::NONE);
        assert_eq!(f.out.commands, [o.command]);
        h.at(&f, &o.spoken);
    }
    h.view.list.this_pc.marked = false;
    h.state.focus_place();
    let f = h.frame(vec![]);
    h.at(&f, &h.view.list.this_pc.spoken);
}

#[test]
fn the_thumb_stays_clear_of_the_number_and_the_mute_button() {
    for scale in SCALES {
        for (name, level) in [("kitchen-full-volume", "100"), ("kitchen-volume-zero", "0")] {
            let mut h = named(name, scale);
            let f = h.settle();
            let v = h.view.place.volume.clone().unwrap();
            let track = get(&f, &v.spoken).rect;
            let y = track.center().y;
            let thumb = f.circles.iter().find(|c| c.y == y).unwrap();
            // The thumb is 21 points across with its shadow.
            let (left, right) = (thumb.x - 10.5, thumb.x + 10.5);
            let number = f
                .texts
                .iter()
                .find(|t| t.words == level && t.rect.y_range().contains(y))
                .unwrap();
            let mute = get(&f, &v.mute_spoken).rect;
            assert!(
                right + 6.0 <= number.rect.left(),
                "{name} at {scale}: the thumb ends at {right}, the number starts at {}",
                number.rect.left()
            );
            assert!(left - 8.0 >= mute.center().x + 9.0, "{name} at {scale}");
            // The thumb's centre snaps to the nearest pixel.
            let snap = 0.5 + 0.5 / scale;
            assert!(left >= track.left() - snap && right <= track.right() + snap, "{name} at {scale}");
        }
    }
}

#[test]
fn track_press_thumb_grab_and_pending_readout() {
    for scale in SCALES {
        let mut h = named("kitchen-playing", scale);
        let f = h.settle();
        let v = h.view.place.volume.clone().unwrap();
        let track = get(&f, &v.spoken).rect;
        let at = |value: u8| {
            pos2(
                ((track.left() + 10.0 + (track.width() - 20.0) * f32::from(value) / 100.0) * scale).round() / scale,
                track.center().y,
            )
        };
        let cmd = |level| Command::SetVolume {
            owner: v.owner.clone().unwrap(),
            level,
        };
        let check_number = |f: &Frame, value: u8| {
            let number = f
                .texts
                .iter()
                .find(|t| {
                    t.rect.left() > track.right() && t.rect.y_range().contains(track.center().y)
                })
                .unwrap();
            assert_eq!(number.words, value.to_string());
        };
        assert!(h.click(at(v.level)).is_empty());
        let p = at(70);
        h.frame(vec![Event::PointerMoved(p)]);
        let f = h.frame(vec![press(p, true)]);
        assert_eq!(f.out.commands, [cmd(70)]);
        check_number(&f, 70);
        let f = h.frame(vec![press(p, false)]);
        assert!(f.out.commands.is_empty());
        check_number(&f, 70);
        let grab = p + vec2(3.0, 0.0);
        h.frame(vec![Event::PointerMoved(grab)]);
        assert!(h.frame(vec![press(grab, true)]).out.commands.is_empty());
        // A drag moves the level by the points moved, at the track's scale
        // (within a step: the thumb snaps to pixels), and the number and the
        // thumb follow the level sent.
        let mut last = 70;
        for delta in [16.0, 40.0] {
            let f = h.frame(vec![Event::PointerMoved(grab + vec2(delta, 0.0))]);
            let [Command::SetVolume { level, .. }] = f.out.commands[..] else {
                panic!("{:?}", f.out.commands)
            };
            let expected = 70.0 + delta * 100.0 / (track.width() - 20.0);
            assert!((f32::from(level) - expected).abs() <= 1.0, "{level} for {expected} at {scale}");
            assert_eq!(f.out.commands, [cmd(level)]);
            check_number(&f, level);
            assert!(f.circles.contains(&at(level)));
            last = level;
        }
        let f = h.frame(vec![press(grab + vec2(40.0, 0.0), false)]);
        assert!(f.out.commands.is_empty());
        check_number(&f, last);
        for value in [70, last, 28] {
            let v = h.view.place.volume.as_mut().unwrap();
            v.level = value;
            v.number = value.to_string();
            let f = h.frame(vec![]);
            check_number(&f, if value == 70 { last } else { value });
        }
        for (dimmed, owner) in [(false, None), (true, v.owner.clone())] {
            let v = h.view.place.volume.as_mut().unwrap();
            v.owner = owner;
            v.dimmed = dimmed;
            h.settle();
            assert!(h.click(p).is_empty());
        }
    }
}

#[test]
fn pointing_at_offices_words_leaves_its_gear_at_rest() {
    let mut h = named("kitchen-playing", 1.0);
    let f = h.settle();
    let gear = get(&f, "Office’s settings: tone, delay, name").rect;
    let row = get(&f, "Office").rect;
    let shapes_inside = |f: &Frame| {
        f.shapes
            .iter()
            .filter(|s| {
                gear.expand(3.0).contains_rect(s.visual_bounding_rect())
                    && s.visual_bounding_rect().is_positive()
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let rest = shapes_inside(&f);
    let colors = stream_to_speaker::ui::theme::Theme::of(&h.ctx).c;
    assert!(rest.iter().any(|s| matches!(s, Shape::Circle(c) if c.stroke.color == colors.text_secondary)));
    let pointed = h.frame(vec![Event::PointerMoved(pos2(54.0, row.center().y))]);
    assert!(pointed
        .shapes
        .iter()
        .any(|s| matches!(s, Shape::Rect(r) if r.rect == row)));
    assert_eq!(shapes_inside(&pointed), rest);
    let pointed = h.frame(vec![Event::PointerMoved(gear.center())]);
    assert_ne!(shapes_inside(&pointed), rest);
    assert!(pointed
        .shapes
        .iter()
        .any(|s| matches!(s, Shape::Rect(r) if r.rect == gear)));
}

#[test]
fn a_notice_waits_while_aiming_and_shows_after_a_rest() {
    for scale in SCALES {
        let mut h = named("kitchen-playing", scale);
        let before = h.settle();
        let line = panel(&samples::named("notice-update")).notice;
        // The pointer on the list, aiming at a row.
        let at = before.out.parts[1].center();
        h.frame(vec![Event::PointerMoved(at)]);
        h.view.notice = line.clone();
        for _ in 0..3 {
            let f = h.frame(vec![]);
            assert!(!f.out.parts[3].is_positive());
            for c in &before.out.controls {
                assert_eq!(get(&f, &c.name).rect, c.rect, "{} moved", c.name);
            }
        }
        h.frame += 20;
        let f = h.settle();
        let shown = f.out.parts[3];
        assert!(shown.is_positive());
        assert_eq!(f.out.natural_height, before.out.natural_height + shown.height() + 1.0);
        assert!(f.out.controls.iter().any(|c| c.name == spoken(line.as_ref().unwrap().link.as_ref().unwrap())));
        // A panel that opens takes the line as it is, wherever the pointer is.
        let mut h = named("kitchen-playing", scale);
        h.view.notice = line.clone();
        h.state.focus_place();
        let f = h.frame(vec![Event::PointerMoved(at)]);
        assert_eq!(f.out.parts[3].height(), shown.height());
    }
}

#[test]
fn the_update_notice_fits_and_its_actions_are_readable() {
    for scale in SCALES {
        for sample in ["kitchen-playing", "pc-plain"] {
            let mut scene = samples::named(sample);
            for (ready, stopped) in [(false, false), (true, false), (true, true)] {
                let mut offer = samples::offer(true);
                if ready {
                    offer.progress = stream_to_speaker::update_install::Progress::Ready { version: offer.version.clone() };
                }
                if stopped {
                    offer.stopped = Some(stream_to_speaker::update_install::Stop::SetupCancelled);
                }
                scene.notices.update = Some(offer);
                let mut window = named(sample, scale);
                window.view = panel(&scene);
                let frame = window.settle();
                let part = frame.out.parts[3];
                let words = &window.view.notice.as_ref().unwrap().text;
                let text = frame.texts.iter().find(|t| t.words == *words).unwrap();
                assert!(!text.cut && part.contains_rect(text.rect), "{sample} at {scale}: {words}");
                let title = if ready { "Version 0.2.1 is ready to install." } else { "Version 0.2.1 is available." };
                assert!(text.rows[0].starts_with(title), "{sample} at {scale}: the title wraps");
                let labels: &[&str] = if ready { &["Install"] } else { &["Update now", "Remind me next week"] };
                for &label in labels {
                    let link = frame.texts.iter().find(|t| t.words == label).unwrap();
                    assert!(!link.cut && part.contains_rect(get(&frame, label).rect));
                    assert!(text.row_rects.iter().all(|r| !r.intersect(link.rect).is_positive()), "{sample} at {scale}: {label} overlaps update text");
                }
            }
        }
    }
}

#[test]
fn other_devices_notes_and_all_their_actions_fit_at_100_to_300_percent() {
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0] {
        for sample in ["listening-playing", "listening-playing-unknown", "listening-blocked", "listening-refused", "listening-unknown"] {
            let mut window = named(sample, scale);
            let frame = window.settle();
            let part = frame.out.parts[3];
            let note = window.view.notice.as_ref().unwrap();
            if sample.starts_with("listening-playing") {
                let body = frame.texts.iter().find(|t| t.words == note.text).unwrap();
                let stop = &note.link.as_ref().unwrap().label;
                let link = frame.texts.iter().find(|t| t.words == *stop).unwrap();
                assert!(link.rect.top() >= body.row_rects.last().unwrap().bottom() - 0.5, "{sample} at {scale}: Stop should follow the Settings line");
            }
            for words in std::iter::once(&note.text).chain(note.link.iter().chain(&note.other_links).map(|a| &a.label)) {
                let painted = frame.texts.iter().find(|t| t.words == *words).unwrap();
                assert!(!painted.cut && part.expand(0.5).contains_rect(painted.rect), "{sample} at {scale}: {words}");
            }
        }
    }
}

#[test]
fn a_press_on_the_listening_note_keeps_its_target_when_another_device_asks() {
    for scale in SCALES {
        let mut h = named("listening-refused", scale);
        let waiting = h.view.notice.as_mut().unwrap().other_links.pop().unwrap();
        let first = h.view.notice.clone().unwrap();
        for act in [first.link.as_ref().unwrap(), first.close.as_ref().unwrap()] {
            h.view.notice = Some(first.clone());
            let frame = h.settle();
            let point = get(&frame, spoken(act)).rect.center();
            h.frame(vec![Event::PointerMoved(point), press(point, true)]);
            h.view.notice.as_mut().unwrap().other_links.push(waiting.clone());
            assert_eq!(h.frame(vec![press(point, false)]).out.commands, [act.command.clone()]);
        }
    }
}

#[test]
fn the_answer_to_a_click_on_the_notice_shows_at_once() {
    for scale in SCALES {
        let mut h = named("listening-refused", scale);
        let asked = h.view.notice.clone().unwrap();
        let allowed = panel(&samples::named("listening-allowed")).notice.unwrap();
        let undo = allowed.link.as_ref().unwrap();
        let frame = h.settle();
        let at = get(&frame, spoken(asked.link.as_ref().unwrap())).rect.center();
        assert_eq!(h.click(at), [asked.link.as_ref().unwrap().command.clone()]);
        // The model answers; the pointer is still where Allow was.
        h.view.notice = Some(allowed.clone());
        let f = h.settle();
        assert!(f.out.controls.iter().any(|c| c.name == spoken(undo)), "the line says it is allowed, with Undo");
        assert!(f.out.controls.iter().all(|c| c.name != spoken(asked.link.as_ref().unwrap())));
        // Nothing on the line takes the second click of a double-click.
        let on_undo = get(&f, spoken(undo)).rect.center();
        h.view.notice = Some(allowed.clone());
        assert_eq!(h.click(at), []);
        // Once the pointer has moved, Undo takes its click.
        h.frame(vec![Event::PointerMoved(at + vec2(8.0, 0.0))]);
        h.frame(vec![Event::PointerMoved(on_undo)]);
        assert_eq!(h.click(on_undo), [undo.command.clone()]);
        // Another kind of line still waits until the pointer leaves.
        h.view.notice = panel(&samples::named("notice-update")).notice;
        let waiting = h.settle();
        assert!(waiting.out.controls.iter().all(|c| c.name != "Remind me next week"));
    }
}

#[test]
fn a_key_uses_the_answer_while_the_pointer_rests_where_it_clicked() {
    let mut h = named("listening-refused", 1.0);
    let asked = h.view.notice.clone().unwrap();
    let allowed = panel(&samples::named("listening-allowed")).notice.unwrap();
    let undo = allowed.link.as_ref().unwrap();
    let frame = h.settle();
    let at = get(&frame, spoken(asked.link.as_ref().unwrap())).rect.center();
    assert_eq!(h.click(at), [asked.link.as_ref().unwrap().command.clone()]);
    h.view.notice = Some(allowed.clone());
    let f = h.settle();
    let on_undo = get(&f, spoken(undo)).rect;
    // The pointer hasn't moved. Tab to Undo and press Enter.
    let mut reached = false;
    for _ in 0..60 {
        h.key(Key::Tab, Modifiers::NONE);
        h.frame(vec![]);
        let focus = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id));
        if focus.is_some_and(|r| r.rect == on_undo) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches Undo");
    assert_eq!(h.key(Key::Enter, Modifiers::NONE).out.commands, [undo.command.clone()]);
}

#[test]
fn closing_an_answered_notice_keeps_the_next_request_from_under_the_pointer() {
    for scale in SCALES {
        let mut h = named("listening-refused", scale);
        let asked = h.view.notice.clone().unwrap();
        let allowed = panel(&samples::named("listening-allowed")).notice.unwrap();
        let frame = h.settle();
        let at = get(&frame, spoken(asked.link.as_ref().unwrap())).rect.center();
        assert_eq!(h.click(at), [asked.link.as_ref().unwrap().command.clone()]);
        h.view.notice = Some(allowed.clone());
        let f = h.settle();
        // On to the line's ×, and a double-click there.
        let close = allowed.close.as_ref().unwrap();
        let on_close = get(&f, spoken(close)).rect.center();
        h.frame(vec![Event::PointerMoved(on_close)]);
        assert_eq!(h.click(on_close), [close.command.clone()]);
        // The model now has the next device's request, of the same kind.
        h.view.notice = Some(asked.clone());
        let f = h.settle();
        assert!(f.out.controls.iter().all(|c| c.name != spoken(asked.link.as_ref().unwrap())), "the next request waits");
        assert_eq!(h.click(on_close), []);
        // It shows once the pointer has left.
        h.frame(vec![Event::PointerGone]);
        let f = h.settle();
        assert!(f.out.controls.iter().any(|c| c.name == spoken(asked.link.as_ref().unwrap())));
    }
}

#[test]
fn a_closed_notice_leaves_its_place_empty_until_the_pointer_leaves() {
    for scale in SCALES {
        let mut h = named("notice-update", scale);
        let before = h.settle();
        let n = h.view.notice.clone().unwrap();
        let close = get(&before, spoken(&n.other_links[0])).rect.center();
        assert_eq!(h.click(close), [n.other_links[0].command.clone()]);
        // The model has no line now; the pointer is still on its ×.
        h.view.notice = None;
        let f = h.settle();
        assert_eq!(f.out.parts[3], before.out.parts[3]);
        assert!(f.out.controls.iter().all(|c| c.name != spoken(n.link.as_ref().unwrap())));
        for c in before.out.controls.iter().filter(|c| f.out.parts[3].intersect(c.rect).area() <= 0.0) {
            assert_eq!(get(&f, &c.name).rect, c.rect, "{} moved", c.name);
        }
        let mut next = n.clone();
        next.text = "Another update is ready. ".repeat(8);
        h.view.notice = Some(next);
        let still_empty = h.settle();
        assert_eq!(still_empty.out.parts, f.out.parts);
        assert!(!still_empty.out.controls.iter().any(|c| c.name == "Remind me next week"));
        h.view.notice = None;
        // Once the pointer is elsewhere, the panel is shorter by the line.
        h.frame(vec![Event::PointerGone]);
        let f = h.settle();
        assert!(!f.out.parts[3].is_positive());
        assert_eq!(f.out.natural_height, before.out.natural_height - before.out.parts[3].height() - 1.0);
    }
}

#[test]
fn a_long_list_gives_the_notice_its_line_and_keeps_whole_rows() {
    for scale in SCALES {
        let mut plain = named("many-speakers", scale);
        plain.cap = 640.0;
        let plain = plain.settle().out.parts;
        let mut h = named("many-speakers-notice", scale);
        h.cap = 640.0;
        let f = h.settle();
        let parts = f.out.parts;
        // The panel stays at the display's limit; the list gives up its
        // place for the line, a row at a time.
        assert_eq!(parts[4].bottom() - parts[0].top(), 640.0);
        assert!(parts[1].height() < plain[1].height());
        assert_eq!((plain[1].height() - parts[1].height()) % 40.0, 0.0);
        assert!(parts[3].is_positive());
    }
}

#[test]
fn a_muted_place_says_muted_where_its_number_is_and_the_slider_keeps_its_length() {
    for scale in SCALES {
        let mut playing = named("kitchen-playing", scale);
        let f = playing.settle();
        let v = playing.view.place.volume.clone().unwrap();
        let track = get(&f, &v.spoken).rect;
        let mut muted = named("kitchen-muted", scale);
        let m = muted.settle();
        let mv = muted.view.place.volume.clone().unwrap();
        assert_eq!(mv.number, "Muted");
        assert_eq!(get(&m, &mv.spoken).rect, track, "the slider moved when muted");
        let word = m
            .texts
            .iter()
            .find(|t| t.words == "Muted" && t.rect.y_range().contains(track.center().y))
            .expect("Muted where the number is");
        assert!(!word.cut, "Muted is cut");
        assert!(word.rect.left() >= track.right() + 6.0, "Muted runs into the slider at {scale}");
        assert!(word.rect.right() <= 366.5);
        assert!(m.texts.iter().all(|t| t.words != v.number || !t.rect.y_range().contains(track.center().y)));
    }
}

/// The panel by the clock on 1366 × 768 at 125 %.
const SMALL_DISPLAY: f32 = 540.0;

fn on_small(name: &str, scale: f32) -> Window {
    let mut h = named(name, scale);
    h.cap = SMALL_DISPLAY;
    h.state.focus_place();
    h
}

/// A row's plate, whole: a row cut at the list's edge has a smaller one.
fn whole(r: Rect) -> bool {
    (r.height() - 36.0).abs() < 0.5
}

/// The speakers' rows whole in the list's view, top to bottom.
fn rows_in_view(f: &Frame, p: &Panel) -> Vec<String> {
    let list = f.out.parts[1];
    let mut seen: Vec<(f32, String)> = p
        .list
        .rows
        .iter()
        .filter_map(|r| {
            let c = f.out.controls.iter().find(|c| c.name == r.spoken)?;
            (list.contains_rect(c.rect) && whole(c.rect)).then(|| (c.rect.top(), r.name.clone()))
        })
        .collect();
    seen.sort_by(|a, b| a.0.total_cmp(&b.0));
    seen.into_iter().map(|(_, name)| name).collect()
}

/// The plate of the row of `place` as drawn: its spoken name changes with
/// its state.
fn plate_of(f: &Frame, p: &Panel, row: &Row) -> Rect {
    let now = p.list.rows.iter().find(|r| r.place == row.place).unwrap();
    get(f, &now.spoken).rect
}

/// Thirty speakers, the app connecting to the one with `id`.
fn connecting_to(id: &str) -> Panel {
    let mut s = samples::named("thirty-speakers");
    let to = samples::id(id);
    s.situation.picking = Some(samples::pick(to.clone()));
    s.situation.speakers.iter_mut().find(|r| r.id == to).unwrap().state =
        stream_to_speaker::model::situation::RowState::Connecting;
    panel(&s)
}

#[test]
fn where_the_list_scrolls_the_part_about_the_place_holds_only_what_it_shows() {
    for scale in SCALES {
        // Every row fits: each part keeps its one height, as ever.
        let mut h = named("twelve-speakers", scale);
        h.cap = 1006.0;
        let f = h.settle();
        assert_eq!(f.out.parts[2].height(), 192.0);
        assert_eq!(rows_in_view(&f, &h.view).len(), 12);
        // Thirty on a small display, This PC the place: the part has its
        // line and what whole rows leave; the list has the rest.
        let mut h = on_small("thirty-speakers", scale);
        let f = h.settle();
        let [place, list, about, _, links] = f.out.parts;
        assert_eq!(links.bottom() - place.top(), SMALL_DISPLAY);
        assert!((44.0..84.0).contains(&about.height()), "{}", about.height());
        assert_eq!((list.height() - 52.0) % 40.0, 0.0);
        assert_eq!(rows_in_view(&f, &h.view).len(), 7, "at {scale}");
        // A speaker the place: its delay controls, whole, and more rows
        // than a part of one height left.
        let mut h = on_small("thirty-speakers-on-room-15", scale);
        let f = h.settle();
        let about = f.out.parts[2];
        assert!(about.height() < 192.0, "{}", about.height());
        let About::Delay(d) = &h.view.about else { panic!() };
        for row in &d.rows {
            assert!(about.contains_rect(get(&f, spoken(&row.small)).rect));
        }
        assert!(rows_in_view(&f, &h.view).len() >= 4, "{:?}", rows_in_view(&f, &h.view));
    }
}

#[test]
fn a_click_opens_the_part_about_the_place_at_once_and_keeps_its_row_in_view() {
    for scale in SCALES {
        let mut h = on_small("thirty-speakers", scale);
        let before = h.settle();
        let shown = rows_in_view(&before, &h.view);
        // The lowest row in view, clicked.
        let low = h.view.list.rows.iter().find(|r| Some(&r.name) == shown.last()).unwrap().clone();
        assert_eq!(low.name, "Room 7");
        let at = get(&before, &low.spoken).rect.center();
        assert_eq!(h.click(at), vec![low.command.clone().unwrap()]);
        // The part about the place opened to its full height at once, and
        // the row clicked was lifted just above it, whole.
        let f = h.settle();
        let [_, list, about, _, _] = f.out.parts;
        assert!(about.height() >= 192.0, "{}", about.height());
        let row = get(&f, &low.spoken).rect;
        assert!(list.contains_rect(row) && whole(row), "{row:?} in {list:?}");
        assert!(list.bottom() - row.bottom() <= 8.5, "{row:?} in {list:?}");
        // Under the pointer: that row or the part, never another row.
        for r in h.view.list.rows.iter().filter(|r| r.place != low.place) {
            if let Some(c) = f.out.controls.iter().find(|c| c.name == r.spoken) {
                assert!(!(list.contains_rect(c.rect) && c.rect.contains(at)), "{} under the pointer", r.name);
            }
        }
        // While the app connects, and once the speaker plays, nothing moves.
        h.view = connecting_to("Room 7");
        let connecting = h.settle();
        assert_eq!(connecting.out.parts, f.out.parts);
        assert_eq!(plate_of(&connecting, &h.view, &low), row);
        h.view = panel(&samples::named("thirty-speakers-on-room-7"));
        let playing = h.settle();
        assert_eq!(playing.out.parts, f.out.parts);
        assert_eq!(plate_of(&playing, &h.view, &low), row);
        // A row high in the list stays where it is.
        let mut h = on_small("thirty-speakers", scale);
        let before = h.settle();
        let kitchen = h.view.list.rows.iter().find(|r| r.name == "Kitchen").unwrap().clone();
        let at = get(&before, &kitchen.spoken).rect;
        h.click(at.center());
        h.view = connecting_to("kitchen");
        let f = h.settle();
        assert_eq!(plate_of(&f, &h.view, &kitchen), at);
    }
}

#[test]
fn what_the_part_brings_under_a_still_pointer_takes_no_click_until_it_moves() {
    for scale in SCALES {
        let mut h = on_small("thirty-speakers", scale);
        let before = h.settle();
        // Click the row that occupies Cancel's eventual position. Its
        // identity depends on the height of the connecting message.
        let mut probe = on_small("thirty-speakers", scale);
        let office = get(&probe.settle(), "Office").rect.center();
        probe.click(office);
        probe.view = connecting_to("office");
        let at = get(&probe.settle(), "Cancel connecting to Office").rect.center();
        let row = h.view.list.rows.iter().find(|r| before.out.controls.iter()
            .any(|c| c.name == r.spoken && c.rect.contains(at))).unwrap().clone();
        let stream_to_speaker::model::Place::Speaker(id) = &row.place else { panic!() };
        assert_eq!(h.click(at), vec![row.command.clone().unwrap()]);
        h.view = connecting_to(id.as_str());
        let f = h.settle();
        let cancel = get(&f, &format!("Cancel connecting to {}", row.name)).rect;
        assert!(cancel.contains(at), "{cancel:?} doesn't hold {at:?} at {scale}");
        // The second click of a double-click: nothing.
        assert_eq!(h.click(at), vec![]);
        // Moved away and back, the pointer clicks *Cancel*.
        h.frame(vec![Event::PointerMoved(at + vec2(0.0, -12.0))]);
        assert_eq!(h.click(at), vec![Command::CancelSwitch]);
    }
}

#[test]
fn the_part_about_the_place_gives_rows_back_only_once_the_pointer_leaves() {
    for scale in SCALES {
        let mut h = on_small("thirty-speakers", scale);
        let before = h.settle();
        let kitchen = h.view.list.rows.iter().find(|r| r.name == "Kitchen").unwrap().clone();
        let at = get(&before, &kitchen.spoken).rect.center();
        h.click(at);
        h.view = connecting_to("kitchen");
        let open = h.settle();
        let open_rows = rows_in_view(&open, &h.view);
        assert!(open_rows.len() < rows_in_view(&before, &h.view).len());
        // Cancelled: the line is back, the part keeps its height under
        // the pointer, and no row comes in.
        h.view = panel(&samples::named("thirty-speakers"));
        let f = h.settle();
        assert_eq!(f.out.parts, open.out.parts);
        assert_eq!(rows_in_view(&f, &h.view), open_rows);
        // The pointer leaves: the rows come back.
        h.frame(vec![Event::PointerGone]);
        let f = h.settle();
        assert_eq!(f.out.parts, before.out.parts);
        assert_eq!(rows_in_view(&f, &h.view), rows_in_view(&before, &h.view));
    }
}

#[test]
fn a_speaker_found_while_aiming_gets_its_row_after_a_rest() {
    for scale in SCALES {
        let mut h = named("twelve-speakers", scale);
        let before = h.settle();
        let at = get(&before, &h.view.list.rows[0].spoken).rect.center();
        h.frame(vec![Event::PointerMoved(at)]);
        // Found now, and first by name.
        let mut s = samples::named("twelve-speakers");
        let attic = samples::id("attic");
        s.speakers.insert(0, samples::seen(attic.clone(), "Attic"));
        let mut now = s.situation.speakers[0].clone();
        now.id = attic;
        now.is_place = false;
        s.situation.speakers.insert(0, now);
        h.view = panel(&s);
        let row = h.view.list.rows[0].clone();
        assert_eq!(row.name, "Attic");
        for _ in 0..3 {
            let f = h.frame(vec![]);
            assert!(f.out.controls.iter().all(|c| c.name != row.spoken));
            for c in &before.out.controls {
                assert_eq!(get(&f, &c.name).rect, c.rect, "{} moved", c.name);
            }
        }
        h.frame += 20;
        let f = h.settle();
        assert!(get(&f, &row.spoken).rect.contains(at));
        assert!(h.click(at).is_empty());
        assert_eq!(h.click(at + vec2(4.0, 0.0)), [row.command.unwrap()]);
    }
}

#[test]
fn a_short_panel_keeps_the_settings_save_warning_and_its_action() {
    let mut h = named("thirty-speakers-on-room-15-notice", 2.0);
    h.view.notice = panel(&samples::named("notice-settings-save")).notice;
    h.cap = 350.0;
    let f = h.settle();
    assert!(f.out.parts[3].is_positive());
    assert!(get(&f, "Open the settings folder").rect.is_positive());
}

#[test]
fn the_notice_line_waits_where_it_would_leave_the_list_fewer_than_three_rows() {
    for scale in SCALES {
        for (name, shows) in [("thirty-speakers-notice", true), ("thirty-speakers-on-room-15-notice", false)] {
            let mut h = named(name, scale);
            h.cap = 480.0;
            h.state.focus_place();
            let f = h.settle();
            assert_eq!(f.out.parts[3].is_positive(), shows, "{name} at {scale}");
            // This PC and three rows, at least.
            assert!(f.out.parts[1].height() >= 172.0, "{name} at {scale}: {}", f.out.parts[1].height());
            assert_eq!(f.out.parts[4].bottom() - f.out.parts[0].top(), 480.0, "{name}");
        }
    }
}

#[test]
fn narrator_gets_places_state_volume_and_notice_actions_in_the_egui_tree() {
    use egui::accesskit::{Action, ActionData, ActionRequest, Role, Toggled};
    let mut h = named("notice-update", 1.25);
    h.ctx.enable_accesskit();
    let tree = h.settle().tree.unwrap();
    let node = |label: &str| tree.nodes.iter().find(|(_, n)| n.name() == Some(label)).unwrap_or_else(|| panic!("missing {label}"));
    for row in &h.view.list.rows {
        let (_, n) = node(&row.spoken);
        assert_eq!(n.toggled(), Some(if row.marked { Toggled::True } else { Toggled::False }));
        assert_eq!(n.is_disabled(), row.grey);
    }
    for row in &h.view.list.this_pc.outputs {
        assert_eq!(node(&row.spoken).1.toggled(), Some(Toggled::False));
    }
    let n = h.view.notice.as_ref().unwrap();
    assert_eq!(node(&n.text).1.role(), Role::Label);
    assert_eq!(node(spoken(n.link.as_ref().unwrap())).1.role(), Role::Link);
    let (close, _) = node(spoken(&n.other_links[0]));
    let volume = h.view.place.volume.clone().unwrap();
    let (slider, widget) = node(&volume.spoken);
    assert_eq!(widget.role(), Role::Slider);
    assert_eq!(widget.numeric_value(), Some(f64::from(volume.level)));
    let request = |target, action, data| Event::AccessKitActionRequest(ActionRequest { target, action, data });
    let (missing, _) = node(&h.view.list.rows.iter().find(|r| r.grey).unwrap().spoken);
    h.frame(vec![request(*missing, Action::Focus, None)]);
    assert_eq!(h.settle().tree.unwrap().focus, *missing);
    assert_eq!(h.frame(vec![request(*slider, Action::SetValue, Some(ActionData::NumericValue(37.0)))]).out.commands,
        [Command::SetVolume { owner: volume.owner.clone().unwrap(), level: 37 }]);
    assert_eq!(h.frame(vec![request(*close, Action::Default, None)]).out.commands, [Command::HideUpdate("0.2.1".into())]);
}

#[test]
fn a_release_replaced_during_a_press_only_snoozes_the_version_clicked() {
    let mut h = named("notice-update", 1.0);
    let f = h.settle();
    let at = get(&f,"Remind me next week").rect.center();
    h.frame(vec![Event::PointerMoved(at), press(at,true)]);
    let notice = h.view.notice.as_mut().unwrap();
    notice.text = "A newer release with a longer notice. ".repeat(5);
    notice.other_links[0].command = Command::HideUpdate("3.0.0".into());
    assert_eq!(h.frame(vec![]).out.parts, f.out.parts);
    assert_eq!(h.frame(vec![press(at,false)]).out.commands, [Command::HideUpdate("0.2.1".into())]);
    assert!(!h.settle().out.controls.iter().any(|c| c.name == "Remind me next week"));
    h.frame(vec![Event::PointerGone]);
    assert!(get(&h.settle(), "Remind me next week").rect.is_positive());
}

#[test]
fn a_press_on_a_scrolled_speaker_keeps_its_destination_through_discovery() {
    let mut h = named("many-speakers-far", 1.25);
    h.state.focus_place();
    let f = h.settle();
    let row = h.view.list.rows.iter().find(|r| r.name == "Room 13").unwrap().clone();
    let at = get(&f, &row.spoken).rect.center();
    h.frame(vec![Event::PointerMoved(at), press(at, true)]);
    // A room above the pointer goes and another takes its alphabetical place.
    let mut added = h.view.list.rows.remove(0);
    added.name = "New room".into();
    added.place = stream_to_speaker::model::state::Place::of_speaker(&samples::id("new"));
    h.view.list.rows.insert(5, added);
    h.view.list.rows.reverse();
    assert_eq!(get(&h.frame(vec![]), &row.spoken).rect.center(), at);
    assert_eq!(h.frame(vec![press(at, false)]).out.commands, [row.command.unwrap()]);
}

#[test]
fn typing_room_space_and_digits_reaches_the_room_before_enter_activates_it() {
    let mut h = named("thirty-speakers", 1.0);
    h.state.focus_place();
    h.settle();
    h.frame(vec![Event::Text("Room".into())]);
    let space = h.frame(vec![key_event(Key::Space, Modifiers::NONE, true), Event::Text(" ".into())]);
    assert!(space.out.commands.is_empty());
    h.frame(vec![key_event(Key::Space, Modifiers::NONE, false), Event::Text("15".into())]);
    let wanted = h.view.list.rows.iter().find(|r| r.name == "Room 15").unwrap().command.clone().unwrap();
    h.frame += 20;
    assert_eq!(h.key(Key::Enter, Modifiers::NONE).out.commands, [wanted.clone()]);
    assert_eq!(h.key(Key::Space, Modifiers::NONE).out.commands, [wanted]);
}

#[test]
fn a_warning_is_reachable_even_when_an_information_notice_would_wait() {
    let mut h = named("thirty-speakers-on-room-15-notice", 1.0);
    h.cap = 480.0;
    assert!(!h.settle().out.parts[3].is_positive());
    use stream_to_speaker::model::command::NoticeKind;
    for kind in [NoticeKind::SettingsLoad, NoticeKind::SettingsSave, NoticeKind::RefusedInGroup, NoticeKind::RestartPending, NoticeKind::AdapterOff] {
        h.view.notice.as_mut().unwrap().kind = kind;
        assert!(h.settle().out.parts[3].is_positive(), "{kind:?}");
    }
}

#[test]
fn the_pc_caption_shows_the_return_output_and_the_selected_output_only_once() {
    let mut h = named("pc-outputs-open", 1.25);
    let f = h.settle();
    let pc = &h.view.list.this_pc;
    assert!(pc.marked && !pc.outputs.is_empty());
    assert!(!f.texts.iter().any(|t| t.words == pc.output && get(&f, &pc.spoken).rect.contains(t.rect.center())));
    let mut s = samples::named("kitchen-playing");
    s.outputs = samples::named("pc-outputs-open").outputs;
    h.view = panel(&s);
    let f = h.settle();
    let pc = &h.view.list.this_pc;
    assert!(f.texts.iter().any(|t| t.words == pc.output && get(&f, &pc.spoken).rect.contains(t.rect.center())));
}

#[test]
fn the_pc_hint_and_empty_search_are_centred_under_the_list() {
    for (sample, words) in [("pc-plain", "Click a speaker to play this PC’s sound on it."), ("none-found", "No network speakers in the list yet.")] {
        let frame = named(sample, 1.25).settle();
        let line = frame.texts.iter().find(|t| t.words == words).unwrap().rect;
        let block = if sample == "none-found" {
            let button = get(&frame, "Search again").rect;
            frame.shapes.iter().find_map(|shape| match shape {
                Shape::Rect(r) if r.rect.contains_rect(line) && r.rect.contains_rect(button)
                    && frame.out.parts[2].contains_rect(r.rect) && r.rect.width() < frame.out.parts[2].width() => Some(r.rect),
                _ => None,
            }).expect("the search result card contains its title and retry button")
        } else { line };
        assert!((block.center().y - frame.out.parts[2].center().y).abs() < 2.0);
    }
}

#[test]
fn a_long_name_gets_its_own_line_above_its_status() {
    let mut h = named("long-names", 1.25);
    let f = h.settle();
    let row = h.view.list.rows.iter().find(|r| r.name.contains("Dining Room + Kitchen")).unwrap();
    let bounds = get(&f, &row.spoken).rect;
    let name = f.texts.iter().find(|t| t.words == row.name && bounds.contains(t.rect.center())).unwrap();
    let status = f.texts.iter().find(|t| Some(&t.words) == row.text.as_ref() && bounds.contains(t.rect.center())).unwrap();
    assert!(bounds.height() >= 48.0 && status.rect.top() >= name.rect.bottom() - 1.0);
}

#[test]
fn a_long_speaker_row_keeps_whole_characters_at_both_ends() {
    for cluster in ["e\u{301}", "👩🏽‍💻", "室"] {
        let mut h = named("long-names", 1.25);
        let row = h.view.list.rows.iter_mut().find(|r| r.grey).unwrap();
        row.name = cluster.repeat(90);
        let spoken = row.spoken.clone();
        let f = h.settle();
        let bounds = get(&f, &spoken).rect;
        let (start, end) = f.texts.iter().filter(|t| bounds.contains(t.rect.center()))
            .find_map(|t| t.words.split_once('…')).unwrap();
        for kept in [start, end] {
            assert!(!kept.is_empty() && kept.replace(cluster, "").is_empty(), "{kept}");
        }
    }
}

#[test]
fn a_notice_that_arrives_under_the_pointer_blocks_a_click_until_it_moves_three_points() {
    let mut h = named("kitchen-playing", 1.25);
    let before = h.settle();
    let row = h.view.list.rows.iter().find(|r| r.name == "Office").unwrap().clone();
    let at = get(&before, &row.spoken).rect.center();
    h.frame(vec![Event::PointerMoved(at)]);
    h.view.notice = panel(&samples::named("notice-update")).notice;
    h.frame += 20;
    assert!(h.settle().out.parts[3].is_positive());
    assert!(h.click(at + vec2(2.0, 0.0)).is_empty());
    assert_eq!(h.click(at + vec2(4.0, 0.0)), [row.command.unwrap()]);
}

#[test]
fn the_limit_explanation_stays_visible_after_a_keyboard_push() {
    let mut h = named("kitchen-volume-limit", 1.0);
    let v = h.view.place.volume.clone().unwrap();
    h.settle();
    h.tab_to(&v.mute_spoken, Modifiers::NONE);
    h.tab_to(&v.spoken, Modifiers::NONE);
    h.key(Key::ArrowRight, Modifiers::NONE);
    let frame = h.settle();
    assert!(frame.texts.iter().any(|t| Some(&t.words) == v.tip.as_ref()));
}

#[test]
fn a_clipped_heading_keeps_its_full_name_for_hover_and_accessibility() {
    use egui::accesskit::Role;
    let mut h = named("kitchen-playing", 1.25);
    h.ctx.enable_accesskit();
    let title = "Living Room and Dining Room Speakers on the Upstairs Landing (192.168.1.7)";
    h.view.place.name = title.into();
    let first = h.settle();
    let heading = first.texts.iter().find(|t| t.words.starts_with("Living Room") && t.words.ends_with("(192.168.1.7)") && t.words.contains('…')).unwrap();
    assert!(!heading.cut);
    assert!(first.tree.unwrap().nodes.iter().any(|(_, n)| n.role() == Role::Label && n.name() == Some(title)));
    h.frame(vec![Event::PointerMoved(heading.rect.center())]);
    h.frame += 25;
    assert!(h.settle().texts.iter().any(|t| t.words == title && !t.cut));
}

#[test]
fn a_limited_track_has_dots_only_above_its_tick() {
    let dots = |frame: Frame| frame.shapes.into_iter().filter_map(|shape| match shape {
        Shape::Circle(c) if c.radius == 1.0 && c.center.y > 65.0 && c.center.y < 100.0 => Some(c.center.x),
        _ => None,
    }).collect::<Vec<_>>();
    let mut limited = named("kitchen-volume-limit", 1.0);
    let positions = dots(limited.settle());
    assert!(positions.len() >= 4 && positions.windows(2).all(|p| (p[1] - p[0] - 4.0).abs() < 0.01));
    limited.view.place.volume.as_mut().unwrap().limit = None;
    assert!(dots(limited.settle()).is_empty());
}

#[test]
fn reduced_motion_keeps_the_playing_bars_still_and_in_the_playing_colour() {
    let mut h = named("kitchen-playing", 1.0);
    let bars = |f: Frame| f.shapes.into_iter().filter_map(|s| match s {
        Shape::Rect(r) if r.rect.left() < 40.0 && r.rect.top() > 35.0 && r.rect.bottom() < 70.0 && r.rect.width() < 4.0 => Some((r.rect, r.fill)),
        _ => None,
    }).collect::<Vec<_>>();
    h.ctx.style_mut(|s| s.animation_time = 0.0);
    let a = bars(h.settle());
    assert_eq!(a.len(), 4);
    h.frame += 6;
    assert_eq!(a, bars(h.frame(vec![])));
    h.ctx.style_mut(|s| s.animation_time = 0.083);
    let moving = bars(h.frame(vec![]));
    assert_ne!(a, moving);
    assert!(moving.iter().all(|(_, colour)| *colour == a[0].1));
}

#[test]
fn the_contrast_theme_colours_the_playing_state_question_links_and_actions() {
    use stream_to_speaker::ui::{preview::CONTRAST, theme};
    let mut h = named("kitchen-playing", 2.25);
    theme::apply(&h.ctx, Mode::Contrast(CONTRAST));
    let frame = h.settle();
    let has_fill = |f: &Frame, color| f.shapes.iter().any(|s| matches!(s, Shape::Rect(r) if r.fill == color));
    let has_text = |f: &Frame, words: &str, color| f.shapes.iter().any(|s| matches!(s,
        Shape::Text(t) if t.galley.text() == words && t.override_text_color
            .or_else(|| t.galley.job.sections.first().map(|s| s.format.color)
                .filter(|c| *c != egui::Color32::PLACEHOLDER)).unwrap_or(t.fallback_color) == color));
    assert!(has_fill(&frame, CONTRAST.highlight));
    assert!(has_text(&frame, "Kitchen", CONTRAST.text));
    assert!(has_text(&frame, "Playing", CONTRAST.text));
    assert!(has_text(&frame, "Settings", CONTRAST.link));
    let row = get(&frame, &h.view.list.rows.iter().find(|r| r.name == "Office").unwrap().spoken).rect;
    let hovered = h.frame(vec![Event::PointerMoved(row.center())]);
    assert!(hovered.shapes.iter().any(|s| matches!(s, Shape::Rect(r)
        if r.stroke.color == CONTRAST.highlight && r.fill == egui::Color32::TRANSPARENT && row.contains(r.rect.center()))));
    h.frame(vec![Event::PointerGone]);
    h.view = panel(&samples::named("question"));
    let frame = h.settle();
    assert!(has_fill(&frame, CONTRAST.button));
    assert!(has_text(&frame, "Cancel", CONTRAST.button_text));
}


#[test]
fn the_delay_check_lane_steps_and_sentences_fit_in_both_themes() {
    use stream_to_speaker::settings::views::scenes::delay_check_example;
    use stream_to_speaker::shell::page::{show_view, ViewState};
    use stream_to_speaker::ui::theme::Theme;
    let matching = &[
        "Adjust the delay until the ball crosses the center mark on each tick you hear.",
        "Once every 4 ticks, the tick sounds higher and the center mark lights up.",
        "Delay", "0.26 s", "Tick before the ball?", "Shorter", "Tick after the ball?", "Longer",
        "0.01 s", "0.1 s", "Use Left or Right for 0.01 s, or hold Shift for 0.1 s.", "Done", "I hear no ticks",
    ][..];
    for (state, words) in [
        ("before", &["Kitchen will play ticks instead of this PC’s sound until you finish the check.", "Start ticks"][..]),
        ("approach", matching),
        ("high-tick", matching),
        ("result", &["about 0.26 s delay", "Kitchen plays about 0.26 s after this PC."][..]),
        ("no-ticks", &["Played nothing on Kitchen last time", "Switch Kitchen back to AirPlay · Buffered?", "Back to AirPlay · Buffered"][..]),
    ] {
        for scale in [1.0, 1.25, 2.0, 3.0] {
            for mode in [Mode::Light, Mode::Dark] {
                let ctx = preview::context(stream_to_speaker::fonts::definitions(&[], &mut |_| None).0, mode);
                let (mut page, snap) = delay_check_example(state);
                let mut view_state = ViewState::default();
                let mut draw = |time| ctx.run(preview::input(vec2(WIDTH, 2400.0), scale, time), |ctx| {
                    egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                        show_view(ui, &mut page, &snap, &mut view_state, 0);
                    });
                });
                draw(0.0);
                draw(0.05);
                let frame = draw(0.1);
                let mut texts = Vec::new();
                for shape in &frame.shapes { collect(&shape.shape, &mut texts, &mut Vec::new()); }
                for word in words.iter().copied().chain(["Check the delay", "Close"]) {
                    assert!(texts.iter().any(|t| t.words == word && !t.cut && t.rect.right() <= WIDTH),
                        "{state} at {scale}: missing or clipped {word}; bounds {:?}", texts.iter().filter(|t| t.words == word).map(|t| t.rect).collect::<Vec<_>>());
                }
                if !matches!(state, "approach" | "high-tick") { continue; }
                for amount in ["0.01 s", "0.1 s"] {
                    assert_eq!(texts.iter().filter(|t| t.words == amount).count(), 2);
                }
                let colors = Theme::new(mode).c;
                let lane = frame.shapes.iter().find_map(|s| match &s.shape {
                    Shape::Rect(r) if r.fill == colors.chrome && r.rect.height() == 54.0 => Some(r.rect),
                    _ => None,
                }).expect("wide lane");
                assert!(lane.width() >= WIDTH - 40.0 && lane.left() >= 0.0 && lane.right() <= WIDTH);
                let lit = state == "high-tick";
                let mark_size = if lit { vec2(8.0, 46.0) } else { vec2(2.0, 34.0) };
                let mark_ink = if lit { colors.accent } else { colors.text_secondary };
                assert!(frame.shapes.iter().any(|s| matches!(&s.shape, Shape::Rect(r)
                    if r.rect == Rect::from_center_size(lane.center(), mark_size) && r.fill == mark_ink)));
                let ball = frame.shapes.iter().find_map(|s| match &s.shape {
                    Shape::Circle(c) if c.radius == 8.0 && c.fill == colors.accent && lane.contains(c.center) => Some(c.center),
                    _ => None,
                }).expect("ball in lane");
                assert_eq!(ball.y, lane.center().y);
                if lit { assert_eq!(ball.x, lane.center().x); }
                else { assert!(ball.x < lane.center().x - 30.0); }
            }
        }
    }
}

#[test]
fn spaces_in_a_typed_room_never_activate_the_focused_row() {
    use stream_to_speaker::{
        model::{command::FirstRunAction, view::view},
        shell::{main_window::MainWindow, Ask},
    };
    for sample in ["pc-plain", "pc-welcome-pick"] {
        let snap = view(samples::named(sample), None, false, 1);
        let living = snap.panel.list.rows.iter().find(|r| r.name.starts_with("Living Room")).unwrap();
        let expected = if sample == "pc-plain" { living.command.clone().unwrap() }
            else { Command::FirstRunAction(FirstRunAction::Chime(living.place.speaker().unwrap())) };
        for pause in [0.05, 2.05] {
            for sends_text in [false, true] {
                let ctx = named(sample, 1.25).ctx;
                let mut window = MainWindow::new(None, None);
                let mut frame = |time, events| {
                    let mut commands = Vec::new();
                    let mut input = preview::input(vec2(WIDTH, 700.0), 1.25, time);
                    input.events = events;
                    let _ = ctx.run(input, |ctx| {
                        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                            let body = window.draw(ui, &snap, true, 700.0);
                            commands.extend(body.commands);
                            commands.extend(body.asks.into_iter().filter_map(|a| match a { Ask::Command(c) => Some(c), _ => None }));
                        });
                    });
                    commands
                };
                frame(0.0, vec![]);
                frame(0.05, vec![Event::Text("living".into())]);
                let mut events = vec![key_event(Key::Space, Modifiers::NONE, true)];
                if sends_text { events.push(Event::Text(" ".into())); }
                let commands = frame(0.05 + pause, events);
                assert!(commands.is_empty(), "{sample}, pause {pause}, text event {sends_text}: {commands:?}");
                frame(0.10 + pause, vec![key_event(Key::Space, Modifiers::NONE, false), Event::Text("room".into())]);
                assert_eq!(frame(0.15 + pause, vec![key_event(Key::Enter, Modifiers::NONE, true)]), [expected.clone()]);
            }
        }
    }
}

#[test]
fn field_rule_arrows_choose_the_next_playback_row() {
    each_at(&[1.25], |name, h| {
        let About::Delay(d) = &h.view.about else { return };
        let DelayHead::Ways { lines, .. } = &d.head else { return };
        if d.dimmed || lines.len() < 2 { return; }
        let index = lines.iter().position(|w| w.chosen).unwrap();
        let chosen = lines[index].spoken.clone();
        let expected = lines[(index + 1) % lines.len()].command.clone();
        let f = h.settle();
        h.click(get(&f, &chosen).rect.center());
        let result = h.frame(vec![key_event(Key::ArrowDown, Modifiers::NONE, true)]);
        assert_eq!(result.out.commands, expected.into_iter().collect::<Vec<_>>(), "{name}");
    });
}
