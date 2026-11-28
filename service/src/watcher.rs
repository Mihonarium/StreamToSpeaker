//! The app's watcher: a second process of this program that starts the app
//! again when it ends without having said it would (a crash, an error exit,
//! a kill), and that, when it can't keep the app running, pauses what plays
//! into the app's output, gives Windows the PC's own output, gives the app's
//! output its not-running name and says what happened in a window of its
//! own, drawn by Windows rather than by the app.
//!
//! The copy a person starts (from the Start menu, at sign-in, from a
//! shortcut) starts its watcher (`--watch`) once it is sure to run: after
//! it became the session's instance. The watcher starts every later copy
//! itself (`--restarted`), so one watcher sees all the restarts of a run and
//! its rule that a copy which stops again within a minute is not started
//! again holds across them. Console modes (`--headless`, `--list-speakers`,
//! `--web-link`), a copy that hands over to the one already running and the
//! repair helper have no watcher.
//!
//! An end is announced through an event the watcher holds a handle to:
//! [`announce`] at Quit, when Windows ends the session or the Restart
//! Manager closes the app, when another copy runs, and
//! [`closing_for_update`] when the app closes for an update. Any other end
//! counts as unannounced. What happened (a panic's message and place, a
//! start that failed and why) is written by the ending copy to a small
//! file, [`RECORD_FILE`], for the watcher's window and the next start's log.
//!
//! The watcher acts [`GRACE`] after an unannounced end: an installer or a
//! task manager that ends the app and its watcher together ends the watcher
//! within that time, so nothing is started again. Installers end the
//! watcher first anyway (they find it by `--watch` on its command line).
//!
//! The decisions are the plain functions [`decide`], [`restart_args`] and
//! [`window_text`]; the loop is [`watch`] over the small [`Host`] trait,
//! whose Windows side is in `watcher/win.rs`.

// Only Windows runs the loop; elsewhere the tests do.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::text::{t, Lang};

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{run_watcher, show_couldnt_start, start_watcher};

/// The first argument of the watcher's command line. Installers look for
/// it to end the watcher before the app.
pub const WATCH_FLAG: &str = "--watch";

/// The option a copy the watcher started again gets, with the watcher's
/// handles.
pub const RESTARTED_FLAG: &str = "--restarted";

/// How long the watcher waits after an unannounced end before it does
/// anything: a kill of the app and its watcher together ends the watcher
/// within this time.
pub const GRACE: Duration = Duration::from_secs(2);

/// A copy the watcher started again that stops within this time is not
/// started again: the watcher gives up.
pub const STOPS_AGAIN_WITHIN: Duration = Duration::from_secs(60);

/// What the ending copy wrote, in the app's local folder.
pub const RECORD_FILE: &str = "ended.json";

// ---------------------------------------------------------------------------
// The app's side: announcing an end, recording one
// ---------------------------------------------------------------------------

/// Why the app is about to end, as it tells its watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Announced {
    /// Quit, from the tray, the panel, Settings, or the window closed
    /// while there is no tray icon.
    Quit,
    /// Windows signs the person out or shuts down, or an installer's
    /// Restart Manager closes the app the same way.
    SessionEnd,
    /// The app closes for an update; the installer starts it again.
    Update,
    /// This copy doesn't run: another copy does, or is quitting.
    NotStarted,
}

/// An error ended this run: an announcement after it (the quit that
/// follows an error) must not hide the error from the watcher.
static FAILED: AtomicBool = AtomicBool::new(false);

/// This end is announced: the app is closing for an update. Call it once
/// the update is certain to happen (its installer has started), right
/// before the app quits: the watcher then doesn't start the app again, and
/// the installer starts it once the update is in.
pub fn closing_for_update() {
    announce(Announced::Update);
}

/// Tell this copy's watcher, if it has one, that the end that follows is
/// announced, so that it doesn't start the app again. Returns at once.
pub fn announce(how: Announced) {
    if FAILED.load(Ordering::Acquire) {
        return;
    }
    log::info!("watcher: this end is announced ({how:?})");
    #[cfg(windows)]
    win::announce();
    #[cfg(not(windows))]
    let _ = how;
}

/// A copy the watcher started again: from now on its ends are told to that
/// watcher (`--restarted <event> <watcher>`, the handles it inherited).
pub fn adopt(event: usize, watcher: usize) {
    #[cfg(windows)]
    win::adopt(event, watcher);
    #[cfg(not(windows))]
    let _ = (event, watcher);
}

