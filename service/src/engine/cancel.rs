//! Whether the connect running on this thread is still wanted.
//!
//! A connect runs on a thread of its own; when a newer choice supersedes
//! it, the connect stops at its next step (between requests and attempts,
//! and before it binds) instead of setting up a speaker nobody wants. The
//! check is per thread, so the protocol code that asks needs no new
//! argument: it asks [`cancelled`].

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

type Check = Arc<dyn Fn() -> bool + Send + Sync>;

thread_local! {
    static CURRENT: RefCell<Option<Check>> = const { RefCell::new(None) };
}

/// A connect job and the binding made on its behalf. A delay reconnect
/// can carry the same job onto the thread that applies the change.
pub(crate) struct Binding {
    pub cancelled: Arc<AtomicBool>,
    pub speaker: crate::model::SpeakerId,
    pub picks_seen: u64,
    welcome_level: Option<u8>,
    /// When the receiver asks for a password, whether it refused one typed for this connect.
    pub password_rejected: OnceLock<bool>,
    /// The final error from this connect’s delay reconnect.
    pub receiver_refusal: OnceLock<String>,
    pub delay_failure: OnceLock<String>,
    pub number: AtomicU64,
    /// The transport ids and numbers of the sessions this connect let go.
    pub released: Mutex<Vec<(String, u64)>>,
    pub pairing: Option<Box<dyn Fn(bool) + Send + Sync>>,
    first_answer: Once,
    on_answer: Box<dyn Fn() + Send + Sync>,
}

thread_local! {
    static BINDING: RefCell<Option<Arc<Binding>>> = const { RefCell::new(None) };
    static ASKING: Cell<bool> = const { Cell::new(false) };
    static BLOCKED_HERE: Cell<bool> = const { Cell::new(false) };
}

impl Binding {
    pub fn new(speaker: crate::model::SpeakerId, welcome_level: Option<u8>, picks_seen: u64, on_answer: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            speaker,
            picks_seen,
            cancelled: Arc::new(AtomicBool::new(false)),
            number: AtomicU64::new(0),
            released: Mutex::new(Vec::new()),
            welcome_level,
            password_rejected: OnceLock::new(),
            receiver_refusal: OnceLock::new(),
            delay_failure: OnceLock::new(),
            pairing: None,
            first_answer: Once::new(),
            on_answer: Box::new(on_answer),
        }
    }

    pub fn enter(self: &Arc<Self>) -> Scope {
        let job = self.clone();
        let scope = enter(Arc::new(move || job.cancelled.load(Ordering::SeqCst)));
        BINDING.with(|b| *b.borrow_mut() = Some(self.clone()));
        scope
    }
}

pub(crate) fn binding() -> Option<Arc<Binding>> {
    BINDING.with(|b| b.borrow().clone())
}

/// The volume chosen in first run, before the receiver starts playing.
pub(crate) fn welcome_level() -> Option<u8> {
    BINDING.with_borrow(|job| job.as_ref().and_then(|j| j.welcome_level))
}

/// While this scope lives, replies are from the speaker being asked.
/// The same connect thread can also tear down a different speaker.
pub(crate) fn asking_speaker() -> Asking {
    Asking(ASKING.replace(true))
}

pub(crate) struct Asking(bool);

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.set(self.0);
    }
}

/// Whether `e` is Windows refusing a connection on this PC, before anything
/// reaches the other device: what a VPN that blocks everything outside its
/// tunnel, or a firewall rule on this PC, does to a connection (error
/// 10013, at once).
pub(crate) fn refused_on_this_pc(e: &std::io::Error) -> bool {
    const WSAEACCES: i32 = 10013;
    e.raw_os_error() == Some(WSAEACCES) || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// A connection to the speaker being asked failed with `e`. When this PC
/// refused it, the work on this thread remembers that until
/// [`take_blocked_here`] asks, or until the speaker answers.
pub(crate) fn connect_failed(e: &std::io::Error) {
    if ASKING.get() && refused_on_this_pc(e) {
        BLOCKED_HERE.set(true);
    }
}

/// Whether this PC refused a connection to the speaker asked on this
/// thread since the last time this was asked (or since the speaker last
/// answered). Asking forgets it.
pub(crate) fn take_blocked_here() -> bool {
    BLOCKED_HERE.replace(false)
}

/// Report the first reply across the look and all attempts made by this job.
pub(crate) fn speaker_answered() {
    if ASKING.get() {
        BLOCKED_HERE.set(false);
        BINDING.with_borrow(|job| {
            if let Some(job) = job {
                job.first_answer.call_once(|| (job.on_answer)());
            }
        });
    }
}

/// While alive, [`cancelled`] on this thread asks `check`.
pub struct Scope(());

/// Make `check` the answer to [`cancelled`] on this thread until the
/// returned scope is dropped.
pub fn enter(check: Check) -> Scope {
    CURRENT.with(|c| *c.borrow_mut() = Some(check));
    Scope(())
}

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = None);
        BINDING.with(|b| *b.borrow_mut() = None);
    }
}

/// Whether the connect on this thread has been superseded. False on a
/// thread that isn't running one.
pub fn cancelled() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|check| check()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_scope_answers_only_on_its_own_thread_and_only_while_alive() {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let scope = enter(Arc::new(move || f.load(Ordering::SeqCst)));
        assert!(!cancelled());
        flag.store(true, Ordering::SeqCst);
        assert!(cancelled());
        assert!(!std::thread::spawn(cancelled).join().unwrap(), "another thread isn't affected");
        drop(scope);
        assert!(!cancelled());
    }

    #[test]
    fn a_connection_this_pc_refused_is_remembered_for_the_speaker_being_asked() {
        let refused = || std::io::Error::from_raw_os_error(10013);
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        assert!(refused_on_this_pc(&refused()));
        assert!(!refused_on_this_pc(&timed_out));
        assert!(!refused_on_this_pc(&std::io::Error::from_raw_os_error(10061)), "the speaker refused, not this PC");

        // Outside a request to the speaker (the same thread may be letting
        // go of another one) nothing is remembered.
        connect_failed(&refused());
        assert!(!take_blocked_here());

        let asking = asking_speaker();
        connect_failed(&timed_out);
        assert!(!take_blocked_here());
        connect_failed(&refused());
        assert!(take_blocked_here());
        assert!(!take_blocked_here(), "asking forgets it");

        // A reply from the speaker: the connection isn't blocked after all.
        connect_failed(&refused());
        speaker_answered();
        assert!(!take_blocked_here());
        drop(asking);
    }
}
