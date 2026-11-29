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

use std::collections::HashMap;
use std::hash::Hash;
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

/// Each successful Item and GetId is evidence, even when a sibling fails.
pub(super) struct Inventory<K, V> {
    pub items: HashMap<K, V>,
    pub complete: bool,
}

impl<K: Eq + Hash, V> Inventory<K, V> {
    pub fn read(count: Option<u32>, mut item: impl FnMut(u32) -> Option<(K, V)>) -> Self {
        let mut list = Self { items: HashMap::new(), complete: count.is_some() };
        for i in 0..count.unwrap_or(0) {
            if let Some((id, value)) = item(i) {
                list.items.insert(id, value);
            } else {
                list.complete = false;
            }
        }
        list
    }

    pub fn remove_absent<T>(&self, known: &mut HashMap<K, T>) {
        if self.complete { known.retain(|id, _| self.items.contains_key(id)); }
    }

    /// An identified match wins. Only retain the previous match if this read
    /// left its presence or its identity unknown.
    pub fn identified(self, previous: Option<K>, mut matches: impl FnMut(&K) -> Option<bool>) -> Option<K> {
        let mut keep = !self.complete;
        for id in self.items.into_keys() {
            let ours = matches(&id);
            if ours == Some(true) { return Some(id); }
            if previous.as_ref() == Some(&id) { keep = ours.is_none(); }
        }
        previous.filter(|_| keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_and_disabled_inventories_keep_independent_successes() {
        let read = || Inventory::read(Some(3), |i| [Some((7, ())), None, Some((9, ()))][i as usize]);
        let mut active = HashMap::from([(7, ()), (8, ())]);
        let partial = read();
        partial.remove_absent(&mut active);
        active.extend(partial.items);
        assert_eq!(active.len(), 3);
        assert_eq!(read().identified(None, |i| Some(*i == 9)), Some(9));
        assert_eq!(read().identified(Some(8), |_| Some(false)), Some(8));
        assert_eq!(read().identified(Some(7), |_| Some(false)), None);
        let complete = || Inventory::read(Some(1), |_| Some((9, ())));
        assert_eq!(complete().identified(Some(9), |_| None), Some(9));
        assert_eq!(complete().identified(Some(8), |_| None), None);
        complete().remove_absent(&mut active);
        assert_eq!(active, HashMap::from([(9, ())]));
    }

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
