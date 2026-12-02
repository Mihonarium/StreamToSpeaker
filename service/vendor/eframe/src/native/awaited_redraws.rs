// Written for the copy of eframe kept with Stream To Speaker, and licensed
// like the rest of it: MIT OR Apache-2.0 (LICENSE-MIT, LICENSE-APACHE).

//! Redraws that were asked for and haven't come.
//!
//! The file uses the standard library only: the app compiles it into its
//! own tests, where its tests run.

use std::collections::HashMap;
use std::time::Instant;

/// The redraws that were asked of the system and haven't come yet, and
/// when to ask for each again.
///
/// A redraw is asked of the system once, and the frame is drawn when the
/// system's paint message arrives. On Windows that message does not arrive
/// when it is asked for while a menu is open, which runs a message loop of
/// its own. Without this record nothing would ask again: the request was
/// handed over, and egui, told that a frame is on its way, passes on no
/// further request until a frame is drawn. An app whose windows are all
/// closed gets no click or key that would start a frame either, and would
/// stay undrawn for good.
pub(crate) struct AwaitedRedraws<K: std::hash::Hash + Eq + Copy> {
    /// When to ask again, and how long to wait after that asking.
    waiting: HashMap<K, (Instant, std::time::Duration)>,
}

impl<K: std::hash::Hash + Eq + Copy> Default for AwaitedRedraws<K> {
    fn default() -> Self {
        Self { waiting: HashMap::default() }
    }
}

impl<K: std::hash::Hash + Eq + Copy> AwaitedRedraws<K> {
    /// The wait before the first asking again; it doubles with each one.
    const FIRST: std::time::Duration = std::time::Duration::from_millis(100);
    /// The longest wait between two askings.
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(2);

    /// A redraw of `window` was asked for.
    pub(crate) fn asked(&mut self, window: K, now: Instant) {
        self.waiting.entry(window).or_insert((now + Self::FIRST, Self::FIRST));
    }

    /// `window` is being drawn, or will get no redraw.
    pub(crate) fn came(&mut self, window: K) {
        self.waiting.remove(&window);
    }

    /// The windows to ask again now. Each waits twice as long for its next
    /// asking, up to [`Self::LONGEST`].
    pub(crate) fn overdue(&mut self, now: Instant) -> Vec<K> {
        let mut due = Vec::new();
        for (window, (again_at, wait)) in &mut self.waiting {
            if *again_at <= now {
                *wait = (*wait * 2).min(Self::LONGEST);
                *again_at = now + *wait;
                due.push(*window);
            }
        }
        due
    }

    /// When the next asking again is due.
    pub(crate) fn next(&self) -> Option<Instant> {
        self.waiting.values().map(|(again_at, _)| *again_at).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_redraw_that_does_not_come_is_asked_for_again_less_and_less_often_until_it_comes() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut redraws = AwaitedRedraws::<u32>::default();
        assert_eq!(redraws.next(), None);

        redraws.asked(1, at(0));
        assert_eq!(redraws.next(), Some(at(100)));
        assert!(redraws.overdue(at(99)).is_empty());
        // Asking for it once more doesn't put the asking again off.
        redraws.asked(1, at(50));
        assert_eq!(redraws.overdue(at(100)), [1]);
        assert_eq!(redraws.next(), Some(at(300)));
        assert_eq!(redraws.overdue(at(300)), [1]);
        assert_eq!(redraws.next(), Some(at(700)));
        // The wait doubles up to two seconds.
        let mut now = 700;
        for wait in [800, 1600, 2000, 2000] {
            assert_eq!(redraws.overdue(at(now)), [1]);
            now += wait;
            assert_eq!(redraws.next(), Some(at(now)));
        }

        // Another window's redraw comes: nothing is asked again for it.
        redraws.asked(2, at(now));
        redraws.came(2);
        redraws.came(1);
        assert_eq!(redraws.next(), None);
        assert!(redraws.overdue(at(now + 10_000)).is_empty());
        // After it came, the next asking starts from the short wait.
        redraws.asked(1, at(now));
        assert_eq!(redraws.next(), Some(at(now + 100)));
    }
}
