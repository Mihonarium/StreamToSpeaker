//! The phone page: the panel on a phone, as the page and the API's
//! `GET /api/status` get it. Everything a person reads comes from the
//! panel's own words; the page only lays them out.
//!
//! What a phone can do is what the panel offers, less what only the app's
//! own windows may do: switch to This PC or a speaker that can play now,
//! set the volume, remove or add delay. Pairing, questions before a switch
//! and everything in Settings stay on the PC.

use serde::Serialize;

use super::command::{Command, DelayStep};
use super::panel::{About, DelayHead, DelayRow, Mark, Row, Sign};
use super::situation::{RowState, Spot};
use super::text::{t, Lang};
use super::view::View;

/// The id that names This PC wherever the API names a place
/// (`POST /api/select` with `{"id": "this-pc"}`).
pub const THIS_PC_ID: &str = "this-pc";

/// Where the sound plays and what can be done about it, now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    /// Changes whenever anything on the page would.
    pub version: u64,
    pub place: PlaceNow,
    /// This PC, then every speaker the panel lists, in its order.
    pub places: Vec<Entry>,
    /// The search's line while the panel shows one (*Looking for
    /// speakers…*).
    pub search: Option<String>,
    /// The delay control of the speaker that is the place, while the panel
    /// shows one.
    pub delay: Option<DelayPart>,
    /// What the panel says about the place instead: a note, or a line.
    pub message: Option<Message>,
}

/// Line 1, line 2 and the volume of the place.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlaceNow {
    /// [`THIS_PC_ID`] or the speaker's id.
    pub id: String,
    pub name: String,
    /// This PC's output in use (*Speakers*).
    pub output: Option<String>,
    /// Line 2: *Playing*, *Nothing playing*, *Connecting…*
    pub state: String,
    /// `playing`, `still`, `busy` or `warn`: the sign before line 2.
    pub sign: &'static str,
    pub volume: Option<Volume>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Volume {
    pub level: u8,
    pub muted: bool,
    /// What the panel shows where the number is.
    pub number: String,
    /// The highest level that can be chosen (a volume limit), else 100.
    pub max: u8,
    /// Whether the slider can be moved.
    pub enabled: bool,
    /// *Kitchen volume*
    pub label: String,
    /// *Mute Kitchen* or *Unmute Kitchen*
    pub mute_label: String,
}

/// One row of the list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    /// [`THIS_PC_ID`] or the speaker's id, for `POST /api/select`.
    pub id: String,
    pub name: String,
    /// The row's state (*Not found*, *Connecting…*) or This PC's output.
    pub state: Option<String>,
    /// It is the place.
    pub current: bool,
    /// A tap switches to it.
    pub can_switch: bool,
    /// The row carries the warning mark.
    pub warn: bool,
    /// A switch to it is under way.
    pub busy: bool,
    /// What a screen reader says for the row.
    pub spoken: String,
}

