//! Windows' side of the watcher: the link between a copy of the app and its
//! watcher (an event the copy sets when it announces an end, and the
//! watcher's process, which the copy's crash hook asks about), starting
//! copies with exactly those handles to inherit, and the watcher's window,
//! a task dialog drawn by Windows' common controls.
//!
//! The program has no manifest that asks for version 6 of the common
//! controls, which alone has task dialogs, so the window activates the
//! manifest Windows' own shell32.dll carries for them and finds
//! `TaskDialogIndirect` at run time; a static import would stop the program
//! from starting on the common controls it gets by default. Where that
//! fails, a message box says the same.

use std::ffi::{c_void, OsString};
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::core::{HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, SetHandleInformation, BOOL, FILETIME, HANDLE, HANDLE_FLAG_INHERIT, HWND,
    INVALID_HANDLE_VALUE, LPARAM, SYSTEMTIME, S_FALSE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM, DUPLICATE_SAME_ACCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetCurrentProcessId,
    GetExitCodeProcess, GetProcessId, GetProcessTimes, InitializeProcThreadAttributeList, OpenProcess, ResetEvent, SetEvent,
    TerminateProcess, UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT,
    INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTUPINFOEXW,
};
use windows_sys::Win32::UI::Controls::{
    TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TDE_CONTENT,
    TDE_EXPANDED_INFORMATION, TDF_ALLOW_DIALOG_CANCELLATION, TDF_ENABLE_HYPERLINKS, TDM_ENABLE_BUTTON,
    TDM_SET_ELEMENT_TEXT, TDN_BUTTON_CLICKED, TDN_CREATED, TDN_HYPERLINK_CLICKED, TD_ERROR_ICON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, SendMessageW, IDYES, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_YESNO,
};

use super::{Choice, EndRecord, Ending, Host, SoundAfter, StartFailure, WindowText};
use crate::model::text::Lang;

/// A handle kept as a number, so that it can sit in a static.
#[derive(Clone, Copy)]
struct Kept(usize);

impl Kept {
    fn handle(self) -> HANDLE {
        self.0 as HANDLE
    }
}

/// This copy's link to its watcher.
struct Link {
    /// Set when this copy announces its end.
    event: Kept,
    /// The watcher's process.
    watcher: Kept,
    /// Set once this copy runs (a copy the watcher started again only).
    ready: Option<Kept>,
}

static LINK: OnceLock<Link> = OnceLock::new();

pub(super) fn announce() {
    if let Some(link) = LINK.get() {
        // SAFETY: the event handle stays open for the life of this process.
        unsafe { SetEvent(link.event.handle()) };
    }
}

pub(super) fn withdraw() {
    if let Some(link) = LINK.get() {
        // SAFETY: the event handle stays open for the life of this process.
        unsafe { ResetEvent(link.event.handle()) };
    }
}

pub(super) fn ready() {
    if let Some(ready) = LINK.get().and_then(|l| l.ready) {
        // SAFETY: the event handle stays open for the life of this process.
        unsafe { SetEvent(ready.handle()) };
    }
}

pub(super) fn watcher_alive() -> bool {
    // SAFETY: the watcher's process handle stays open for the life of this
    // process; a zero wait only reads its state.
    LINK.get().is_some_and(|l| unsafe { WaitForSingleObject(l.watcher.handle(), 0) } == WAIT_TIMEOUT)
}

/// A copy the watcher started: the handles it inherited (`--restarted`).
/// Handles that aren't what they should be (an event that can be waited on,
/// a process) are not taken: the copy then runs as one without a watcher.
pub(super) fn adopt(event: usize, watcher: usize, ready: usize) {
    // SAFETY: zero waits and a process query only read the handles' state;
    // a handle that isn't valid fails them.
    let fine = unsafe {
        let waitable = |h: usize| matches!(WaitForSingleObject(h as HANDLE, 0), WAIT_OBJECT_0 | WAIT_TIMEOUT);
        waitable(event) && waitable(ready) && waitable(watcher) && GetProcessId(watcher as HANDLE) != 0
    };
    if !fine {
        log::warn!("watcher: the handles this copy was given aren't usable; it runs without its watcher");
        return;
    }
    for h in [event, watcher, ready] {
        // Not handed on to the processes this copy starts.
        // SAFETY: a failure only leaves the flag as it was.
        unsafe { SetHandleInformation(h as HANDLE, HANDLE_FLAG_INHERIT, 0) };
    }
    if LINK.set(Link { event: Kept(event), watcher: Kept(watcher), ready: Some(Kept(ready)) }).is_ok() {
        log::info!("watcher: this copy was started again by its watcher");
    }
}

