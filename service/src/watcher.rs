//! The app's watcher: a second process of this program that starts the app
//! again when it ends without having said it would (a crash, an error exit),
//! and that, when it can't keep the app running, gives the sound back as
//! Quit does (Windows gets the PC's own output, the app's output its
//! not-running name, and nothing is paused) and says what happened in a
//! window of its own, drawn by Windows rather than by the app. After a kill
//! (Task Manager's End task, `taskkill /F`) it gives the sound back the same
//! way, and says nothing.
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
//! [`closing_for_update`] when the app closes for an update, until
//! [`withdraw_announced_end`]. A restart from the tray announces Quit and
//! ends with [`RESTART_EXIT_CODE`] after its shutdown; the watcher then
//! opens one fresh copy. Any other end counts as unannounced. What
//! happened (a panic's message and place, a start that failed and why) is
//! written by the ending copy to a small file, [`RECORD_FILE`], for the
//! watcher's window and the next start's log. A copy the watcher started
//! again says when it runs ([`ready`]); one that doesn't within
//! [`READY_WITHIN`] is ended, so that it can't hold Windows on the app's
//! output.
//!
//! The watcher acts [`GRACE`] after an unannounced end: an installer or a
//! task manager that ends the app and its watcher together ends the watcher
//! within that time, so nothing is done. The watcher tells a kill from a
//! crash: a kill leaves no record, and its exit code is not one Windows ends
//! a failing program with ([`failure_status`]).
//!
//! The decisions are the plain functions [`decide`], [`restart_args`] and
//! [`window_text`]; the loop is [`watch`] over the small [`Host`] trait,
//! whose Windows side is in `watcher/win.rs`.

// Only Windows runs the loop; elsewhere the tests do.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::text::{t, Lang};

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{run_watcher, show_couldnt_start, start_watcher};

/// The first argument of the watcher's command line. Installers can look
/// for it to end the watcher before the app.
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

// A restarted copy reports an ownership conflict through its process exit,
// even when the settings folder cannot be written.
pub const INSTANCE_BUSY_EXIT: i32 = 0x5354_5301;
pub const INSTANCE_CLOSING_EXIT: i32 = 0x5354_5302;

/// A copy started again that hasn't said it runs within this time (its
/// engine started) is ended, and the watcher gives up: until then Windows
/// stays on the app's output.
pub const READY_WITHIN: Duration = Duration::from_secs(20);

/// The watcher also gives up after this many ends it wasn't told of within
/// [`ENDS_WITHIN`], however long each copy ran.
pub const ENDS_TO_GIVE_UP: usize = 3;
pub const ENDS_WITHIN: Duration = Duration::from_secs(600);

/// The details list at most this many ends, the latest.
pub const ENDS_IN_DETAILS: usize = 6;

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

/// Exit status for a clean, announced Quit followed by a requested restart.
/// The watcher waits for process exit, so the singleton and audio port are free.
pub const RESTART_EXIT_CODE: i32 = 75;

const ORDINARY: u8 = 0;
const REQUESTED: u8 = 1;
const SESSION_OR_UPDATE: u8 = 2;
static RESTART: AtomicU8 = AtomicU8::new(ORDINARY);

/// The tray can offer a restart when the process that will do it is alive.
pub fn can_restart() -> bool {
    #[cfg(windows)]
    { win::watcher_alive() && RESTART.load(Ordering::Acquire) == ORDINARY }
    #[cfg(not(windows))]
    { false }
}

/// Request a fresh launch after the tray's ordinary Quit path finishes.
pub fn request_restart() -> bool {
    can_restart() && RESTART.compare_exchange(ORDINARY, REQUESTED, Ordering::AcqRel, Ordering::Acquire).is_ok()
}

/// Read only after an orderly shutdown has finished.
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::Acquire) == REQUESTED
}

/// What this copy has told its watcher about its end.
pub(crate) struct EndNotice {
    /// An end is announced (and not withdrawn).
    announced: AtomicBool,
    /// An error ended this run: an announcement after it (the quit that
    /// follows an error) must not hide the error from the watcher.
    failed: AtomicBool,
}

