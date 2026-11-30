//! What is known, per speaker, about each way of sending it sound: the
//! AirPlay version (AirPlay 1 or AirPlay 2) and the stream kind (realtime
//! or buffered).
//!
//! Two kinds of fact go in, kept apart, each with its date and the
//! firmware the speaker announced when it was noted:
//!
//! - what a person said: the speaker plays this way, or stays silent
//!   ([`Heard`]). Nothing in the app infers either: a session can see that
//!   a speaker keeps time with this PC, never that it makes a sound. Only
//!   what the person says next replaces it;
//! - what the app saw go wrong ([`WayFailure`]): the speaker refused the
//!   buffered stream or every anchor of it, or it keeps a clock of its own
//!   while the session times its audio on this PC's. A session on that way
//!   whose arrangement comes up clears it.
//!
//! The record is kept with the speaker's other settings
//! (`SpeakerSettings::airplay_ways`), one entry per way at most. The app's
//! own decisions use a fact only on the firmware it was noted on
//! ([`same_firmware`]).

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::airplay::discovery::Transport;

/// The stream kind of a way of sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    /// Realtime over UDP: every AirPlay 1 session, and AirPlay 2's type 96
    /// (the general path and the HomePod profile).
    Realtime,
    /// AirPlay 2's buffered stream (type 103 over TCP).
    Buffered,
}

/// One way of sending sound to an AirPlay speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AirPlayWay {
    pub transport: Transport,
    pub stream: Stream,
}

impl AirPlayWay {
    pub const AIRPLAY1: Self = Self { transport: Transport::RaopLegacy, stream: Stream::Realtime };
    pub const AIRPLAY2_REALTIME: Self = Self { transport: Transport::AirPlay2, stream: Stream::Realtime };
    pub const AIRPLAY2_BUFFERED: Self = Self { transport: Transport::AirPlay2, stream: Stream::Buffered };
}

/// What a person said they hear on a way of sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Heard {
    Plays,
    Silent,
}

/// Why the app noted a way of sending as failed on a speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WayFailure {
    /// Over PTP the speaker announced a clock of its own and never asked
    /// for this PC's (no Delay_Req), while the session timed its audio on
    /// this PC's clock (see `airplay::evidence::ClockContact`).
    KeepsItsOwnClock,
    /// The speaker answered the buffered stream's SETUP with a refusal (a
    /// status other than 200); the session went on with the realtime
    /// stream.
    BufferedSetupRefused,
    /// The speaker took the buffered stream's SETUP and refused every
    /// anchor (SETRATEANCHORTIME) for as long as the session tried, while
    /// its clock and this PC's reached each other.
    BufferedAnchorRefused,
}

impl WayFailure {
    /// The speaker refused the buffered stream, at its SETUP or at every
    /// anchor.
    pub fn is_buffered_refusal(self) -> bool {
        matches!(self, WayFailure::BufferedSetupRefused | WayFailure::BufferedAnchorRefused)
    }
}

/// What a person said, when (seconds since 1970), and on what firmware.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonSaid {
    pub says: Heard,
    pub at: u64,
    /// What the speaker announced about its software then
    /// (`AirPlayRenderer::firmware`); `None` when it announced nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
}

/// A failure the app noted: why, when it last saw it (seconds since 1970)
/// and on what firmware.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub why: WayFailure,
    pub at: u64,
    /// What the speaker announced about its software then
    /// (`AirPlayRenderer::firmware`); `None` when it announced nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
}

/// What is known about one way of sending to one speaker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WayRecord {
    pub transport: Transport,
    pub stream: Stream,
    /// What a person last said about this way; `None`: nobody said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard: Option<PersonSaid>,
    /// The last failure the app saw on this way, until a session on it
    /// comes up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Failed>,
}

impl WayRecord {
    pub fn way(&self) -> AirPlayWay {
        AirPlayWay { transport: self.transport, stream: self.stream }
    }

    /// What a person said of this way, if they said it on `firmware`.
    pub fn heard_on(&self, firmware: Option<&str>) -> Option<Heard> {
        self.heard.as_ref().filter(|h| same_firmware(h.firmware.as_deref(), firmware)).map(|h| h.says)
    }