/// The copy a person started, once it is sure to run (it is the session's
/// instance): start its watcher with `args`, this copy's own arguments.
pub fn start_watcher(args: &[OsString]) {
    if LINK.get().is_some() {
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            log::warn!("watcher: not started, the program's path is unknown: {e}");
            return;
        }
    };
    // SAFETY: every handle made here is either kept for the life of this
    // process or closed before returning.
    unsafe {
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            log::warn!("watcher: not started (no event: {})", GetLastError());
            return;
        }
        let Some(event_copy) = inheritable_copy(event) else {
            CloseHandle(event);
            log::warn!("watcher: not started (the event can't be passed on)");
            return;
        };
        let me = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 1, GetCurrentProcessId());
        if me.is_null() {
            CloseHandle(event_copy);
            CloseHandle(event);
            log::warn!("watcher: not started (this process can't be passed on)");
            return;
        }
        let mut line: Vec<OsString> =
            vec![super::WATCH_FLAG.into(), GetCurrentProcessId().to_string().into(), (me as usize).to_string().into(), (event_copy as usize).to_string().into()];
        line.extend(args.iter().cloned());
        let spawned = spawn(&exe, &line, &[me, event_copy]);
        CloseHandle(me);
        CloseHandle(event_copy);
        match spawned {
            Ok(child) => {
                let _ = LINK.set(Link { event: Kept(event as usize), watcher: Kept(child.process as usize), ready: None });
                log::info!("watcher: started (process {})", child.pid);
            }
            Err(e) => {
                CloseHandle(event);
                log::warn!("watcher: couldn't start one: {e}; a crash of this copy is not followed by a restart");
            }
        }
    }
}

/// An inheritable copy of `h`, for one start.
unsafe fn inheritable_copy(h: HANDLE) -> Option<HANDLE> {
    let mut copy: HANDLE = std::ptr::null_mut();
    let me = GetCurrentProcess();
    (DuplicateHandle(me, h, me, &mut copy, 0, 1, DUPLICATE_SAME_ACCESS) != 0).then_some(copy)
}

/// A started process: its handle (kept by the caller) and id.
struct Child {
    process: HANDLE,
    pid: u32,
}

/// Start `exe` with `args`, letting it inherit exactly `inherit` (each
/// made inheritable by the caller), and nothing else.
fn spawn(exe: &Path, args: &[OsString], inherit: &[HANDLE]) -> std::io::Result<Child> {
    let wide = |s: &std::ffi::OsStr| s.encode_wide().collect::<Vec<u16>>();
    let mut line = Vec::new();
    super::append_arg(&mut line, &wide(exe.as_os_str()));
    for a in args {
        super::append_arg(&mut line, &wide(a));
    }
    line.push(0);
    let program: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: the attribute list lives in `list` (pointer-aligned) until it
    // is deleted after CreateProcessW; `inherit` outlives the call; the
    // strings are NUL-terminated and outlive it.
    unsafe {
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        let mut list: Vec<usize> = Vec::new();
        let mut flags = 0;
        if !inherit.is_empty() {
            let mut size = 0usize;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
            list = vec![0usize; size / std::mem::size_of::<usize>() + 1];
            let attributes = list.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            if InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let set = UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit.as_ptr() as *const c_void,
                std::mem::size_of_val(inherit),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if set == 0 {
                let e = std::io::Error::last_os_error();
                DeleteProcThreadAttributeList(attributes);
                return Err(e);
            }
            si.lpAttributeList = attributes;
            flags = EXTENDED_STARTUPINFO_PRESENT;
        }
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let created = CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            (!inherit.is_empty()) as BOOL,
            flags,
            std::ptr::null(),
            std::ptr::null(),
            &si.StartupInfo,
            &mut pi,
        );
        let error = std::io::Error::last_os_error();
        if !inherit.is_empty() {
            DeleteProcThreadAttributeList(si.lpAttributeList);
        }
        drop(list);
        if created == 0 {
            return Err(error);
        }
        CloseHandle(pi.hThread);
        Ok(Child { process: pi.hProcess, pid: pi.dwProcessId })
    }
}