impl EndNotice {
    pub(crate) const fn new() -> Self {
        EndNotice { announced: AtomicBool::new(false), failed: AtomicBool::new(false) }
    }

    /// Whether the announcement stands now (never after an error).
    pub(crate) fn announce(&self) -> bool {
        if self.failed.load(Ordering::Acquire) {
            return false;
        }
        self.announced.store(true, Ordering::Release);
        true
    }

    /// Whether an announcement stood and is taken back now.
    pub(crate) fn withdraw(&self) -> bool {
        self.announced.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    pub(crate) fn announced(&self) -> bool {
        self.announced.load(Ordering::Acquire)
    }
}

static NOTICE: EndNotice = EndNotice::new();

#[cfg(test)]
pub(crate) fn end_is_announced() -> bool {
    NOTICE.announced()
}

/// The end that comes next is the update's: Setup is about to close the app.
/// The watcher then doesn't start the old program again while Setup replaces
/// it (Setup ends both processes by name, in either order), and a crash of this copy from now on gives the sound
/// back itself. If the update doesn't happen after all (the approval
/// declined, Setup cancelled or failed), call [`withdraw_announced_end`]:
/// until then nothing starts the app again after a crash.
pub fn closing_for_update() {
    announce(Announced::Update);
}

/// Tell this copy's watcher, if it has one, that the end that follows is
/// announced, so that it doesn't start the app again. From then on a crash
/// of this copy hands the sound back itself. Returns at once.
pub fn announce(how: Announced) {
    if matches!(how, Announced::SessionEnd | Announced::Update) {
        RESTART.store(SESSION_OR_UPDATE, Ordering::Release);
    }
    if !NOTICE.announce() {
        return;
    }
    log::info!("watcher: this end is announced ({how:?})");
    #[cfg(windows)]
    win::announce();
    #[cfg(not(windows))]
    let _ = how;
}

/// The end announced earlier isn't coming after all (an update whose
/// installer was cancelled, or ended while the app still runs): from now
/// on the watcher starts the app again after an end it isn't told of, as
/// before the announcement.
pub fn withdraw_announced_end() {
    // The watcher's event first: until both are back, a crash is both
    // handed back by this copy and followed by a start, never neither.
    #[cfg(windows)]
    win::withdraw();
    if NOTICE.withdraw() {
        log::info!("watcher: the announced end is withdrawn");
    }
    // The tray may offer a restart again.
    let _ = RESTART.compare_exchange(SESSION_OR_UPDATE, ORDINARY, Ordering::AcqRel, Ordering::Acquire);
}

/// This copy runs: its engine has started. A copy the watcher started again
/// that doesn't say so within [`READY_WITHIN`] is ended and given up on.
pub fn ready() {
    #[cfg(windows)]
    win::ready();
}

/// A copy the watcher started again: from now on its ends are told to that
/// watcher (`--restarted <event> <watcher> <ready>`, the handles it
/// inherited).
pub fn adopt(event: usize, watcher: usize, ready: usize) {
    #[cfg(windows)]
    win::adopt(event, watcher, ready);
    #[cfg(not(windows))]
    let _ = (event, watcher, ready);
}

/// After an unannounced end, the watcher decides what happens to Windows'
/// output and says what happened: it keeps Windows on the app's output for
/// the copy it starts again, or gives it the PC's own output. Only while it
/// runs and no end is announced (after an announced end the watcher leaves,
/// so a crash then must hand the sound back itself); otherwise this copy
/// hands the sound back and says what happened itself.
pub fn watcher_takes_over() -> bool {
    #[cfg(windows)]
    let alive = win::watcher_alive();
    #[cfg(not(windows))]
    let alive = false;
    takes_over(alive, NOTICE.announced())
}

pub(crate) fn takes_over(watcher_alive: bool, announced: bool) -> bool {
    watcher_alive && !announced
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
    NOTICE.fail();
    write_record(EndRecord::now(EndKind::CouldntStart(why), error, None));
}

/// The app stops because of an error it can't go on after (its windows
/// ended with one): the quit that follows is not announced.
pub fn record_error(error: &str) {
    NOTICE.fail();
    write_record(EndRecord::now(EndKind::Error, error, None));
}

/// What went wrong when the app couldn't start, in the person's terms.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartFailure {
    /// The network port the app has to serve its sound on (the one `--port`
    /// asks for) is another program's, or one Windows keeps: `said` is what
    /// the stream server says about it, which the window says.
    Port { port: u16, said: String },
    /// A copy started again didn't say it runs within [`READY_WITHIN`].
    NotReady,
    /// This PC's graphics can't draw the app's windows
    /// ([`crate::shell::GraphicsCantDraw`]).
    Graphics,
    /// Anything else: the details say what.
    Other,
}

