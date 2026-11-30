//! Sample cumulative receiver counters once per window. A quiet transport
//! can suggest a lead to return to; only a listener can confirm playback.
use crate::airplay::loss::LossCounts;
use std::time::{Duration, Instant};

/// False restores offers only after the engine observes a disconnect.
pub const RESENDS_FEED_OFFER: bool = true;
/// Sustain the request rate in consecutive windows; one burst is recoverable.
const LOSS_WINDOW: Duration = Duration::from_secs(1);
const BAD_WINDOWS: u32 = 2;
const REQUESTED_PERCENT: u64 = 1;
/// Remember a lead after this long with sound sent and no requested repairs.
/// None disables remembering it. The survey did not measure this interval.
const CALM_FOR: Option<Duration> = Some(Duration::from_secs(30));

#[derive(Default, PartialEq, Debug)]
pub(super) enum Advice {
    #[default]
    None,
    Offer,
    Remember,
}

pub(super) struct Observation {
    pub number: u64,
    last: Instant,
    counts: LossCounts,
    bad: u32,
    calm: Duration,
}
impl Observation {
    pub fn new(number: u64, now: Instant, counts: LossCounts) -> Self {
        Self {
            number,
            last: now,
            counts,
            bad: 0,
            calm: Duration::ZERO,
        }
    }
    pub fn sample(&mut self, now: Instant, counts: LossCounts) -> Advice {
        let elapsed = now.saturating_duration_since(self.last);
        if elapsed < LOSS_WINDOW {
            return Advice::None;
        }
        let prev = self.counts;
        self.last = now;
        self.counts = counts;
        let sent = counts.originals.saturating_sub(prev.originals);
        let requested = counts.requested.saturating_sub(prev.requested);
        let expired = counts.expired > prev.expired;
        let sounding = counts.sounding > prev.sounding;
        let bad = sent > 0
            && sounding
            && (expired || requested.saturating_mul(100) >= sent.saturating_mul(REQUESTED_PERCENT));
        self.bad = if bad { self.bad.saturating_add(1) } else { 0 };
        let was_calm = self.calm;
        self.calm = if sounding && requested == 0 && !expired {
            // A suspended PC or a missed watch tick cannot establish calm
            // for longer than the actual audio carried in the interval.
            self.calm.saturating_add(
                elapsed.min(
                    crate::airplay::pacing::packet_duration()
                        .saturating_mul(sent.min(u64::from(u32::MAX)) as u32),
                ),
            )
        } else {
            Duration::ZERO
        };
        if RESENDS_FEED_OFFER && self.bad == BAD_WINDOWS {
            Advice::Offer
        } else if CALM_FOR.is_some_and(|limit| was_calm < limit && self.calm >= limit) {
            Advice::Remember
        } else {
            Advice::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_requests_or_expired_repairs_offer_once_and_calm_audio_is_remembered() {
        let start = Instant::now();
        let mut counts = LossCounts::default();
        let mut obs = Observation::new(1, start, counts);
        for sec in 1..=35 {
            counts.originals += 126;
            counts.sounding += 126;
            if sec == 1 {
                counts.requested += 2;
            }
            if sec == 2 || sec == 3 {
                counts.expired += 1;
            }
            let advice = obs.sample(start + Duration::from_secs(sec), counts);
            let expected = match sec {
                2 => Advice::Offer,
                33 => Advice::Remember,
                _ => Advice::None,
            };
            assert_eq!(advice, expected, "second {sec}");
            assert_eq!(
                obs.sample(start + Duration::from_secs(sec), counts),
                Advice::None
            );
        }
    }
}
