//! Listening check on the live PCM stream. All input times are on the PC's monotonic clock.
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::audio_loop::duration_of;
use crate::model::situation::WayChoice;
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};
use serde::{Deserialize, Serialize};

pub const TICKS: usize = 8;
const REACTION_MS: i64 = 250;
const EARLY_MS: i64 = 25;
const USABLE_LATER_TAPS: usize = 4;
const MAX_SPREAD_MS: i64 = 100;
const MATCH_WINDOW_MS: i64 = 200;
const MAX_BASE_CHANGE_MS: u32 = 150;
const RATE: usize = WIRE_SAMPLE_RATE as usize;
const LEAD_FRAMES: usize = RATE * 3 / 4;
const CLICK_FRAMES: usize = RATE * 8 / 1000;

#[derive(Debug, PartialEq, Eq)]
pub enum NoEstimate {
    Incomplete,
    Uneven,
}

/// Use the first reaction to resolve whole-beat ambiguity. Fit each later press to
/// a real onset, retaining at most one press per tick (the first in its window).
pub fn estimate(ticks: &[Instant], taps: &[Instant]) -> Result<u32, NoEstimate> {
    if ticks.len() != TICKS || !ticks.windows(2).all(|p| p[0] < p[1]) || !taps.is_sorted() {
        return Err(NoEstimate::Incomplete);
    }
    let first = taps.first().ok_or(NoEstimate::Incomplete)?;
    let elapsed = |tap: Instant, tick: Instant| -> i64 {
        if tap >= tick {
            (tap - tick).as_millis() as i64
        } else {
            -((tick - tap).as_millis() as i64)
        }
    };
    let coarse = elapsed(*first, ticks[0]) - REACTION_MS;
    if coarse < -MATCH_WINDOW_MS {
        return Err(NoEstimate::Uneven);
    }
    let mut values = [None; TICKS];
    for &tap in &taps[1..] {
        let (index, fine) = ticks
            .iter()
            .enumerate()
            .map(|(i, &tick)| (i, elapsed(tap, tick) + EARLY_MS))
            .min_by_key(|(_, fine)| (fine - coarse).abs())
            .unwrap();
        if index != 0 && (fine - coarse).abs() <= MATCH_WINDOW_MS {
            values[index].get_or_insert(fine);
        }
    }
    // Without the final beat a missed first tick is indistinguishable from
    // a longer path. Never report that extra second.
    if values[TICKS - 1].is_none() {
        return Err(NoEstimate::Incomplete);
    }
    let mut usable: Vec<_> = values.into_iter().flatten().collect();
    if usable.len() < USABLE_LATER_TAPS {
        return Err(NoEstimate::Incomplete);
    }
    usable.sort_unstable();
    if usable[usable.len() - 1] - usable[0] > MAX_SPREAD_MS {
        return Err(NoEstimate::Uneven);
    }
    let mid = usable.len() / 2;
    let twice_median = usable[mid] + usable[(usable.len() - 1) / 2];
    if twice_median < -2 * EARLY_MS {
        return Err(NoEstimate::Uneven);
    }
    Ok(((twice_median.max(0) + 10) / 20 * 10) as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Route {
    Upnp(crate::stream_profile::StreamProfile),
    AirPlay(crate::airplay::record::AirPlayWay),
    Sendspin,
    MusicAssistant(std::net::IpAddr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub route: Route,
    pub own_ms: u32,
    pub floor_ms: u32,
    pub change_ms: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurement {
    pub setting: Setting,
    pub ms: u32,
}

impl Measurement {
    pub fn adjusted(self, route: Option<Route>, own: u32, floor: u32, change: i32) -> Option<u32> {
        let at = self.setting;
        if route.is_some_and(|current| current != at.route)
            || own.abs_diff(at.own_ms) > MAX_BASE_CHANGE_MS
            || floor.abs_diff(at.floor_ms) > MAX_BASE_CHANGE_MS
        {
            return None;
        }
        Some((i64::from(self.ms) + i64::from(change) - i64::from(at.change_ms)).clamp(0, u32::MAX.into()) as u32)
    }
}

/// Cleared under the session lock whenever the binding goes away. A receiver
/// with a conflicting device ID can keep its check only for this connection.
#[derive(Default)]
pub(crate) struct SessionCheck {
    pub active: Weak<Mutex<TickAudio>>,
    pub temporary: Option<(WayChoice, Measurement)>,
}

/// The page owns the run. The audio thread holds only a Weak reference.
pub struct Check {
    pub id: String,
    pub connection: u64,
    pub way: WayChoice,
    pub setting: Setting,
    pub audio: Arc<Mutex<TickAudio>>,
    pub taps: Vec<Instant>,
}

impl Check {
    pub fn new(id: String, connection: u64, way: WayChoice, setting: Setting) -> Self {
        let tail = Duration::from_millis(
            u64::from(setting.own_ms.saturating_add_signed(setting.change_ms))
                .saturating_add(1500)
                .max(4500),
        );
        Self {
            id,
            connection,
            way,
            setting,
            audio: Arc::new(Mutex::new(TickAudio::new(tail))),
            taps: Vec::new(),
        }
    }

    pub fn tap(&mut self, now: Instant) {
        let mut audio = self.audio.lock().unwrap();
        if now >= audio.deadline || self.taps.len() >= TICKS * 8 {
            return;
        }
        if let Some(first) = audio.onsets.first() {
            if now < *first {
                return;
            }
            if self.taps.is_empty() {
                // Leave time for the last heard tick, even on a multi-second path.
                audio.tail = now - *first + Duration::from_millis(200);
                audio.update_deadline();
            }
            self.taps.push(now);
        }
    }

    pub fn result(&self, now: Instant) -> Option<Result<u32, NoEstimate>> {
        let audio = self.audio.lock().unwrap();
        (now >= audio.deadline).then(|| estimate(&audio.onsets, &self.taps))
    }
}

pub struct TickAudio {
    position: usize,
    onsets: Vec<Instant>,
    tail: Duration,
    deadline: Instant,
}

impl TickAudio {
    fn new(tail: Duration) -> Self {
        Self {
            position: 0,
            onsets: Vec::with_capacity(TICKS),
            tail,
            deadline: Instant::now() + Duration::from_secs(12) + tail,
        }
    }

    pub(crate) fn playing(&self, now: Instant) -> bool { now < self.deadline }

    fn update_deadline(&mut self) {
        if self.onsets.len() == TICKS {
            self.deadline = self.onsets[TICKS - 1] + self.tail;
        }
    }

    /// Replace the captured packet, including the quiet lead-in and gaps.
    /// A click spanning two packets continues from its next sample.
    pub(crate) fn replace(&mut self, samples: &mut [i16], ingress: Instant, now: Instant) -> bool {
        if now >= self.deadline {
            return false;
        }
        samples.fill(0);
        let frames = samples.len() / WIRE_CHANNELS as usize;
        for tick in 0..TICKS {
            let onset = LEAD_FRAMES + tick * RATE;
            let start = self.position.max(onset);
            let end = (self.position + frames).min(onset + CLICK_FRAMES);
            if start >= end {
                continue;
            }
            if start == onset {
                self.onsets.push(ingress + duration_of(start - self.position));
            }
            for frame in start..end {
                let t = (frame - onset) as f32 / RATE as f32;
                let wave = (std::f32::consts::TAU * 1800.0 * t).cos() * (-900.0 * t).exp();
                let i = (frame - self.position) * WIRE_CHANNELS as usize;
                samples[i..i + WIRE_CHANNELS as usize].fill((10000.0 * wave) as i16);
            }
        }
        self.position += frames;
        self.update_deadline();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(delay: u64) -> (Vec<Instant>, Vec<Instant>) {
        let now = Instant::now();
        let ticks: Vec<_> = (0..TICKS).map(|i| now + Duration::from_secs(i as u64)).collect();
        let taps = ticks
            .iter()
            .enumerate()
            .map(|(i, &t)| t + Duration::from_millis(if i == 0 { delay + 250 } else { delay - 25 }))
            .collect();
        (ticks, taps)
    }
    #[test]
    fn steady_at_short_and_multi_second_delays() {
        for ms in [120, 300, 2100, 2900] {
            let (ticks, taps) = run(ms);
            assert_eq!(estimate(&ticks, &taps), Ok(ms as u32));
        }
    }
    #[test]
    fn jitter_and_a_missed_middle_tick() {
        let (ticks, mut taps) = run(260);
        for (tap, jitter) in taps[1..].iter_mut().zip([22, -35, 12, 0, -12, 5, -8]) {
            *tap = *tap + Duration::from_millis((40 + jitter) as u64) - Duration::from_millis(40);
        }
        taps.remove(1);
        assert_eq!(estimate(&ticks, &taps), Ok(260));
    }
    #[test]
    fn missing_the_first_tick_cannot_claim_an_extra_second() {
        let (ticks, mut taps) = run(120);
        taps.remove(0);
        taps[0] = ticks[1] + Duration::from_millis(370);
        assert_eq!(estimate(&ticks, &taps), Err(NoEstimate::Incomplete));
    }
    #[test]
    fn stray_presses_between_beats_and_too_few_later_ticks() {
        let (ticks, taps) = run(120);
        let mut extra = taps.clone();
        extra.push(ticks[3] + Duration::from_millis(600));
        extra.sort_unstable();
        assert_eq!(estimate(&ticks, &extra), Ok(120));
        assert_eq!(
            estimate(&ticks, &[taps[0], taps[1], taps[4], taps[7]]),
            Err(NoEstimate::Incomplete)
        );
    }
    #[test]
    fn double_presses_count_only_once_per_tick() {
        let (ticks, taps) = run(300);
        let twice: Vec<_> = taps
            .into_iter()
            .flat_map(|t| [t, t + Duration::from_millis(75)])
            .collect();
        assert_eq!(estimate(&ticks, &twice), Ok(300));
        assert!(estimate(&ticks, &twice[..6]).is_err());
    }
    #[test]
    fn random_and_disagreeing_taps_do_not_give_a_number() {
        let (ticks, mut taps) = run(300);
        let random: Vec<_> = [135, 241, 1091, 1448, 2601, 4932, 5321, 5977, 7430]
            .map(|ms| ticks[0] + Duration::from_millis(ms))
            .into();
        assert!(estimate(&ticks, &random).is_err());
        taps[3] += Duration::from_millis(110);
        assert_eq!(estimate(&ticks, &taps), Err(NoEstimate::Uneven));
    }
    #[test]
    fn packet_boundaries_and_tail_restore() {
        let start = Instant::now();
        let mut run = TickAudio::new(Duration::from_secs(3));
        let mut frame = 0;
        while frame < RATE * 8 {
            let mut pcm = [32767; 494];
            assert!(run.replace(&mut pcm, start + duration_of(frame), start + duration_of(frame)));
            for (offset, pair) in pcm.chunks_exact(2).enumerate() {
                let f = frame + offset;
                assert_eq!(pair[0], pair[1]);
                if f < LEAD_FRAMES || (f - LEAD_FRAMES) % RATE >= CLICK_FRAMES {
                    assert_eq!(pair[0], 0);
                } else if (f - LEAD_FRAMES) % RATE == 0 {
                    assert_eq!(pair[0], 10000);
                }
            }
            frame += 247;
        }
        assert_eq!(run.onsets.len(), TICKS);
        for (i, &time) in run.onsets.iter().enumerate() {
            let expected = start + duration_of(LEAD_FRAMES + i * RATE);
            assert!(time.max(expected) - time.min(expected) <= Duration::from_nanos(1));
        }
        let mut pc = [123; 4];
        assert!(!run.replace(&mut pc, run.deadline, run.deadline));
        assert_eq!(pc, [123; 4]);
    }
    #[test]
    fn calibration_tracks_adjustments_and_rejects_changed_connections() {
        let m = Measurement {
            setting: Setting {
                route: Route::Sendspin,
                own_ms: 500,
                floor_ms: 0,
                change_ms: -50,
            },
            ms: 260,
        };
        assert_eq!(m.adjusted(Some(Route::Sendspin), 525, 0, -100), Some(210));
        assert_eq!(m.adjusted(None, 500, 0, 50), Some(360));
        assert_eq!(m.adjusted(Some(Route::Sendspin), 900, 0, -50), None);
        assert_eq!(
            m.adjusted(
                Some(Route::Upnp(crate::stream_profile::StreamProfile::Wav)),
                500,
                0,
                -50
            ),
            None
        );
    }
}