/// `run`'s error, as the window says it: a port the stream server can't
/// have is its typed error ([`crate::http_server::PortUnavailable`]) in the
/// error's chain, said in the stream server's own sentence; graphics that
/// can't draw the windows are [`crate::shell::GraphicsCantDraw`] in it;
/// anything else is [`StartFailure::Other`], whose window points to the
/// details.
pub fn start_failure(e: &anyhow::Error) -> StartFailure {
    if e.chain().any(|cause| cause.is::<crate::shell::GraphicsCantDraw>()) {
        return StartFailure::Graphics;
    }
    e.chain()
        .find_map(|cause| cause.downcast_ref::<crate::http_server::PortUnavailable>())
        .map_or(StartFailure::Other, |p| StartFailure::Port { port: p.port, said: p.sentence().to_string() })
}

// ---------------------------------------------------------------------------
// The record of an unannounced end
// ---------------------------------------------------------------------------

/// How a copy ended without announcing it, as it wrote it itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    // A give-up that no start has acted on wins over everything: a start
    // after it that ended early, and was started again, still begins on
    // this PC.
    if record.is_some_and(|r| r.gave_up) {
        Previous::GaveUp
    } else if restarted {
        Previous::Restarted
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
            skip = 3;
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
    /// The watcher ended it: a copy started again that didn't say it runs
    /// within [`READY_WITHIN`].
    pub not_ready: bool,
    /// Its exit code, where Windows gave it.
    pub exit_code: Option<u32>,
    /// What it wrote about its end, if it did.
    pub record: Option<EndRecord>,
}

/// What became of a copy started again that didn't say it runs within
/// [`READY_WITHIN`], once Windows was asked to end it. Only a process whose
/// exit is confirmed has ended: asking Windows to end it isn't its end.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unready {
    /// Its process has ended: the end can be recorded, as the watcher's
    /// doing.
    Ended,
    /// Windows took the request and the process hasn't ended yet: nothing
    /// is recorded until it has. The end that comes is the watcher's doing.
    ToldToEnd,
    /// Windows refused to end it and it runs on: it is watched like any
    /// copy that runs, and its end, when it comes, is its own.
    Runs,
}

#[cfg(any(windows, test))]
impl Unready {
    /// `asked`: Windows took the request to end it. `exited`: its process
    /// has ended, as its handle says.
    pub(crate) fn of(asked: bool, exited: bool) -> Self {
        match (exited, asked) {
            (true, _) => Unready::Ended,
            (false, true) => Unready::ToldToEnd,
            (false, false) => Unready::Runs,
        }
    }

    /// Whether its end can be recorded now.
    pub(crate) fn ended(self) -> bool {
        self == Unready::Ended
    }

    /// Whether its end, now or when it comes, is the watcher's doing (an
    /// [`Ending`] that is `not_ready`).
    pub(crate) fn by_the_watcher(self) -> bool {
        self != Unready::Runs
    }
}

/// What kind of end it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Announced,
    /// It couldn't start, for this reason.
    CouldntStart(StartFailure),
    /// Ended on purpose by a person or another program (Task Manager's End
    /// task, `taskkill /F`, Stop-Process): it wrote nothing, and its exit
    /// code isn't a status Windows ends a failing program with.
    Killed,
    /// A panic, an error it couldn't go on after, or a fault Windows ended
    /// it for.
    Stopped,
}