/// The calling thread's return addresses that lie in this program, as
/// offsets from its start.
pub(super) fn stack_offsets() -> Option<String> {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    let mut frames = [std::ptr::null_mut::<c_void>(); 48];
    // SAFETY: the call writes at most `frames.len()` entries. The program's
    // own image is mapped for as long as it runs, so its headers can be
    // read at the offsets the PE format gives them.
    unsafe {
        let n = RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) as usize;
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        if n == 0 || base == 0 {
            return None;
        }
        let headers = base + *((base + 0x3c) as *const u32) as usize;
        // PE32+: the signature (4 bytes), the file header (20), then the
        // optional header, whose SizeOfImage is at 56.
        let size = *((headers + 24 + 56) as *const u32) as usize;
        let offsets: Vec<String> = frames[..n]
            .iter()
            .map(|&f| f as usize)
            .filter(|&a| a >= base && a - base < size)
            .map(|a| format!("0x{:x}", a - base))
            .collect();
        (!offsets.is_empty()).then(|| offsets.join(" "))
    }
}

// ---------------------------------------------------------------------------
// The watcher's process
// ---------------------------------------------------------------------------

/// The copy being watched.
struct Watched {
    process: HANDLE,
    pid: u32,
    /// Set by the copy when it announces its end.
    event: HANDLE,
    /// For a copy the watcher started again: set by the copy once it runs,
    /// and when it was started.
    ready: Option<(HANDLE, Instant)>,
    /// When it was started, in seconds since 1970.
    started: u64,
}

struct WindowsHost {
    exe: PathBuf,
    /// The first copy's arguments.
    first: Vec<OsString>,
    current: Watched,
    began: Instant,
}

/// `--watch <pid> <process> <event> <the app's arguments…>`: watch the
/// copy that started this process, with the handles it passed on, until an
/// announced end, a give-up or a failed start. Never returns.
pub fn run_watcher(args: Vec<OsString>) -> ! {
    let number = |i: usize| args.get(i).and_then(|a| a.to_str()).and_then(|s| s.parse::<usize>().ok());
    let (Some(pid), Some(process), Some(event)) = (number(0), number(1), number(2)) else {
        std::process::exit(2);
    };
    // SAFETY: the handles were inherited from the copy that started this
    // process; a process handle that isn't that copy's is refused.
    unsafe {
        if GetProcessId(process as HANDLE) as usize != pid {
            std::process::exit(2);
        }
        for h in [process, event] {
            SetHandleInformation(h as HANDLE, HANDLE_FLAG_INHERIT, 0);
        }
    }
    let Ok(exe) = std::env::current_exe() else { std::process::exit(2) };
    let current = Watched {
        process: process as HANDLE,
        pid: pid as u32,
        event: event as HANDLE,
        ready: None,
        started: started_unix(process as HANDLE),
    };
    // What the watcher's own steps log (the hand-back) goes to the app's
    // log too.
    static NOTE_LOG: NoteLog = NoteLog;
    if log::set_logger(&NOTE_LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let mut host = WindowsHost { exe, first: args[3..].to_vec(), current, began: Instant::now() };
    host.log(&format!("watching process {pid}"));
    super::watch(&mut host, Lang::English);
    std::process::exit(0)
}

/// The PC's clock, as the details give it ("2026-11-28 21:14:07").
fn local_now() -> String {
    // SAFETY: GetLocalTime only writes the SYSTEMTIME it is given.
    let t: SYSTEMTIME = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// When a process was started, in seconds since 1970.
fn started_unix(process: HANDLE) -> u64 {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: four FILETIMEs owned here; the handle is a live process handle.
    if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return 0;
    }
    let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
    (ticks / 10_000_000).saturating_sub(11_644_473_600)
}

/// The app's log, for what the watcher's own steps log.
struct NoteLog;

impl log::Log for NoteLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            note(&format!("{}", record.args()));
        }
    }
    fn flush(&self) {}
}