/// This copy has a watcher (it started one, or one started it).
pub fn watched() -> bool {
    #[cfg(windows)]
    {
        win::watched()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// After a crash, the watcher decides what happens to Windows' output: it
/// keeps Windows on the app's output for the copy it starts again, or gives
/// it the PC's own output when it gives up. Only while the watcher runs; a
/// copy without one hands the sound back itself.
pub fn takes_over_after_a_crash() -> bool {
    #[cfg(windows)]
    {
        win::watcher_alive()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The panic hook: what happened, where the watcher and the next start read
/// it. A small write that takes none of the app's locks. `place` is where in
/// the code and on which thread; `stack` the return addresses as offsets
/// into the program ([`stack_offsets`]), which the build's symbols turn
/// into names where the shipped program has none.
pub fn record_panic(message: &str, place: &str, stack: Option<String>) {
    let mut record = EndRecord::now(EndKind::Panic, message, Some(place));
    record.stack = stack;
    write_record(record);
}

/// The calling thread's stack as offsets into this program ("0x1a2b3c
/// 0x1a2a10 …"), for a crash record; `None` where it can't be read.
pub fn stack_offsets() -> Option<String> {
    #[cfg(windows)]
    {
        win::stack_offsets()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The app couldn't start (`why`; `error` is what went wrong, in full).
pub fn record_couldnt_start(why: StartFailure, error: &str) {
    FAILED.store(true, Ordering::Release);
    write_record(EndRecord::now(EndKind::CouldntStart(why), error, None));
}

/// The app stops because of an error it can't go on after (its windows
/// ended with one): the quit that follows is not announced.
pub fn record_error(error: &str) {
    FAILED.store(true, Ordering::Release);
    write_record(EndRecord::now(EndKind::Error, error, None));
}

/// What went wrong when the app couldn't start, in the person's terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartFailure {
    /// Another program holds the network port the app serves its sound on.
    PortInUse { port: u16 },
    /// Windows refuses the app that port (reserved, or held exclusively).
    PortRefused { port: u16 },
    /// Anything else: the details say what.
    Other,
}

/// `run`'s error, as the window says it. The stream server reports a port
/// it couldn't have as "HTTP server bind <address> failed: <Windows' text>
/// (os error <code>)": 10048 is a port another program uses, 10013 one
/// Windows refuses (a range it keeps, or a port held exclusively). Any
/// other wording reads as [`StartFailure::Other`], whose window points to
/// the details.
pub fn start_failure(e: &anyhow::Error) -> StartFailure {
    for cause in e.chain() {
        let text = cause.to_string();
        let Some(rest) = text.strip_prefix("HTTP server bind ") else { continue };
        let Some((address, _)) = rest.split_once(" failed") else { continue };
        let Some(port) = address.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) else { continue };
        if text.ends_with("(os error 10048)") {
            return StartFailure::PortInUse { port };
        }
        if text.ends_with("(os error 10013)") {
            return StartFailure::PortRefused { port };
        }
    }
    StartFailure::Other
}

// ---------------------------------------------------------------------------
// The record of an unannounced end
// ---------------------------------------------------------------------------

/// How a copy ended without announcing it, as it wrote it itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndKind {
    Panic,
    /// An error it couldn't go on after.
    Error,
    CouldntStart(StartFailure),
}

/// What the ending copy wrote to [`RECORD_FILE`]; the watcher adds
/// `gave_up` when it gives up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndRecord {
    /// The copy's process.
    pub pid: u32,
    pub kind: EndKind,
    /// The panic's message or the error, in full.
    pub message: String,
    /// Where in the code it panicked, and on which thread.
    #[serde(default)]
    pub at: Option<String>,
    pub version: String,
    /// The commit the program was built from, where the build said.
    #[serde(default)]
    pub commit: Option<String>,
    /// The panicking thread's stack as offsets into the program.
    #[serde(default)]
    pub stack: Option<String>,
    /// When, in seconds since 1970 (UTC).
    pub time: u64,
    /// The watcher gave up after it: the next start begins on this PC.
    #[serde(default)]
    pub gave_up: bool,
}

impl EndRecord {
    fn now(kind: EndKind, message: &str, at: Option<&str>) -> Self {
        EndRecord {
            pid: std::process::id(),
            kind,
            message: message.to_string(),
            at: at.map(str::to_string),
            version: crate::display_version().to_string(),
            commit: crate::build_commit().map(str::to_string),
            stack: None,
            time: unix_now(),
            gave_up: false,
        }
    }

    /// One line for the log.
    pub fn summary(&self) -> String {
        let what = match &self.at {
            Some(at) => format!("{} ({at})", self.message),
            None => self.message.clone(),
        };
        let gave_up = if self.gave_up { "; the watcher gave up" } else { "" };
        format!("{:?} of process {} (version {}): {what}{gave_up}", self.kind, self.pid, self.version)
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Where the record is kept: the app's local folder.
pub(crate) fn record_path() -> Option<PathBuf> {
    crate::folders::local_dir().map(|d| d.join(RECORD_FILE))
}

pub(crate) fn read_record_at(path: &Path) -> Option<EndRecord> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Write `record`, keeping a give-up that no start has acted on yet: a
/// start after the watcher gave up that fails before it began on this PC
/// leaves that for the next start.
pub(crate) fn write_record_at(path: &Path, mut record: EndRecord) {
    if read_record_at(path).is_some_and(|old| old.gave_up) {
        record.gave_up = true;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let _ = std::fs::write(path, bytes);
    }
}

fn write_record(record: EndRecord) {
    if let Some(path) = record_path() {
        write_record_at(&path, record);
    }
}

/// How the previous run of the app ended, as a start needs to know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Previous {
    /// As it should, as far as anything says (or this is the first start).
    Ordinary,
    /// Without saying so, and the watcher started this copy again.
    Restarted,
    /// The watcher couldn't keep it running and gave Windows the PC's own
    /// output: this start begins on this PC.
    GaveUp,
}

/// At a start: how the last run ended, and its record, which stays until
/// [`forget_last_end`].
pub fn last_end(restarted: bool) -> (Previous, Option<EndRecord>) {
    let record = record_path().and_then(|p| read_record_at(&p));
    (previous_from(restarted, record.as_ref()), record)
}

/// Once the start has acted on [`last_end`]: the record goes.
pub fn forget_last_end() {
    if let Some(path) = record_path() {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn previous_from(restarted: bool, record: Option<&EndRecord>) -> Previous {
    if restarted {
        Previous::Restarted
    } else if record.is_some_and(|r| r.gave_up) {
        Previous::GaveUp
    } else {
        Previous::Ordinary
    }
}

// ---------------------------------------------------------------------------
// The arguments of the copies the watcher starts
// ---------------------------------------------------------------------------

/// The arguments of a copy the watcher starts again: the first copy's,
/// without a speaker to switch to (`--player`: the place is kept across a
/// restart, and the person may have switched since), with `--startup`, so
/// that it starts in the tray as quietly as the last one ended.
pub fn restart_args(first: &[OsString]) -> Vec<OsString> {
    let mut args = without_switch(first);
    if !args.iter().any(|a| a == "--startup") {
        args.push("--startup".into());
    }
    args
}

/// The arguments of the copy a person starts with *Start it again*: the
/// first copy's, without `--player` and without `--startup`, so that its
/// window opens.
pub fn fresh_args(first: &[OsString]) -> Vec<OsString> {
    without_switch(first).into_iter().filter(|a| a != "--startup").collect()
}

fn without_switch(first: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(first.len());
    let mut skip = 0;
    for a in first {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if a == "--" {
            break;
        }
        if a == "--player" {
            skip = 1;
            continue;
        }
        if a == RESTARTED_FLAG {
            skip = 2;
            continue;
        }
        if starts_with(a, "--player=") || starts_with(a, "--restarted=") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn starts_with(a: &OsStr, prefix: &str) -> bool {
    a.to_str().is_some_and(|s| s.starts_with(prefix))
}

/// Append `arg` to a Windows command line, quoted the way programs split
/// their command line (the C runtime's rules, which Rust's arguments
/// follow): inside quotes, backslashes before a quote and at the end are
/// doubled.
pub(crate) fn append_arg(line: &mut Vec<u16>, arg: &[u16]) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    if !line.is_empty() {
        line.push(b' ' as u16);
    }
    let plain = !arg.is_empty() && !arg.iter().any(|&c| c == QUOTE || c == b' ' as u16 || c == b'\t' as u16 || c == b'\n' as u16 || c == 0x0b);
    if plain {
        line.extend_from_slice(arg);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0usize;
    for &c in arg {
        if c == BACKSLASH {
            backslashes += 1;
            continue;
        }
        if c == QUOTE {
            line.extend(std::iter::repeat(BACKSLASH).take(backslashes * 2 + 1));
        } else {
            line.extend(std::iter::repeat(BACKSLASH).take(backslashes));
        }
        backslashes = 0;
        line.push(c);
    }
    line.extend(std::iter::repeat(BACKSLASH).take(backslashes * 2));
    line.push(QUOTE);
}

// ---------------------------------------------------------------------------
// The decision after an end
// ---------------------------------------------------------------------------

/// How a watched copy ended, as the watcher sees it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ending {
    pub pid: u32,
    /// It announced the end.
    pub announced: bool,
    /// Its exit code, where Windows gave it.
    pub exit_code: Option<u32>,
    /// What it wrote about its end, if it did.
    pub record: Option<EndRecord>,
}

/// What kind of end it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Announced,
    /// It couldn't start, for this reason.
    CouldntStart(StartFailure),
    /// Anything else: a panic, an error it couldn't go on after, a kill, a
    /// fault Windows ended it for.
    Stopped,
}

impl Ending {
    pub(crate) fn kind(&self) -> Ended {
        if self.announced {
            return Ended::Announced;
        }
        match self.record.as_ref().map(|r| r.kind) {
            Some(EndKind::CouldntStart(why)) => Ended::CouldntStart(why),
            _ => Ended::Stopped,
        }
    }
}

/// What the watcher knows once [`GRACE`] has passed after an end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    pub ended: Ended,
    /// Windows is signing out or shutting down.
    pub session_ending: bool,
    /// A copy of the app runs in this session again (a person started one
    /// meanwhile; it has a watcher of its own).
    pub another_copy: bool,
    /// The copy that ended was one this watcher started again, this long
    /// before it ended.
    pub since_restart: Option<Duration>,
}

/// What the watcher does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing: the end was announced, the session is ending, or another
    /// copy runs.
    Leave,
    StartAgain,
    /// Pause what plays into the app's output, give Windows the PC's own
    /// output, say so, and stop.
    GiveUp,
    /// The copy a person started couldn't start: say why, and stop.
    CouldntStart(StartFailure),
}

pub(crate) fn decide(f: &Facts) -> Step {
    if f.ended == Ended::Announced || f.session_ending || f.another_copy {
        return Step::Leave;
    }
    match (f.ended, f.since_restart) {
        // A copy started again that couldn't start, or stopped again soon.
        (Ended::CouldntStart(_), Some(_)) => Step::GiveUp,
        (_, Some(ran)) if ran < STOPS_AGAIN_WITHIN => Step::GiveUp,
        (Ended::CouldntStart(why), None) => Step::CouldntStart(why),
        _ => Step::StartAgain,
    }
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

/// Where Windows plays after the watcher handed the sound back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoundAfter {
    /// On this output of the PC (its name as This PC's row has it); `moved`:
    /// the watcher put Windows there.
    On { output: String, moved: bool },
    /// Windows couldn't be put on the PC's own output (or the watcher
    /// couldn't tell where it plays).
    MayBeOnApp,
    /// The PC has no sound output at all (none of its own, and not the
    /// app's): nothing plays anywhere.
    NoOutput,
}

/// Which window the watcher shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Window {
    /// It gave up: the app stopped and won't be started again by itself.
    Stopped { sound: SoundAfter },
    /// The copy a person started couldn't start.
    CouldntStart { why: StartFailure, sound: SoundAfter },
}

/// What a person chose in the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    StartAgain,
    CopyDetails,
    Close,
}

/// Every word of a window, and its buttons in order (the first is the
/// default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowText {
    pub title: String,
    pub main: String,
    pub content: String,
    pub buttons: Vec<(Choice, String)>,
    pub show_details: String,
    pub hide_details: String,
    /// The details, as they are copied.
    pub details: String,
    /// The link at the end of the details that copies them, where the
    /// window has no button for it.
    pub copy_link: Option<String>,
    /// Said once the details are copied.
    pub copied: String,
    /// The footer's link to the log folder.
    pub log_folder: String,
}