/// The delay control, laid out for a thumb: one column under each symptom.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DelayPart {
    pub speaker_id: String,
    /// *Kitchen is about 150 ms behind the picture.*, or the way in use
    /// with its delay where there are several.
    pub text: String,
    /// *Sound behind the picture?* with its *Remove* buttons, then *Sound
    /// breaking up?* with its *Add* buttons.
    pub columns: Vec<Column>,
    /// *Removing… 75 ms to go*, a limit, what a change costs.
    pub line: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Column {
    pub question: String,
    /// The larger step first, so that the smaller one is nearer the thumb.
    pub buttons: Vec<Step>,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Step {
    /// *Remove 25 ms*
    pub label: String,
    /// `remove` or `add`, for `POST /api/delay`.
    pub change: &'static str,
    pub ms: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Message {
    pub title: Option<String>,
    pub text: String,
    pub warn: bool,
}

/// The words the page needs before it can ask the app anything, and when
/// it can't: put into the page as it is served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageWords {
    /// The page's language, as HTML names it.
    pub code: &'static str,
    pub title: String,
    /// *Can't reach DESKTOP-7Q. Last update {time}.*: the page fills in
    /// the time of its last update.
    pub cant_reach: String,
    /// *Try DESKTOP-7Q again*
    pub try_again: String,
    pub link_gone: String,
    /// The name of the × that closes a message.
    pub close: String,
}

/// `pc` is this PC's name, as people know it on their network.
pub fn page_words(lang: Lang, pc: &str) -> PageWords {
    PageWords {
        code: match lang {
            Lang::English => "en",
            #[cfg(test)]
            Lang::Test => "x-test",
        },
        title: t!(lang, AppName),
        cant_reach: t!(lang, PhoneCantReach, pc = pc, time = "{time}"),
        try_again: t!(lang, TrySpeakerAgain, speaker = pc),
        link_gone: t!(lang, PhoneLinkGone),
        close: t!(lang, Close),
    }
}

/// The id of the place line 1 names.
pub fn place_id(view: &View) -> String {
    match &view.scene.situation.spot {
        Spot::ThisPc(_) => THIS_PC_ID.to_string(),
        Spot::Speaker(id) => id.as_str().to_string(),
    }
}

/// The page's view of `view`.
pub fn status(view: &View) -> Status {
    let panel = &view.panel;
    let place = &panel.place;
    let sign = match place.state.sign {
        Sign::Bars => "playing",
        Sign::Still => "still",
        Sign::Spinner | Sign::SpinnerWarn => "busy",
        Sign::Warn => "warn",
    };
    let volume = place.volume.as_ref().map(|v| Volume {
        level: v.level,
        muted: v.muted,
        number: v.number.clone(),
        max: v.limit.unwrap_or(100).min(100),
        enabled: !v.dimmed && v.owner.is_some(),
        label: v.spoken.clone(),
        mute_label: v.mute_spoken.clone(),
    });
    let pc = &panel.list.this_pc;
    let mut places = vec![Entry {
        id: THIS_PC_ID.to_string(),
        name: pc.name.clone(),
        state: Some(pc.output.clone()),
        current: pc.marked,
        can_switch: !pc.marked && pc.command.is_some(),
        warn: false,
        busy: false,
        spoken: pc.tooltip.clone().unwrap_or_else(|| pc.name.clone()),
    }];
    let folded = panel.list.more.iter().flat_map(|fold| &fold.rows);
    places.extend(panel.list.rows.iter().chain(folded).map(entry));
    let (delay, message) = match &panel.about {
        About::Delay(d) => (Some(delay_part(view.lang, d)), None),
        About::Note(n) => (
            None,
            Some(Message { title: Some(n.title.clone()), text: n.sentence.clone(), warn: n.mark == Mark::Warn }),
        ),
        // A question waits for an answer in the app's own windows.
        About::Question(q) => (None, Some(Message { title: Some(q.title.clone()), text: q.sentence.clone(), warn: false })),
        About::Line { text, .. } => (None, Some(Message { title: None, text: tapped(view.lang, text), warn: false })),
        About::Empty => (None, None),
    };
    Status {
        version: view.version,
        place: PlaceNow {
            id: place_id(view),
            name: place.name.clone(),
            output: place.output.clone(),
            state: place.state.text.clone(),
            sign,
            volume,
        },
        places,
        search: panel.list.search.as_ref().map(|s| s.text.clone()),
        delay,
        message,
    }
}

/// The panel's line, with *Tap* where the panel says *Click*: a phone is
/// tapped.
fn tapped(lang: Lang, line: &str) -> String {
    if line == t!(lang, ClickSpeaker) {
        t!(lang, PhoneTapSpeaker)
    } else if line == t!(lang, ClickSpeakerApps) {
        t!(lang, PhoneTapSpeakerApps)
    } else {
        line.to_string()
    }
}

fn entry(row: &Row) -> Entry {
    // A switch the app would ask about first (a speaker playing something
    // else) is offered as the panel offers it: the app refuses it from a
    // phone, and its answer says where to make it.
    let id = row.place.speaker().map(|s| s.as_str().to_string()).unwrap_or_default();
    Entry {
        id,
        name: row.name.clone(),
        state: row.text.clone(),
        current: row.marked,
        can_switch: !row.marked && !row.grey && matches!(row.command, Some(Command::Switch { .. })),
        warn: row.mark == Some(Mark::Warn),
        busy: row.state == RowState::Connecting,
        spoken: row.spoken.clone(),
    }
}

fn delay_part(lang: Lang, d: &super::panel::DelayControls) -> DelayPart {
    let text = match &d.head {
        DelayHead::One(f) => [f.before.as_str(), &f.figure, &f.after].concat(),
        DelayHead::Ways { lines, label } => lines.iter().find(|l| l.chosen).map(|l| l.spoken.clone()).unwrap_or_else(|| label.clone()),
    };
    let column = |row: &DelayRow| {
        let step = |act: &super::panel::Act| match &act.command {
            Command::ChangeDelay { step: DelayStep::Remove(ms), .. } => {
                Some(Step { label: t!(lang, RemoveMs, ms = *ms), change: "remove", ms: *ms })
            }
            Command::ChangeDelay { step: DelayStep::Add(ms), .. } => {
                Some(Step { label: t!(lang, AddMs, ms = *ms), change: "add", ms: *ms })
            }
            _ => None,
        };
        Column {
            question: row.question.clone(),
            buttons: [&row.large, &row.small].into_iter().filter_map(step).collect(),
            enabled: row.enabled && !d.dimmed,
        }
    };
    DelayPart {
        speaker_id: d.speaker.as_str().to_string(),
        text,
        columns: d.rows.iter().map(column).collect(),
        line: d.line.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::samples;
    use super::super::view::view;
    use super::*;

    fn status_of(sample: &str) -> Status {
        status(&view(samples::named(sample), Some(&samples::kitchen()), false, 1))
    }

    #[test]
    fn a_speaker_that_plays_shows_its_volume_and_its_delay_in_the_panels_words() {
        let s = status_of("kitchen-playing");
        assert_eq!(s.place.name, "Kitchen");
        assert_eq!(s.place.state, "Playing");
        assert_eq!(s.place.sign, "playing");
        let v = s.place.volume.as_ref().unwrap();
        assert!(v.enabled);
        assert_eq!(v.label, "Kitchen volume");
        let d = s.delay.as_ref().expect("the delay control");
        assert_eq!(d.speaker_id, samples::kitchen().as_str());
        let words: Vec<(&str, Vec<&str>)> =
            d.columns.iter().map(|c| (c.question.as_str(), c.buttons.iter().map(|b| b.label.as_str()).collect())).collect();
        assert_eq!(
            words,
            [
                ("Sound behind the picture?", vec!["Remove 100 ms", "Remove 25 ms"]),
                ("Sound breaking up?", vec!["Add 100 ms", "Add 25 ms"]),
            ]
        );
        assert_eq!((d.columns[0].buttons[1].change, d.columns[0].buttons[1].ms), ("remove", 25));
        assert!(s.message.is_none());
    }

    #[test]
    fn this_pc_is_in_the_list_and_can_be_switched_back_to() {
        let s = status_of("kitchen-playing");
        let pc = &s.places[0];
        assert_eq!((pc.id.as_str(), pc.name.as_str()), (THIS_PC_ID, "This PC"));
        assert!(pc.can_switch && !pc.current);
        let kitchen = s.places.iter().find(|e| e.name == "Kitchen").unwrap();
        assert!(kitchen.current && !kitchen.can_switch);
        // On this PC: This PC is the place, and the speakers are offered.
        let s = status_of("pc-plain");
        assert_eq!(s.place.id, THIS_PC_ID);
        assert!(s.places[0].current && !s.places[0].can_switch);
        assert!(s.places.iter().any(|e| e.name == "Kitchen" && e.can_switch));
        assert!(s.delay.is_none());
    }

    #[test]
    fn a_speaker_the_app_would_ask_about_first_is_offered_as_the_panel_offers_it() {
        // A tap asks the app, which refuses from a phone and says where to
        // switch: a row that looked dead would say nothing.
        let s = status_of("pc-kitchen-playing-something-else");
        let kitchen = s.places.iter().find(|e| e.name == "Kitchen").unwrap();
        assert!(kitchen.can_switch, "{kitchen:?}");
        assert_eq!(kitchen.state.as_deref(), Some("Playing something else"));
    }

    #[test]
    fn the_volume_number_is_the_panels() {
        let s = status_of("kitchen-muted");
        let v = s.place.volume.unwrap();
        assert!(v.muted);
        assert_eq!((v.number.as_str(), v.mute_label.as_str()), ("32", "Unmute Kitchen"));
    }

    #[test]
    fn a_speaker_that_isnt_found_is_listed_but_not_offered() {
        let s = status_of("kitchen-playing");
        let garage = s.places.iter().find(|e| e.name == "Garage").expect("the grey row");
        assert_eq!(garage.state.as_deref(), Some("Not found"));
        assert!(!garage.can_switch);
    }

    #[test]
    fn every_speaker_is_listed_including_those_the_panel_folds() {
        for sample in ["fold-closed", "many-speakers"] {
            let v = view(samples::named(sample), None, false, 1);
            let folded = v.panel.list.more.as_ref().map_or(0, |f| f.rows.len());
            let s = status(&v);
            assert_eq!(s.places.len(), 1 + v.panel.list.rows.len() + folded, "{sample}");
        }
    }

    #[test]
    fn what_the_panel_says_instead_of_the_delay_comes_along() {
        let s = status_of("pc-kitchen-stopped-responding");
        let m = s.message.expect("the note");
        assert!(m.title.is_some() && m.warn, "{m:?}");
        // The panel's hint, in a phone's verb.
        let s = status_of("pc-plain");
        assert_eq!(s.message.map(|m| m.text), Some("Tap a speaker to play this PC’s sound on it.".to_string()));
        for sample in samples::all() {
            let s = status(&view(sample.scene, Some(&samples::kitchen()), false, 1));
            let text = s.message.map(|m| m.text).unwrap_or_default();
            assert!(!text.contains("Click"), "{}: {text}", sample.name);
        }
    }

    #[test]
    fn the_delay_buttons_stop_where_the_panels_do() {
        let s = status_of("kitchen-least-delay");
        let d = s.delay.unwrap();
        assert!(!d.columns[0].enabled && d.columns[1].enabled, "{d:?}");
        assert!(d.line.is_some());
    }

    #[test]
    fn a_way_in_use_names_its_delay() {
        let s = status_of("kitchen-playing");
        let d = s.delay.unwrap();
        assert!(d.text.contains("behind"), "{}", d.text);
    }

    #[test]
    fn the_words_for_when_the_app_cant_be_asked() {
        let w = page_words(Lang::English, "DESKTOP-7Q");
        assert_eq!(w.cant_reach, "Can’t reach DESKTOP-7Q. Last update {time}.");
        assert_eq!(w.try_again, "Try DESKTOP-7Q again");
        assert!(w.link_gone.contains("Control from your phone"), "{}", w.link_gone);
    }

    #[test]
    fn every_sample_makes_a_page_whose_rows_have_ids_and_names() {
        for sample in samples::all() {
            let s = status(&view(sample.scene, Some(&samples::kitchen()), false, 1));
            assert!(s.places.iter().all(|e| !e.id.is_empty() && !e.name.is_empty()), "{}: {:?}", sample.name, s.places);
            assert_eq!(s.places.iter().filter(|e| e.current).count(), 1, "{}", sample.name);
            serde_json::to_string(&s).unwrap();
        }
    }
}