impl WindowsHost {
    /// Wait for the copy to end; a copy started again that doesn't say it
    /// runs within the time is ended here. Whether it was. It has ended
    /// only once its process handle says so: until then it is waited for.
    fn wait(&self) -> Result<bool, String> {
        let w = &self.current;
        const WAIT_FAILED: u32 = 0xFFFF_FFFF;
        // The end that is waited for below is the watcher's doing.
        let mut ended_here = false;
        // SAFETY: the handles are live for as long as `current` holds them.
        unsafe {
            if let Some((ready, started)) = w.ready {
                let left = super::READY_WITHIN.saturating_sub(started.elapsed());
                let handles = [w.process, ready];
                let woke = WaitForMultipleObjects(2, handles.as_ptr(), 0, left.as_millis() as u32);
                match woke {
                    // It ended.
                    WAIT_OBJECT_0 => return Ok(false),
                    // It runs: wait for its end as for any.
                    r if r == WAIT_OBJECT_0 + 1 => note(&format!("process {} runs", w.pid)),
                    // It announced its end meanwhile (a person quit): wait
                    // for that end.
                    WAIT_TIMEOUT if WaitForSingleObject(w.event, 0) == WAIT_OBJECT_0 => {}
                    WAIT_TIMEOUT => {
                        // Ended here: it can't take the sound back later.
                        let refused = (TerminateProcess(w.process, 1) == 0).then(|| GetLastError());
                        let exited = WaitForSingleObject(w.process, 10_000) == WAIT_OBJECT_0;
                        let unready = super::Unready::of(refused.is_none(), exited);
                        if unready.ended() {
                            return Ok(true);
                        }
                        note(&match refused {
                            Some(error) => format!(
                                "process {} didn't say it runs in time and Windows wouldn't end it (error {error}): still watching it",
                                w.pid
                            ),
                            None => format!(
                                "process {} didn't say it runs in time and was told to end, but hasn't ended yet: waiting for its end",
                                w.pid
                            ),
                        });
                        ended_here = unready.by_the_watcher();
                    }
                    r if r == WAIT_FAILED => return Err(format!("waiting failed ({})", GetLastError())),
                    r => return Err(format!("waiting ended unexpectedly ({r})")),
                }
            }
            match WaitForSingleObject(w.process, INFINITE) {
                WAIT_OBJECT_0 => Ok(ended_here),
                r => Err(format!("waiting failed ({r}, {})", GetLastError())),
            }
        }
    }
}

impl Host for WindowsHost {
    fn wait_for_end(&mut self) -> Ending {
        let not_ready = match self.wait() {
            Ok(not_ready) => not_ready,
            Err(why) => {
                // Nothing can be known of this copy's end: leave it.
                note(&format!("can't watch process {} any more: {why}", self.current.pid));
                std::process::exit(0);
            }
        };
        let w = &self.current;
        let mut code = 0u32;
        // SAFETY: both handles are live for as long as `current` holds them.
        let (exit_code, announced) = unsafe {
            let exit_code = (GetExitCodeProcess(w.process, &mut code) != 0).then_some(code);
            (exit_code, WaitForSingleObject(w.event, 0) == WAIT_OBJECT_0)
        };
        // Only what this copy wrote, after it started.
        let record = super::record_path()
            .and_then(|p| super::read_record_at(&p))
            .filter(|r| r.pid == w.pid && r.time + 1 >= w.started);
        Ending { pid: w.pid, announced, not_ready, exit_code, record }
    }

    fn pause(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn now(&self) -> Duration {
        self.began.elapsed()
    }

    fn local_time(&self) -> String {
        local_now()
    }

    fn session_ending(&self) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
        // SAFETY: a plain query.
        unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
    }

    fn another_copy_runs(&self) -> bool {
        crate::single_instance::session_copy_runs()
    }

    fn another_window_runs(&self) -> bool {
        crate::single_instance::session_has_window()
    }

