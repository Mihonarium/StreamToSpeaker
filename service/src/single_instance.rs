//! One running copy per PC. Tray and headless launches both claim the session
//! before checking the machine-wide mutex that Setup also uses. A duplicate
//! exits. If the running copy has a window, a manual launch asks to see it.
//! A launch while the running copy is closing waits for it to end.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// What creating the machine-wide mutex said about other copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineLock {
    /// We created it: no other copy runs on this PC.
    Created,
    /// It existed and this account could open it: a copy runs under this
    /// account, with `--headless` or in another session.
    HeldByThisAccount,
    /// It exists but this account may not open it (access denied): a copy
    /// runs in another account or as administrator.
    HeldElsewhere,
    /// Neither created nor opened, for some other reason: start anyway.
    Unavailable,
}

/// Classify `CreateMutex`'s outcome: whether it returned a handle, and
/// `GetLastError()` right after the call.
pub fn machine_lock_from(handle: bool, last_error: u32) -> MachineLock {
    match (handle, last_error) {
        (true, ERROR_ALREADY_EXISTS) => MachineLock::HeldByThisAccount,
        (true, _) => MachineLock::Created,
        (false, ERROR_ACCESS_DENIED) => MachineLock::HeldElsewhere,
        (false, _) => MachineLock::Unavailable,
    }
}

const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_ALREADY_EXISTS: u32 = 183;

/// Shown to someone who starts the app while a copy in their session is
/// still quitting after [`CLOSING_WAIT`].
pub const STILL_CLOSING: &str = "Stream To Speaker is still closing. Start it again in a moment.";

/// How long a launch waits for a copy that is quitting to end, and how
/// often it looks. A quit waits for the speaker a few seconds at most.
#[cfg_attr(not(windows), allow(dead_code))]
const CLOSING_WAIT: Duration = Duration::from_secs(15);
#[cfg_attr(not(windows), allow(dead_code))]
const CLOSING_POLL: Duration = Duration::from_millis(100);

/// Shown to someone who starts the app while a copy runs where this
/// launch can't reach it.
pub const RUNNING_ELSEWHERE: &str = "Stream To Speaker is already running on this PC, in another \
     account or as administrator. Only one copy can run at a time.";

/// What a launch that has no window in its own session to hand over
/// to does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    Run,
    /// Don't start. `log` names the cause; `tell`, if set, is shown to the
    /// user.
    Exit { log: &'static str, tell: Option<&'static str> },
}

/// `at_sign_in`: launched by the start-at-sign-in entry, which never
/// shows a message (one at every sign-in would be a nuisance).
pub fn launch(lock: MachineLock, at_sign_in: bool) -> Launch {
    match lock {
        MachineLock::Created | MachineLock::Unavailable => Launch::Run,
        MachineLock::HeldByThisAccount => Launch::Exit {
            log: "a copy is already running for this account (with --headless, or in another session)",
            tell: None,
        },
        MachineLock::HeldElsewhere => Launch::Exit {
            log: "a copy is already running on this PC that this account can't reach (access to its \
                  instance lock denied: it runs in another account or as administrator)",
            tell: (!at_sign_in).then_some(RUNNING_ELSEWHERE),
        },
    }
}

/// A second launch asked to be shown and the GUI hasn't acted on it yet.
static PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
static WAKE_SHELL: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

#[cfg(windows)]
pub(crate) fn wake_on_activation(wake: impl Fn() + Send + Sync + 'static) {
    let _ = WAKE_SHELL.set(Box::new(wake));
}

/// GUI: whether a hand-off is waiting, without consuming it.
pub fn activation_pending() -> bool {
    PENDING.load(Ordering::Acquire)
}