pub(crate) fn window_text(lang: Lang, window: &Window, details: String) -> WindowText {
    let sound = |s: &SoundAfter| match s {
        SoundAfter::On { output, .. } => t!(lang, WatchSoundOn, output = output),
        SoundAfter::MayBeOnApp => t!(lang, WatchSoundMayBeOnApp),
        // The panel's sentence for a PC without outputs.
        SoundAfter::NoOutput => t!(lang, NothingToPlayOn),
    };
    let common = |title, main, content, buttons, copy_link| WindowText {
        title,
        main,
        content,
        buttons,
        show_details: t!(lang, WatchShowDetails),
        hide_details: t!(lang, WatchHideDetails),
        details,
        copy_link,
        copied: t!(lang, WatchCopied),
        log_folder: t!(lang, WatchLogFolder),
    };
    match window {
        Window::Stopped { sound: s } => common(
            t!(lang, WatchStoppedTitle),
            t!(lang, WatchStopped),
            sound(s),
            vec![(Choice::StartAgain, t!(lang, WatchStartAgain)), (Choice::Close, t!(lang, Close))],
            Some(t!(lang, WatchCopyDetails)),
        ),
        Window::CouldntStart { why, sound: s } => {
            let reason = match why {
                StartFailure::PortInUse { port } => t!(lang, WatchPortInUse, port = *port),
                StartFailure::PortRefused { port } => t!(lang, WatchPortRefused, port = *port),
                StartFailure::Other => t!(lang, WatchReasonInDetails),
            };
            // Where the sound is, only where the watcher had to see to it.
            let content = match s {
                SoundAfter::On { moved: false, .. } | SoundAfter::NoOutput => reason,
                s => format!("{reason} {}", sound(s)),
            };
            common(
                t!(lang, AppName),
                t!(lang, WatchCouldntStart),
                content,
                vec![(Choice::CopyDetails, t!(lang, WatchCopyDetails)), (Choice::Close, t!(lang, Close))],
                None,
            )
        }
    }
}