    fn start_again(&mut self) -> Result<(), String> {
        // SAFETY: every handle made here is kept in `current` or closed.
        unsafe {
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            let ready = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if event.is_null() || ready.is_null() {
                let e = GetLastError();
                for h in [event, ready] {
                    if !h.is_null() {
                        CloseHandle(h);
                    }
                }
                return Err(format!("no event ({e})"));
            }
            let event_copy = inheritable_copy(event);
            let ready_copy = inheritable_copy(ready);
            // The copy checks that this is a process (`adopt`).
            let me = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 1, GetCurrentProcessId());
            let (Some(event_copy), Some(ready_copy), false) = (event_copy, ready_copy, me.is_null()) else {
                for h in [event_copy, ready_copy, Some(me)].into_iter().flatten().chain([event, ready]) {
                    if !h.is_null() {
                        CloseHandle(h);
                    }
                }
                return Err("the watcher's handles can't be passed on".into());
            };
            let mut args = super::restart_args(&self.first);
            args.push(super::RESTARTED_FLAG.into());
            for h in [event_copy, me, ready_copy] {
                args.push((h as usize).to_string().into());
            }
            let spawned = spawn(&self.exe, &args, &[event_copy, me, ready_copy]);
            for h in [me, event_copy, ready_copy] {
                CloseHandle(h);
            }
            match spawned {
                Ok(child) => {
                    CloseHandle(self.current.process);
                    CloseHandle(self.current.event);
                    if let Some((old, _)) = self.current.ready {
                        CloseHandle(old);
                    }
                    self.current = Watched {
                        process: child.process,
                        pid: child.pid,
                        event,
                        ready: Some((ready, Instant::now())),
                        started: started_unix(child.process),
                    };
                    self.log(&format!("watching process {}", child.pid));
                    Ok(())
                }
                Err(e) => {
                    CloseHandle(event);
                    CloseHandle(ready);
                    Err(e.to_string())
                }
            }
        }
    }

    fn hand_back(&mut self) -> Option<SoundAfter> {
        let name = crate::model::view::device_name_not_running(Lang::English);
        let alone = || !crate::single_instance::session_copy_runs();
        let (playback, original, calls) = saved_outputs();
        let sound = crate::platform::win::hand_back_for_watcher(&playback, original, calls, &name, &alone);
        match &sound {
            Some(sound) => self.log(&format!("gave the sound back: {sound:?}")),
            None => self.log("a copy of the app runs again: the sound is left to it"),
        }
        sound
    }

    fn keep(&mut self, record: &EndRecord) {
        if let Some(path) = super::record_path() {
            super::write_record_at(&path, record.clone());
        }
    }

    fn show(&mut self, text: &WindowText) -> Choice {
        show_window(text)
    }

    fn start_fresh(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        // The person just clicked: the copy may bring its window to the front.
        // SAFETY: a plain call.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        match spawn(&self.exe, &super::fresh_args(&self.first), &[]) {
            Ok(child) => {
                // SAFETY: the handle came from CreateProcessW and isn't kept.
                unsafe { CloseHandle(child.process) };
                self.log(&format!("started process {} for the person", child.pid));
            }
            Err(e) => self.log(&format!("couldn't start the app: {e}")),
        }
    }

    fn log(&mut self, line: &str) {
        note(line);
    }
}