/// GUI: consume a waiting hand-off (true = the user asked to see us).
pub fn take_activation() -> bool {
    PENDING.swap(false, Ordering::AcqRel)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn on_activation() {
    PENDING.store(true, Ordering::Release);
    #[cfg(windows)]
    if let Some(wake) = WAKE_SHELL.get() { wake(); }
}

/// Outcome of [`claim`].
#[derive(Debug)]
pub enum Claim {
    /// We are the first instance; keep this alive for the process.
    First,
    /// Another copy owns the session. A manual launch asks for its window
    /// if it has one. The caller should exit.
    Another,
    /// A copy in this session is quitting and hadn't ended after
    /// [`CLOSING_WAIT`]. The caller should exit, saying [`STILL_CLOSING`].
    StillClosing,
}

/// Become the session's instance, or hand off to the one that is; wait
/// for one that is quitting.
pub fn claim() -> Claim {
    claim_for_launch(true)
}

/// A sign-in launch leaves an existing instance in the tray.
pub fn claim_for_launch(activate: bool) -> Claim {
    claim_for_mode(activate, true)
}

pub fn claim_for_mode(activate: bool, has_window: bool) -> Claim {
    imp::claim(activate, has_window)
}

/// Say that this copy is quitting, as it stops showing its window: a launch
/// from now on waits for it to end instead of handing over to it.
pub fn announce_closing() {
    imp::announce_closing()
}

/// A copy of the app is the session's instance now: the app's watcher asks
/// before it starts one again, since a copy a person started meanwhile has
/// a watcher of its own.
pub fn session_copy_runs() -> bool {
    imp::session_copy_runs()
}

/// Whether the copy that owns this session has a window a launch can ask for.
pub fn session_has_window() -> bool {
    imp::session_has_window()
}

/// Said to a person who starts the app while a copy without a window runs.
pub const RUNNING_WITHOUT_WINDOW: &str = "Stream To Speaker is already running on this PC without a window (it was started with \
     --headless). Only one copy can run at a time.";

/// One look at the session's instance.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Seen {
    /// Another copy holds the session's instance lock (else this look took
    /// it).
    exists: bool,
    /// That copy has said it is quitting.
    closing: bool,
}