/// One end the watcher saw, for the details.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SeenEnd {
    /// When, on the PC's clock ("2026-11-28 21:14:07").
    pub time: String,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum What {
    /// The copy wrote what happened.
    Record(EndRecord),
    /// It ended with this exit code, and wrote nothing.
    Exit(Option<u32>),
    /// The watcher couldn't start it again.
    NotStarted(String),
}

impl What {
    pub(crate) fn of(ending: &Ending) -> What {
        match &ending.record {
            Some(r) => What::Record(r.clone()),
            None => What::Exit(ending.exit_code),
        }
    }

    pub(crate) fn text(&self, lang: Lang) -> String {
        match self {
            What::Record(r) => match &r.at {
                Some(place) => t!(lang, WatchDetailsAt, message = &r.message, place = place),
                None => r.message.clone(),
            },
            What::Exit(code) => t!(lang, WatchDetailsExitCode, code = &exit_code_text(*code)),
            What::NotStarted(why) => t!(lang, WatchDetailsNotStarted, why = why),
        }
    }
}

/// An exit code as the details give it: in hex for Windows' own status
/// codes, with the name of the common faults.
pub(crate) fn exit_code_text(code: Option<u32>) -> String {
    let Some(code) = code else { return "unknown".into() };
    let name = match code {
        0xC000_0005 => Some("access violation"),
        0xC000_00FD => Some("stack overflow"),
        0xC000_0409 => Some("the program stopped itself"),
        0xC000_0374 => Some("heap corruption"),
        0xC000_013A => Some("ended by Ctrl+C or Windows"),
        0x4001_0004 => Some("ended by Windows"),
        _ => None,
    };
    match (name, code >= 0x4000_0000) {
        (Some(n), _) => format!("0x{code:08X} ({n})"),
        (None, true) => format!("0x{code:08X}"),
        (None, false) => code.to_string(),
    }
}