/// The outputs Windows used last, other than the app's, as the app kept
/// them in its settings: where the sound goes back to.
fn saved_outputs() -> (Vec<crate::model::PcOutputId>, crate::platform::PlaybackBack, Option<crate::model::PcOutputId>) {
    let json = crate::folders::settings_dir()
        .and_then(|d| std::fs::read(d.join("config.json")).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    json.as_ref().map(super::saved_outputs).unwrap_or_default()
}

/// A line in the app's log, written by the watcher (which holds the file
/// only while it writes, so that the app can still set a big log aside).
fn note(line: &str) {
    let Some(dir) = crate::log_dir() else { return };
    let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(dir.join("stream-to-speaker.log")) else {
        return;
    };
    // SAFETY: GetSystemTime only writes the SYSTEMTIME it is given.
    let t: SYSTEMTIME = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetSystemTime(&mut t);
        t
    };
    let _ = writeln!(
        f,
        "[{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z INFO  stream_to_speaker::watcher] {}",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
        crate::picker::printable_text(line)
    );
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

/// The window for a start that failed, shown by the copy itself where it
/// has no watcher to show it (a GUI copy whose watcher couldn't start).
pub fn show_couldnt_start(why: StartFailure, error: &str) {
    let lang = Lang::English;
    let now = local_now();
    let record = EndRecord {
        pid: std::process::id(),
        kind: super::EndKind::CouldntStart(why.clone()),
        message: error.to_string(),
        at: None,
        version: crate::display_version().to_string(),
        commit: crate::build_commit().map(str::to_string),
        stack: None,
        time: super::unix_now(),
        gave_up: false,
    };
    let seen = [super::SeenEnd { time: now, what: super::What::Record(record) }];
    // Windows wasn't moved by this copy: only the reason.
    let window = super::Window::CouldntStart { why, sound: SoundAfter::On { output: String::new(), moved: false } };
    show_window(&super::window_text(lang, &window, super::details(lang, &seen)));
}

fn show_window(text: &WindowText) -> Choice {
    use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
    // Sharp on every monitor; refused where the process already chose.
    // SAFETY: a plain call.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    match task_dialog(text) {
        Some(choice) => choice,
        None => message_box(text),
    }
}

/// The window's width in dialog units (Windows' own choice is about 220).
const DIALOG_WIDTH: u32 = 270;

const ID_START: i32 = 1001;
const ID_COPY: i32 = 1002;
const ID_CLOSE: i32 = 1003;

fn id_of(c: Choice) -> i32 {
    match c {
        Choice::StartAgain => ID_START,
        Choice::CopyDetails => ID_COPY,
        Choice::Close => ID_CLOSE,
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Text as the dialog shows it, where its links are on: a zero-width space
/// after every `<`, so that nothing in a device's name or an error's text
/// reads as a link. What is copied is the text as it is.
fn shown(s: &str) -> String {
    s.replace('<', "<\u{200B}")
}

/// What the dialog's callback needs while it runs.
struct DialogState {
    /// The details as they are copied, with Windows' line ends.
    details: Vec<u16>,
    /// The details once copied, without the link.
    expanded_copied: Vec<u16>,
    /// The content once copied (for the window whose button copies).
    content_copied: Vec<u16>,
    log_dir: Option<PathBuf>,
}

type TaskDialogIndirect = unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;

/// Version 6 of the common controls, active on this thread while it lives.
struct CommonControls6 {
    context: HANDLE,
    cookie: usize,
    task_dialog: TaskDialogIndirect,
}

impl CommonControls6 {
    fn load() -> Option<Self> {
        use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
            ActivateActCtx, CreateActCtxW, DeactivateActCtx, ReleaseActCtx, ACTCTXW,
        };
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
        const ACTCTX_FLAG_ASSEMBLY_DIRECTORY_VALID: u32 = 0x004;
        const ACTCTX_FLAG_RESOURCE_NAME_VALID: u32 = 0x008;
        // The manifest in shell32.dll (resource 124) asks for version 6.
        const SHELL32_MANIFEST: usize = 124;
        let mut dir = [0u16; 260];
        // SAFETY: the buffer and its length are this function's; the
        // context's strings outlive CreateActCtxW; the context is released
        // on every path that doesn't keep it.
        unsafe {
            let n = GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) as usize;
            if n == 0 || n >= dir.len() {
                return None;
            }
            let folder: Vec<u16> = dir[..n].iter().copied().chain(Some(0)).collect();
            let source: Vec<u16> = dir[..n].iter().copied().chain("\\shell32.dll".encode_utf16()).chain(Some(0)).collect();
            let actctx = ACTCTXW {
                cbSize: std::mem::size_of::<ACTCTXW>() as u32,
                dwFlags: ACTCTX_FLAG_RESOURCE_NAME_VALID | ACTCTX_FLAG_ASSEMBLY_DIRECTORY_VALID,
                lpSource: source.as_ptr(),
                wProcessorArchitecture: 0,
                wLangId: 0,
                lpAssemblyDirectory: folder.as_ptr(),
                lpResourceName: SHELL32_MANIFEST as PCWSTR,
                lpApplicationName: std::ptr::null(),
                hModule: std::ptr::null_mut(),
            };
            let context = CreateActCtxW(&actctx);
            if context.is_null() || context == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut cookie = 0usize;
            if ActivateActCtx(context, &mut cookie) == 0 {
                ReleaseActCtx(context);
                return None;
            }
            let module = LoadLibraryW(wide("comctl32.dll").as_ptr());
            let found = if module.is_null() { None } else { GetProcAddress(module, c"TaskDialogIndirect".as_ptr().cast()) };
            match found {
                Some(f) => Some(CommonControls6 {
                    context,
                    cookie,
                    task_dialog: std::mem::transmute::<unsafe extern "system" fn() -> isize, TaskDialogIndirect>(f),
                }),
                None => {
                    DeactivateActCtx(0, cookie);
                    ReleaseActCtx(context);
                    None
                }
            }
        }
    }
}