/// Look until no copy holds the session (this launch is first), one runs
/// (hand over to it), or `pause` gives up on one that is quitting.
#[cfg_attr(not(windows), allow(dead_code))]
fn claim_with(mut look: impl FnMut() -> Seen, mut pause: impl FnMut() -> bool) -> Claim {
    loop {
        let seen = look();
        if !seen.exists {
            return Claim::First;
        }
        if !seen.closing {
            return Claim::Another;
        }
        if !pause() {
            return Claim::StillClosing;
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{Claim, Seen};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
        INFINITE,
    };

    const MUTEX_NAME: &str = "Local\\StreamToSpeaker.Instance";
    const EVENT_NAME: &str = "Local\\StreamToSpeaker.Activate";
    /// Exists while the session's copy is quitting.
    const CLOSING_NAME: &str = "Local\\StreamToSpeaker.Closing";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Take the session's instance lock if no copy holds it; else whether
    /// the copy that does is quitting.
    fn look() -> Seen {
        let name = wide(MUTEX_NAME);
        let (h, existed) = unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            (h, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        if h.is_null() {
            log::warn!("single instance: CreateMutexW failed; continuing without a hand-off");
            return Seen { exists: false, closing: false };
        }
        if !existed {
            // Ours now; the handle is leaked on purpose: it must live as
            // long as the process.
            return Seen { exists: false, closing: false };
        }
        // Theirs: don't keep it alive past their exit.
        unsafe { CloseHandle(h) };
        let closing_name = wide(CLOSING_NAME);
        let closing = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, closing_name.as_ptr()) };
        if !closing.is_null() {
            unsafe { CloseHandle(closing) };
        }
        Seen { exists: true, closing: !closing.is_null() }
    }

    pub fn claim(activate: bool, has_window: bool) -> Claim {
        let started = std::time::Instant::now();
        let claim = super::claim_with(look, || {
            if started.elapsed() >= super::CLOSING_WAIT {
                return false;
            }
            std::thread::sleep(super::CLOSING_POLL);
            true
        });
        match claim {
            Claim::First if !has_window => return Claim::First,
            Claim::First => {}
            Claim::Another => {
                if activate { signal_first(); }
                return Claim::Another;
            }
            Claim::StillClosing => return Claim::StillClosing,
        }
        let ev_name = wide(EVENT_NAME);
        let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, ev_name.as_ptr()) };
        if ev.is_null() {
            log::warn!("single instance: CreateEventW failed; a second launch can't raise us");
            return Claim::First;
        }
        let ev = ev as isize;
        std::thread::Builder::new()
            .name("stream-to-speaker-activate".into())
            .spawn(move || loop {
                let rc = unsafe { WaitForSingleObject(ev as HANDLE, INFINITE) };
                if rc != 0 {
                    // WAIT_FAILED etc.: don't spin.
                    log::warn!("single instance: activation wait failed ({})", rc);
                    return;
                }
                log::info!("another launch asked this instance to show itself");
                super::on_activation();
            })
            .ok();
        Claim::First
    }

    pub fn session_has_window() -> bool {
        let name = wide(EVENT_NAME);
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if event.is_null() { return false; }
        unsafe { CloseHandle(event) };
        true
    }

    pub fn session_copy_runs() -> bool {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
        let name = wide(MUTEX_NAME);
        let h = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if h.is_null() {
            // There, but this process may not open it.
            return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        }
        unsafe { CloseHandle(h) };
        true
    }

    pub fn announce_closing() {
        let name = wide(CLOSING_NAME);
        // Leaked on purpose: it says "quitting" until this process ends.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        if h.is_null() {
            log::warn!("single instance: couldn't say this copy is quitting; a launch meanwhile may do nothing");
        }
    }

    /// Wake the first instance. Its event can lag its mutex by a moment
    /// at startup, so retry briefly.
    fn signal_first() {
        let name = wide(EVENT_NAME);
        for _ in 0..20 {
            let h = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
            if !h.is_null() {
                unsafe {
                    // We are the process the user just launched, so we
                    // may lend the foreground to the instance we wake.
                    windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                        windows_sys::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                    );
                    SetEvent(h);
                    windows_sys::Win32::Foundation::CloseHandle(h);
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        log::warn!("single instance: the running instance didn't answer the hand-off");
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Claim;
    pub fn claim(_activate: bool, _has_window: bool) -> Claim {
        Claim::First
    }
    pub fn announce_closing() {}
    pub fn session_has_window() -> bool {
        false
    }
    pub fn session_copy_runs() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_mutex_outcomes() {
        assert_eq!(machine_lock_from(true, 0), MachineLock::Created);
        assert_eq!(machine_lock_from(true, 183), MachineLock::HeldByThisAccount);
        assert_eq!(machine_lock_from(false, 5), MachineLock::HeldElsewhere);
        assert_eq!(machine_lock_from(false, 1450), MachineLock::Unavailable);
    }

    #[cfg(windows)]
    #[test]
    fn error_codes_are_windows_own() {
        use windows_sys::Win32::Foundation as F;
        assert_eq!(ERROR_ACCESS_DENIED, F::ERROR_ACCESS_DENIED);
        assert_eq!(ERROR_ALREADY_EXISTS, F::ERROR_ALREADY_EXISTS);
    }

    #[test]
    fn a_copy_out_of_reach_is_reported_to_whoever_started_the_app() {
        match launch(MachineLock::HeldElsewhere, false) {
            Launch::Exit { log, tell } => {
                assert_eq!(
                    tell,
                    Some(
                        "Stream To Speaker is already running on this PC, in another account or as \
                         administrator. Only one copy can run at a time."
                    )
                );
                assert!(log.contains("denied") && log.contains("another account"), "{log}");
            }
            Launch::Run => panic!("started next to another copy"),
        }
        // At sign-in: the same exit, logged only.
        match launch(MachineLock::HeldElsewhere, true) {
            Launch::Exit { log, tell } => {
                assert_eq!(tell, None);
                assert!(log.contains("another account"), "{log}");
            }
            Launch::Run => panic!("started next to another copy"),
        }
    }

    #[test]
    fn this_accounts_own_copy_keeps_the_quiet_exit() {
        for at_sign_in in [false, true] {
            match launch(MachineLock::HeldByThisAccount, at_sign_in) {
                Launch::Exit { log, tell } => {
                    assert_eq!(tell, None);
                    assert!(!log.contains("administrator"), "{log}");
                }
                Launch::Run => panic!("started next to another copy"),
            }
            assert_eq!(launch(MachineLock::Created, at_sign_in), Launch::Run);
            assert_eq!(launch(MachineLock::Unavailable, at_sign_in), Launch::Run);
        }
    }

    fn seen(exists: bool, closing: bool) -> Seen {
        Seen { exists, closing }
    }

    /// `claim_with` over these looks, with a pause that allows `pauses`.
    fn claim_over(looks: &[Seen], pauses: usize) -> (Claim, usize) {
        let mut looks = looks.iter().copied();
        let mut paused = 0;
        let claim = claim_with(
            || looks.next().expect("looked once too often"),
            || {
                paused += 1;
                paused <= pauses
            },
        );
        (claim, paused)
    }

    #[test]
    fn a_launch_waits_for_a_copy_that_is_closing_and_then_starts() {
        let (claim, paused) = claim_over(&[seen(true, true), seen(true, true), seen(false, false)], 100);
        assert!(matches!(claim, Claim::First));
        assert_eq!(paused, 2);
    }

    #[test]
    fn a_launch_hands_over_to_a_copy_that_runs() {
        assert!(matches!(claim_over(&[seen(true, false)], 100).0, Claim::Another));
        assert!(matches!(claim_over(&[seen(false, false)], 100).0, Claim::First));
    }

    #[test]
    fn a_copy_that_takes_too_long_to_close_is_reported() {
        let (claim, _) = claim_over(&[seen(true, true); 4], 3);
        assert!(matches!(claim, Claim::StillClosing));
    }

    #[test]
    fn activation_is_remembered_until_taken() {
        // The request waits for the GUI to take it.
        on_activation();
        assert!(activation_pending());
        assert!(take_activation());
        assert!(!activation_pending());
        assert!(!take_activation());
    }
}