impl Ending {
    pub(crate) fn kind(&self) -> Ended {
        if self.announced {
            return Ended::Announced;
        }
        if self.not_ready {
            return Ended::CouldntStart(StartFailure::NotReady);
        }
        match self.record.as_ref().map(|r| &r.kind) {
            Some(EndKind::CouldntStart(why)) => Ended::CouldntStart(why.clone()),
            Some(EndKind::Panic | EndKind::Error) => Ended::Stopped,
            None if self.exit_code.is_some_and(failure_status) => Ended::Stopped,
            None => Ended::Killed,
        }
    }
}

/// An exit code Windows gives a program it ended for a fault: an error
/// status of Windows' own (its top three bits 110: severity "error", not a
/// customer code), such as an access violation (0xC0000005), a stack
/// overflow (0xC00000FD), or the fail-fast with which a Rust program aborts
/// after a panic (0xC0000409). Not Ctrl+C or a closing console
/// (0xC000013A), and not what a kill leaves: 1 (Task Manager, `taskkill
/// /F`), 0xFFFFFFFF (Stop-Process), or any other the killer chose.
pub(crate) fn failure_status(code: u32) -> bool {
    code & 0xE000_0000 == 0xC000_0000 && code != 0xC000_013A
}

/// What the watcher knows once [`GRACE`] has passed after an end.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// How many ends the watcher wasn't told of within [`ENDS_WITHIN`],
    /// this one included.
    pub recent_ends: usize,
}

/// What the watcher does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing: the end was announced, the session is ending, or another
    /// copy runs.
    Leave,
    StartAgain,
    /// A kill: give the sound back as Quit does (the next start begins on
    /// this PC), say nothing, and stop.
    HandBack,
    /// Give the sound back as Quit does, keep that the next start begins on
    /// this PC, show `Say`, and stop.
    GiveUp(Say),
    /// The copy a person started couldn't start: say why, and stop.
    CouldntStart(StartFailure),
}

/// The window of a give-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Say {
    Stopped,
    CouldntStart(StartFailure),
}