impl Drop for CommonControls6 {
    fn drop(&mut self) {
        use windows_sys::Win32::System::ApplicationInstallationAndServicing::{DeactivateActCtx, ReleaseActCtx};
        // SAFETY: the cookie and context are the ones `load` activated.
        unsafe {
            DeactivateActCtx(0, self.cookie);
            ReleaseActCtx(self.context);
        }
    }
}

fn task_dialog(text: &WindowText) -> Option<Choice> {
    let controls = CommonControls6::load()?;
    let title = wide(&text.title);
    let main = wide(&text.main);
    let content = wide(&shown(&text.content));
    let mut expanded = shown(&text.details);
    let mut expanded_copied = expanded.clone();
    if let Some(link) = &text.copy_link {
        expanded.push_str(&format!("\n\n<a href=\"copy\">{}</a>", shown(link)));
        expanded_copied.push_str(&format!("\n\n{}", shown(&text.copied)));
    }
    let expanded = wide(&expanded);
    let show = wide(&text.show_details);
    let hide = wide(&text.hide_details);
    let footer = wide(&format!("<a href=\"logs\">{}</a>", shown(&text.log_folder)));
    let labels: Vec<Vec<u16>> = text.buttons.iter().map(|(_, l)| wide(l)).collect();
    let buttons: Vec<TASKDIALOG_BUTTON> = text
        .buttons
        .iter()
        .zip(&labels)
        .map(|((c, _), l)| TASKDIALOG_BUTTON { nButtonID: id_of(*c), pszButtonText: l.as_ptr() })
        .collect();
    let state = DialogState {
        details: wide(&text.details.replace('\n', "\r\n")),
        expanded_copied: wide(&expanded_copied),
        content_copied: wide(&format!("{}\n\n{}", shown(&text.content), shown(&text.copied))),
        log_dir: crate::log_dir(),
    };
    // SAFETY: every pointer in the configuration points at a buffer above,
    // which outlives the dialog; the callback reads `state` only while the
    // dialog runs.
    let (result, pressed) = unsafe {
        let mut config: TASKDIALOGCONFIG = std::mem::zeroed();
        config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        config.dwFlags = TDF_ENABLE_HYPERLINKS | TDF_ALLOW_DIALOG_CANCELLATION;
        config.pszWindowTitle = title.as_ptr();
        config.Anonymous1 = TASKDIALOGCONFIG_0 { pszMainIcon: TD_ERROR_ICON };
        config.pszMainInstruction = main.as_ptr();
        config.pszContent = content.as_ptr();
        config.cButtons = buttons.len() as u32;
        config.pButtons = buttons.as_ptr();
        // Enter: Start it again where the window offers it, else Close.
        config.nDefaultButton = id_of(text.default);
        config.pszExpandedInformation = expanded.as_ptr();
        config.pszExpandedControlText = hide.as_ptr();
        config.pszCollapsedControlText = show.as_ptr();
        config.pszFooter = footer.as_ptr();
        config.pfCallback = Some(on_dialog);
        config.lpCallbackData = &state as *const DialogState as isize;
        // Wider than Windows' own choice, so that the main line ("…
        // stopped because of an error.") fits on one line; in dialog
        // units, which grow with the font at every scale.
        config.cxWidth = DIALOG_WIDTH;
        let mut pressed = 0i32;
        let result = (controls.task_dialog)(&config, &mut pressed, std::ptr::null_mut(), std::ptr::null_mut());
        (result, pressed)
    };
    drop(controls);
    if result < 0 {
        return None;
    }
    Some(match pressed {
        ID_START => Choice::StartAgain,
        _ => Choice::Close,
    })
}