/// The details of the ends the watcher saw, oldest first, for the window
/// and for copying: what a maintainer needs to find the code from a report
/// (the version and the commit of the build, each end's message, its place
/// and thread, and the stack as offsets into the program).
pub(crate) fn details(lang: Lang, seen: &[SeenEnd]) -> String {
    details_of_build(lang, seen, crate::build_commit())
}

/// [`details`] of a program built from `commit`.
pub(crate) fn details_of_build(lang: Lang, seen: &[SeenEnd], commit: Option<&str>) -> String {
    let version = crate::display_version();
    let mut lines = vec![match commit {
        // Twelve characters name a commit as well as forty.
        Some(commit) => t!(lang, WatchDetailsBuild, version = version, commit = commit.get(..12).unwrap_or(commit)),
        None => t!(lang, WatchDetailsVersion, version = version),
    }];
    for s in seen {
        lines.push(t!(lang, WatchDetailsEnd, time = &s.time, what = &s.what.text(lang)));
        if let What::Record(EndRecord { stack: Some(stack), .. }) = &s.what {
            lines.push(t!(lang, WatchDetailsStack, offsets = stack));
        }
    }
    lines.join("\n")
}

/// The record the watcher leaves when it gives up: the next start begins
/// on this PC, and its log says why.
pub(crate) fn gave_up_record(lang: Lang, last: &SeenEnd, pid: u32, time: u64) -> EndRecord {
    match &last.what {
        What::Record(r) => EndRecord { pid, time, gave_up: true, ..r.clone() },
        other => EndRecord {
            pid,
            kind: EndKind::Error,
            message: other.text(lang),
            at: None,
            version: crate::display_version().to_string(),
            commit: crate::build_commit().map(str::to_string),
            stack: None,
            time,
            gave_up: true,
        },
    }
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// What the watcher asks of Windows.
pub(crate) trait Host {
    /// Wait until the copy being watched ends.
    fn wait_for_end(&mut self) -> Ending;
    fn pause(&mut self, d: Duration);
    /// Time since the watcher started.
    fn now(&self) -> Duration;
    /// The PC's clock, for the details.
    fn local_time(&self) -> String;
    fn session_ending(&self) -> bool;
    fn another_copy_runs(&self) -> bool;
    /// Start a copy again and watch it from now on; why it couldn't be.
    fn start_again(&mut self) -> Result<(), String>;
    /// Pause what plays into the app's output, give Windows the PC's own
    /// output and the app's output its not-running name.
    fn hand_back(&mut self) -> SoundAfter;
    /// Keep the record of the give-up for the next start.
    fn keep(&mut self, record: &EndRecord);
    /// Show the window until a person closes it; what they chose.
    fn show(&mut self, text: &WindowText) -> Choice;
    /// Start the app as a person does.
    fn start_fresh(&mut self);
    fn log(&mut self, line: &str);
}

/// Watch the app until an announced end, a give-up or a failed start.
pub(crate) fn watch(host: &mut dyn Host, lang: Lang) {
    let mut restarted_at: Option<Duration> = None;
    let mut seen: Vec<SeenEnd> = Vec::new();
    loop {
        let ending = host.wait_for_end();
        let at = host.now();
        let ended = ending.kind();
        if ended == Ended::Announced {
            host.log(&format!("process {} ended as it said it would", ending.pid));
            return;
        }
        let what = What::of(&ending);
        host.log(&format!("process {} ended without saying so: {}", ending.pid, what.text(lang)));
        seen.push(SeenEnd { time: host.local_time(), what });
        host.pause(GRACE);
        let facts = Facts {
            ended,
            session_ending: host.session_ending(),
            another_copy: host.another_copy_runs(),
            since_restart: restarted_at.map(|t| at.saturating_sub(t)),
        };
        match decide(&facts) {
            Step::Leave => {
                let why = if facts.session_ending { "Windows is ending the session" } else { "another copy of the app runs" };
                host.log(&format!("not starting it again: {why}"));
                return;
            }
            Step::StartAgain => match host.start_again() {
                Ok(()) => {
                    restarted_at = Some(host.now());
                    host.log("started the app again");
                }
                Err(why) => {
                    host.log(&format!("couldn't start the app again: {why}"));
                    seen.push(SeenEnd { time: host.local_time(), what: What::NotStarted(why) });
                    give_up(host, lang, &seen, ending.pid);
                    return;
                }
            },
            Step::GiveUp => {
                host.log("it stopped again within a minute of being started again: giving up");
                give_up(host, lang, &seen, ending.pid);
                return;
            }
            Step::CouldntStart(why) => {
                let sound = host.hand_back();
                let text = window_text(lang, &Window::CouldntStart { why, sound }, details(lang, &seen));
                host.show(&text);
                return;
            }
        }
    }
}

fn give_up(host: &mut dyn Host, lang: Lang, seen: &[SeenEnd], pid: u32) {
    let sound = host.hand_back();
    if let Some(last) = seen.last() {
        host.keep(&gave_up_record(lang, last, pid, unix_now()));
    }
    let text = window_text(lang, &Window::Stopped { sound }, details(lang, seen));
    if host.show(&text) == Choice::StartAgain {
        host.log("a person chose to start it again");
        host.start_fresh();
    }
}

#[cfg(test)]
pub(crate) mod tests;