    /// A person said this way stays silent on this speaker, on `firmware`.
    pub fn silent_on(&self, firmware: Option<&str>) -> bool {
        self.heard_on(firmware) == Some(Heard::Silent)
    }

    /// The failure the app saw on this way, if it saw it on `firmware`.
    pub fn failure_on(&self, firmware: Option<&str>) -> Option<&Failed> {
        self.failed.as_ref().filter(|f| same_firmware(f.firmware.as_deref(), firmware))
    }

    fn is_empty(&self) -> bool {
        self.heard.is_none() && self.failed.is_none()
    }
}

/// The parts of a firmware line (`AirPlayRenderer::firmware`): `os=27.2
/// airplay=1005.13.2 fw=p20.1` gives `("os", "27.2")` and so on. Text
/// that isn't `key=value` names no part.
fn parts(line: &str) -> impl Iterator<Item = (&str, &str)> {
    line.split_whitespace().filter_map(|part| part.split_once('='))
}

/// Whether two firmware lines can describe the same firmware: no part that
/// both name differs. A part only one of them names, and a line that is
/// missing, is unknown rather than different: a speaker is read from one
/// of its two announcements or from both, and they needn't carry the same
/// parts, so one firmware can give lines with more or fewer parts.
pub fn same_firmware(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return true };
    parts(a).all(|(key, value)| parts(b).all(|(k, v)| k != key || v == value))
}

/// The firmware line to keep with a fact noted now on `now`, replacing a
/// fact noted on `before`: where the two lines share a part and agree on
/// every part they share, both views are of one firmware, and the line
/// keeps the parts of both (so a later view with more parts is still
/// compared on all of them); otherwise `now`'s line as it is.
fn kept_firmware(before: Option<&str>, now: Option<&str>) -> Option<String> {
    let (Some(before), Some(now_line)) = (before, now) else { return now.map(String::from) };
    let shared = parts(before).any(|(key, _)| parts(now_line).any(|(k, _)| k == key));
    if !shared || !same_firmware(Some(before), now) {
        return now.map(String::from);
    }
    let mut line = now_line.to_string();
    for (key, value) in parts(before).filter(|(key, _)| !parts(now_line).any(|(k, _)| k == *key)) {
        line.push_str(&format!(" {key}={value}"));
    }
    Some(line)
}

/// The entry for `way`, if there is one.
pub fn find(ways: &[WayRecord], way: AirPlayWay) -> Option<&WayRecord> {
    ways.iter().find(|w| w.way() == way)
}

/// The entry for `way`, made when there is none.
fn entry(ways: &mut Vec<WayRecord>, way: AirPlayWay) -> &mut WayRecord {
    let i = match ways.iter().position(|w| w.way() == way) {
        Some(i) => i,
        None => {
            ways.push(WayRecord { transport: way.transport, stream: way.stream, heard: None, failed: None });
            ways.len() - 1
        }
    };
    &mut ways[i]
}

/// Note what a person said about `way` on `firmware`: it replaces what was
/// said of it before, on whatever firmware. What the app saw stays as it
/// was. Returns whether the record changed.
pub fn note_heard(ways: &mut Vec<WayRecord>, way: AirPlayWay, firmware: Option<&str>, says: Heard, at: u64) -> bool {
    let before = ways.clone();
    let w = entry(ways, way);
    let firmware = kept_firmware(w.heard.as_ref().and_then(|h| h.firmware.as_deref()), firmware);
    w.heard = Some(PersonSaid { says, at, firmware });
    *ways != before
}

/// Note that `way` failed on `firmware` at `at`: it replaces the failure
/// noted before, and a failure seen again takes the newer date, which is
/// what the app's decisions count from. What a person said stays as it
/// was. Returns whether the record changed.
pub fn note_failed(ways: &mut Vec<WayRecord>, way: AirPlayWay, firmware: Option<&str>, why: WayFailure, at: u64) -> bool {
    let before = ways.clone();
    let w = entry(ways, way);
    let firmware = kept_firmware(w.failed.as_ref().and_then(|f| f.firmware.as_deref()), firmware);
    w.failed = Some(Failed { why, at, firmware });
    *ways != before
}