unsafe extern "system" fn on_dialog(hwnd: HWND, msg: TASKDIALOG_NOTIFICATIONS, wparam: WPARAM, lparam: LPARAM, data: isize) -> HRESULT {
    let state = &*(data as *const DialogState);
    match msg {
        TDN_CREATED => {
            bring_to_view(hwnd);
            S_OK
        }
        TDN_HYPERLINK_CLICKED => {
            let href = text_at(lparam as PCWSTR);
            if href == "copy" {
                if copy_text(hwnd, &state.details) {
                    SendMessageW(hwnd, TDM_SET_ELEMENT_TEXT as u32, TDE_EXPANDED_INFORMATION as usize, state.expanded_copied.as_ptr() as isize);
                }
            } else if href == "logs" {
                if let Some(dir) = &state.log_dir {
                    if let Err(e) = crate::shell_open(dir.as_os_str()) {
                        note(&format!("couldn't open the log folder: {e}"));
                    }
                }
            }
            S_OK
        }
        TDN_BUTTON_CLICKED if wparam as i32 == ID_COPY => {
            if copy_text(hwnd, &state.details) {
                SendMessageW(hwnd, TDM_SET_ELEMENT_TEXT as u32, TDE_CONTENT as usize, state.content_copied.as_ptr() as isize);
                SendMessageW(hwnd, TDM_ENABLE_BUTTON as u32, ID_COPY as usize, 0);
            }
            // The window stays open.
            S_FALSE
        }
        _ => S_OK,
    }
}

/// Make the window seen as it opens, within Windows' rules: on top of the
/// other windows once (not for ever), in front where Windows lets a program
/// in the background come to the front, and else with its taskbar button
/// flashing until a person brings it there.
unsafe fn bring_to_view(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FlashWindowEx, GetForegroundWindow, SetForegroundWindow, SetWindowPos, FLASHWINFO, FLASHW_ALL, FLASHW_TIMERNOFG,
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, keep);
    SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, keep);
    SetForegroundWindow(hwnd);
    if GetForegroundWindow() != hwnd {
        let flash = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
            uCount: 0,
            dwTimeout: 0,
        };
        FlashWindowEx(&flash);
    }
}

/// A NUL-terminated wide string.
unsafe fn text_at(p: PCWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// Put `text` (NUL-terminated) on the clipboard.
fn copy_text(owner: HWND, text: &[u16]) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    // SAFETY: the memory is allocated with the size of `text` and written
    // within it while locked; the clipboard owns it once SetClipboardData
    // took it, and it is freed here otherwise.
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let memory = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(text));
        let mut done = false;
        if !memory.is_null() {
            let target = GlobalLock(memory) as *mut u16;
            if !target.is_null() {
                std::ptr::copy_nonoverlapping(text.as_ptr(), target, text.len());
                GlobalUnlock(memory);
                done = !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null();
            }
            if !done {
                GlobalFree(memory);
            }
        }
        CloseClipboard();
        done
    }
}

/// Where no task dialog can be shown: a message box with the same words
/// and the details (which Ctrl+C copies from it); where the window offers
/// to start the app again, it asks that, and Yes (Enter) does it.
fn message_box(text: &WindowText) -> Choice {
    let question = text.start_again_question.as_deref();
    let mut body = format!("{}\n\n{}\n\n{}", text.main, text.content, text.details);
    if let Some(q) = question {
        body.push_str("\n\n");
        body.push_str(q);
    }
    let body = wide(&body);
    let title = wide(&text.title);
    let buttons = if question.is_some() { MB_YESNO } else { MB_OK };
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let pressed = unsafe { MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), buttons | MB_ICONERROR | MB_SETFOREGROUND) };
    if question.is_some() && pressed == IDYES {
        Choice::StartAgain
    } else {
        Choice::Close
    }
}
