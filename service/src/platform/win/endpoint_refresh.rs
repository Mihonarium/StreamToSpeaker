//! When the audio worker opens an output's Core Audio objects again.
//!
//! The objects activated on an output (its volume, its meter, its session
//! manager) belong to Windows' audio service: when that service restarts
//! (an audio driver installed, Windows' sound troubleshooter, a crash of
//! the audio engine) they stop working, while Windows goes on listing the
//! output under the same id. And one Windows refused to make, as it can
//! while its audio services start at sign-in, stays missing. Kept as they
//! were, the level meter, the volume Windows shows and the apps on each
//! output would stay wrong until the app restarts.

use std::time::{Duration, Instant};

/// An output whose objects failed or weren't all made is opened again
/// after this long, no sooner: Windows' audio service takes a moment to
/// come back.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(2);

/// Every output's objects are opened again after this long anyway: after a
/// restart of the audio service, objects made before it may go on
/// answering without an error, which can't be told from working ones.
pub(crate) const REOPEN_EVERY: Duration = Duration::from_secs(10);

/// Whether the worker opens an output's objects again at `now`: `opened`
/// is when it last opened them (or tried to), `failed` whether a call on
/// one of them failed since, `missing` whether Windows didn't make one.
pub(crate) fn reopen_due(opened: Instant, now: Instant, failed: bool, missing: bool) -> bool {
    let age = now.saturating_duration_since(opened);
    age >= REOPEN_EVERY || ((failed || missing) && age >= RETRY_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_opened_again_when_they_failed_are_missing_or_are_old() {
        let opened = Instant::now();
        let after = |d: Duration| opened + d;
        let moment = Duration::from_millis(500);
        // Working, opened a moment ago: kept.
        assert!(!reopen_due(opened, after(moment), false, false));
        // A call failed, or Windows didn't make one: opened again, but not
        // before the retry delay.
        assert!(!reopen_due(opened, after(moment), true, false));
        assert!(!reopen_due(opened, after(moment), false, true));
        assert!(reopen_due(opened, after(RETRY_AFTER), true, false));
        assert!(reopen_due(opened, after(RETRY_AFTER), false, true));
        // Working all along: opened again after a while anyway.
        assert!(!reopen_due(opened, after(REOPEN_EVERY - moment), false, false));
        assert!(reopen_due(opened, after(REOPEN_EVERY), false, false));
        // A clock that seems to go back keeps what was opened.
        assert!(!reopen_due(after(moment), opened, true, true));
    }
}