/// A session on `way` came up: the failure noted for it is cleared, on
/// whatever firmware it was seen (the way works now). What a person said
/// stays as it was; an entry left with nothing goes. Returns whether the
/// record changed.
pub fn note_came_up(ways: &mut Vec<WayRecord>, way: AirPlayWay) -> bool {
    let before = ways.clone();
    if let Some(w) = ways.iter_mut().find(|w| w.way() == way) {
        w.failed = None;
    }
    ways.retain(|w| !w.is_empty());
    *ways != before
}

/// Seconds since 1970, the unit the record's dates are in.
pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FW: Option<&str> = Some("os=27.2 airplay=1005.13.2");
    const NEWER: Option<&str> = Some("os=27.3 airplay=1010.1");

    #[test]
    fn a_person_and_the_app_note_facts_side_by_side() {
        let mut ways = Vec::new();
        assert!(note_heard(&mut ways, AirPlayWay::AIRPLAY2_REALTIME, FW, Heard::Silent, 100));
        assert!(note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedAnchorRefused, 200));
        let realtime = find(&ways, AirPlayWay::AIRPLAY2_REALTIME).unwrap();
        assert!(realtime.silent_on(FW) && realtime.failure_on(FW).is_none());
        let buffered = find(&ways, AirPlayWay::AIRPLAY2_BUFFERED).unwrap();
        assert!(buffered.failure_on(FW).is_some() && !buffered.silent_on(FW));
        assert!(find(&ways, AirPlayWay::AIRPLAY1).is_none());
        // The same failure seen again takes the newer date: the app's
        // decisions count from when it was last seen.
        assert!(note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedAnchorRefused, 300));
        assert_eq!(find(&ways, AirPlayWay::AIRPLAY2_BUFFERED).unwrap().failed.as_ref().unwrap().at, 300);
        assert!(!note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedAnchorRefused, 300));
        // A person saying it plays replaces what was said, with its date.
        assert!(note_heard(&mut ways, AirPlayWay::AIRPLAY2_REALTIME, FW, Heard::Plays, 400));
        assert_eq!(
            find(&ways, AirPlayWay::AIRPLAY2_REALTIME).unwrap().heard,
            Some(PersonSaid { says: Heard::Plays, at: 400, firmware: FW.map(String::from) })
        );
    }

    #[test]
    fn a_way_that_comes_up_clears_its_failure_and_never_what_a_person_said() {
        let mut ways = Vec::new();
        note_heard(&mut ways, AirPlayWay::AIRPLAY2_REALTIME, FW, Heard::Silent, 100);
        note_failed(&mut ways, AirPlayWay::AIRPLAY2_REALTIME, FW, WayFailure::KeepsItsOwnClock, 110);
        note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedSetupRefused, 120);
        assert!(note_came_up(&mut ways, AirPlayWay::AIRPLAY2_REALTIME));
        let realtime = find(&ways, AirPlayWay::AIRPLAY2_REALTIME).unwrap();
        assert!(realtime.failure_on(FW).is_none() && realtime.silent_on(FW), "{realtime:?}");
        // An entry left with nothing goes.
        assert!(note_came_up(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED));
        assert!(find(&ways, AirPlayWay::AIRPLAY2_BUFFERED).is_none());
        // Coming up where nothing was noted writes nothing.
        assert!(!note_came_up(&mut ways, AirPlayWay::AIRPLAY1));
        assert_eq!(ways.len(), 1);
    }

    /// What a person said is kept with the firmware it was said on, through
    /// whatever the app notes on another firmware: a way coming up there, a
    /// failure seen there. It applies again on its own firmware.
    #[test]
    fn what_a_person_said_outlives_facts_noted_on_another_firmware() {
        let mut ways = Vec::new();
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, FW, Heard::Silent, 100);
        let w = find(&ways, AirPlayWay::AIRPLAY1).unwrap();
        assert!(w.silent_on(FW) && !w.silent_on(NEWER), "what was said is about the firmware it was said on");
        note_failed(&mut ways, AirPlayWay::AIRPLAY1, NEWER, WayFailure::KeepsItsOwnClock, 200);
        let w = find(&ways, AirPlayWay::AIRPLAY1).unwrap();
        assert_eq!(w.heard, Some(PersonSaid { says: Heard::Silent, at: 100, firmware: FW.map(String::from) }));
        assert!(w.failure_on(NEWER).is_some() && w.failure_on(FW).is_none());
        assert!(note_came_up(&mut ways, AirPlayWay::AIRPLAY1));
        let w = find(&ways, AirPlayWay::AIRPLAY1).unwrap();
        assert!(w.failed.is_none() && w.silent_on(FW), "{w:?}");
        // A failure seen on another firmware than what is noted replaces it.
        note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedSetupRefused, 300);
        note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, NEWER, WayFailure::BufferedAnchorRefused, 400);
        let failed = find(&ways, AirPlayWay::AIRPLAY2_BUFFERED).unwrap().failed.clone().unwrap();
        assert_eq!(failed, Failed { why: WayFailure::BufferedAnchorRefused, at: 400, firmware: NEWER.map(String::from) });
    }

    /// Two lines are another firmware only where they name a part with
    /// different values: a part one of them lacks, or a missing line, is
    /// unknown. A fact noted again on a view of the same firmware keeps the
    /// parts of both views.
    #[test]
    fn firmware_lines_differ_only_on_a_part_both_name() {
        let raop_only = Some("os=27.2 airplay=1005.13.2");
        let both = Some("os=27.2 airplay=1005.13.2 fw=p20.1");
        let airplay_only = Some("airplay=1005.13.2 fw=p20.1");
        for (a, b) in [(raop_only, both), (both, airplay_only), (raop_only, airplay_only), (None, both), (both, None), (None, None)] {
            assert!(same_firmware(a, b) && same_firmware(b, a), "{a:?} / {b:?}");
        }
        assert!(!same_firmware(both, Some("os=27.2 airplay=1005.13.2 fw=p20.2")));
        assert!(!same_firmware(raop_only, NEWER));
        assert!(same_firmware(Some("garbled"), FW), "text that names no part is unknown");

        let mut ways = Vec::new();
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, raop_only, Heard::Silent, 100);
        assert!(find(&ways, AirPlayWay::AIRPLAY1).unwrap().silent_on(both));
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, both, Heard::Silent, 200);
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, raop_only, Heard::Silent, 300);
        let heard = find(&ways, AirPlayWay::AIRPLAY1).unwrap().heard.clone().unwrap();
        assert_eq!((heard.at, heard.firmware.as_deref()), (300, both), "the fw part both views of it showed is kept");
        assert!(!find(&ways, AirPlayWay::AIRPLAY1).unwrap().silent_on(Some("os=27.2 airplay=1005.13.2 fw=p20.2")));
        // A fact noted on another firmware, or on a view that shares no part
        // with the one before, takes the line it was noted on as it is.
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, NEWER, Heard::Plays, 400);
        assert_eq!(find(&ways, AirPlayWay::AIRPLAY1).unwrap().heard.clone().unwrap().firmware.as_deref(), NEWER);
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, Some("fw=p21.0"), Heard::Plays, 500);
        assert_eq!(find(&ways, AirPlayWay::AIRPLAY1).unwrap().heard.clone().unwrap().firmware.as_deref(), Some("fw=p21.0"));
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, None, Heard::Plays, 600);
        assert_eq!(find(&ways, AirPlayWay::AIRPLAY1).unwrap().heard.clone().unwrap().firmware, None);
    }

    /// The saved form: plain words a later version can read, nothing for a
    /// fact nobody noted.
    #[test]
    fn the_saved_form_names_the_way_and_its_facts() {
        let mut ways = Vec::new();
        note_heard(&mut ways, AirPlayWay::AIRPLAY1, None, Heard::Silent, 1_764_460_800);
        note_failed(&mut ways, AirPlayWay::AIRPLAY2_BUFFERED, FW, WayFailure::BufferedAnchorRefused, 1_764_460_900);
        let json = serde_json::to_value(&ways).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"transport": "airplay1", "stream": "realtime", "heard": {"says": "silent", "at": 1_764_460_800u64}},
                {"transport": "airplay2", "stream": "buffered",
                 "failed": {"why": "buffered_anchor_refused", "at": 1_764_460_900u64, "firmware": FW.unwrap()}},
            ])
        );
        let back: Vec<WayRecord> = serde_json::from_value(json).unwrap();
        assert_eq!(back, ways);
    }
}