pub(crate) fn decide(f: &Facts) -> Step {
    if f.ended == Ended::Announced || f.session_ending || f.another_copy {
        return Step::Leave;
    }
    match (f.ended.clone(), f.since_restart) {
        (Ended::Killed, _) => Step::HandBack,
        // A copy started again that never said it runs.
        (Ended::CouldntStart(StartFailure::NotReady), _) => Step::GiveUp(Say::CouldntStart(StartFailure::NotReady)),
        // A copy started again on graphics that can't draw its windows:
        // the window says that, where "stopped" would offer to start again.
        (Ended::CouldntStart(StartFailure::Graphics), Some(_)) => Step::GiveUp(Say::CouldntStart(StartFailure::Graphics)),
        // A copy started again that couldn't start, or stopped again soon.
        (Ended::CouldntStart(_), Some(_)) => Step::GiveUp(Say::Stopped),
        (Ended::Stopped, Some(ran)) if ran < STOPS_AGAIN_WITHIN => Step::GiveUp(Say::Stopped),
        (Ended::CouldntStart(why), None) => Step::CouldntStart(why),
        // Stops that come back now and then: not for ever.
        (Ended::Stopped, _) if f.recent_ends >= ENDS_TO_GIVE_UP => Step::GiveUp(Say::Stopped),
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
    InstanceBusy { closing: bool },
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

/// Every word of a window, and its buttons in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowText {
    pub title: String,
    pub main: String,
    pub content: String,
    pub buttons: Vec<(Choice, String)>,
    /// The button Enter presses.
    pub default: Choice,
    /// Where the window can't offer its buttons (a plain message box): the
    /// question whose Yes starts the app again, if the window offers that.
    pub start_again_question: Option<String>,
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
    let common = |title, main, content, buttons: Vec<(Choice, String)>, copy_link: Option<String>| WindowText {
        title,
        main,
        content,
        default: if buttons.iter().any(|(c, _)| *c == Choice::StartAgain) { Choice::StartAgain } else { Choice::Close },
        start_again_question: buttons.iter().any(|(c, _)| *c == Choice::StartAgain).then(|| t!(lang, WatchStartAgainQuestion)),
        buttons,
        show_details: t!(lang, WatchShowDetails),
        hide_details: t!(lang, WatchHideDetails),
        details,
        copy_link,
        copied: t!(lang, WatchCopied),
        log_folder: t!(lang, WatchLogFolder),
    };
    match window {
        Window::InstanceBusy { closing } => common(
            t!(lang, AppName),
            t!(lang, WatchCouldntStart),
            if *closing { crate::single_instance::STILL_CLOSING.to_string() } else { t!(lang, WatchInstanceBusy) },
            vec![(Choice::Close, t!(lang, Close))],
            None,
        ),
        Window::Stopped { sound: s } => common(
            t!(lang, WatchStoppedTitle),
            t!(lang, WatchStopped),
            sound(s),
            vec![(Choice::StartAgain, t!(lang, WatchStartAgain)), (Choice::Close, t!(lang, Close))],
            Some(t!(lang, WatchCopyDetails)),
        ),
        Window::CouldntStart { why, sound: s } => {
            let reason = match why {
                StartFailure::Port { said, .. } => said.clone(),
                StartFailure::NotReady => t!(lang, WatchNotReady, seconds = READY_WITHIN.as_secs()),
                StartFailure::Graphics => t!(lang, WatchGraphics),
                StartFailure::Other => t!(lang, WatchReasonInDetails),
            };
            // Where the sound is, only where the watcher had to see to it.
            // This window has no Start it again: its own sentence for
            // Windows still on the app's output.
            let content = match s {
                SoundAfter::On { moved: false, .. } | SoundAfter::NoOutput => reason,
                SoundAfter::MayBeOnApp => format!("{reason} {}", t!(lang, WatchSoundMayBeOnAppChoose)),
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
    /// Started again, it didn't say it runs in time, and the watcher ended
    /// it.
    NotReady,
}

impl What {
    pub(crate) fn of(ending: &Ending) -> What {
        match &ending.record {
            Some(r) => What::Record(r.clone()),
            None if ending.not_ready => What::NotReady,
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
            What::NotReady => t!(lang, WatchNotReady, seconds = READY_WITHIN.as_secs()),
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

/// Playback history and the output that held calls before the app took them.
fn saved_outputs(json: &serde_json::Value) -> (Vec<crate::model::PcOutputId>, crate::platform::PlaybackBack, Option<crate::model::PcOutputId>) {
    use crate::model::PcOutputId;
    let playback = json.pointer("/sound_place/last_outputs").and_then(|v| v.as_array())
        .into_iter().flatten().filter_map(|v| v.as_str()).map(PcOutputId::new).collect();
    let calls = json.get("calls_back").and_then(|v| v.as_str()).map(PcOutputId::new);
    let original = json.get("playback_back").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
    (playback, original, calls)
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
    /// Wait until the copy being watched ends; a copy started again that
    /// doesn't say it runs within [`READY_WITHIN`] is ended (`not_ready`).
    fn wait_for_end(&mut self) -> Ending;
    fn pause(&mut self, d: Duration);
    /// Time since the watcher started.
    fn now(&self) -> Duration;
    /// The PC's clock, for the details.
    fn local_time(&self) -> String;
    fn session_ending(&self) -> bool;
    fn another_copy_runs(&self) -> bool;
    /// A tray copy in the session can take over recovery with its own watcher.
    fn another_window_runs(&self) -> bool { self.another_copy_runs() }
    /// Start a copy again and watch it from now on; why it couldn't be.
    fn start_again(&mut self) -> Result<(), String>;
    /// Give the sound back as Quit does: Windows gets the PC's own output
    /// and the app's output its not-running name; nothing is paused.
    /// `None`, having changed nothing more, once a copy of the app runs
    /// again (a person started one meanwhile).
    fn hand_back(&mut self) -> Option<SoundAfter>;
    /// Keep the record of the give-up for the next start.
    fn keep(&mut self, record: &EndRecord);
    /// Show the window until a person closes it; what they chose.
    fn show(&mut self, text: &WindowText) -> Choice;
    /// Start the app as a person does.
    fn start_fresh(&mut self);
    fn log(&mut self, line: &str);
}

/// Watch the app until an announced end, a kill, a give-up or a failed
/// start.
pub(crate) fn watch(host: &mut dyn Host, lang: Lang) {
    let mut restarted_at: Option<Duration> = None;
    let mut seen: Vec<SeenEnd> = Vec::new();
    let mut ends: Vec<Duration> = Vec::new();
    loop {
        let ending = host.wait_for_end();
        let at = host.now();
        let ended = ending.kind();
        if ended == Ended::Announced {
            host.log(&format!("process {} ended as it said it would", ending.pid));
            if ending.exit_code == Some(RESTART_EXIT_CODE as u32) && !host.session_ending() && !host.another_copy_runs() {
                host.log("starting a fresh copy at the person's request");
                host.start_fresh();
            }
            return;
        }
        let what = What::of(&ending);
        host.log(&format!(
            "process {} ended without saying so, exit code {}: {} ({:?})",
            ending.pid,
            exit_code_text(ending.exit_code),
            what.text(lang),
            ended
        ));
        seen.push(SeenEnd { time: host.local_time(), what });
        if seen.len() > ENDS_IN_DETAILS {
            seen.remove(0);
        }
        ends.retain(|t| at.saturating_sub(*t) < ENDS_WITHIN);
        ends.push(at);
        host.pause(GRACE);
        let facts = Facts {
            ended,
            session_ending: host.session_ending(),
            another_copy: host.another_window_runs(),
            since_restart: restarted_at.map(|t| at.saturating_sub(t)),
            recent_ends: ends.len(),
        };
        if restarted_at.is_some() && matches!(ending.exit_code, Some(code) if code == INSTANCE_BUSY_EXIT as u32 || code == INSTANCE_CLOSING_EXIT as u32) {
            if !facts.session_ending {
                let closing = ending.exit_code == Some(INSTANCE_CLOSING_EXIT as u32);
                host.show(&window_text(lang, &Window::InstanceBusy { closing }, details(lang, &seen)));
            }
            return;
        }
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
                    give_up(host, lang, &seen, ending.pid, Say::Stopped);
                    return;
                }
            },
            Step::HandBack => {
                host.log("ended by a person or another program: not starting it again, giving the sound back as Quit does");
                if hand_back_and_keep(host, lang, &seen, ending.pid).is_none() {
                    host.log("another copy of the app runs now: leaving the sound to it");
                }
                return;
            }
            Step::GiveUp(say) => {
                host.log("giving up: it couldn't be kept running");
                give_up(host, lang, &seen, ending.pid, say);
                return;
            }
            Step::CouldntStart(why) => {
                let Some(sound) = host.hand_back() else {
                    host.log("another copy of the app runs now: leaving the sound to it");
                    return;
                };
                let text = window_text(lang, &Window::CouldntStart { why, sound }, details(lang, &seen));
                host.show(&text);
                return;
            }
        }
    }
}

/// Give the sound back and keep that the next start begins on this PC;
/// `None`, having kept nothing, once a copy of the app runs again.
fn hand_back_and_keep(host: &mut dyn Host, lang: Lang, seen: &[SeenEnd], pid: u32) -> Option<SoundAfter> {
    let sound = host.hand_back()?;
    if host.another_copy_runs() {
        return None;
    }
    if let Some(last) = seen.last() {
        host.keep(&gave_up_record(lang, last, pid, unix_now()));
    }
    Some(sound)
}

fn give_up(host: &mut dyn Host, lang: Lang, seen: &[SeenEnd], pid: u32, say: Say) {
    let Some(sound) = hand_back_and_keep(host, lang, seen, pid) else {
        host.log("another copy of the app runs now: leaving the sound to it, and saying nothing");
        return;
    };
    let window = match say {
        Say::Stopped => Window::Stopped { sound },
        Say::CouldntStart(why) => Window::CouldntStart { why, sound },
    };
    let text = window_text(lang, &window, details(lang, seen));
    if host.show(&text) == Choice::StartAgain {
        host.log("a person chose to start it again");
        host.start_fresh();
    }
}

#[cfg(test)]
pub(crate) mod tests;
