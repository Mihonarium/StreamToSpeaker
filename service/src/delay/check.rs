//! Listening check on the live PCM stream. All input times are on the PC's monotonic clock.
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::audio_loop::duration_of;
use crate::model::situation::WayChoice;
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};
use serde::{Deserialize, Serialize};

pub const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// One 60 Hz refresh, estimated for frame presentation and scan-out.
pub const PICTURE_LAG: Duration = Duration::from_millis(17);
pub const IDLE_LIMIT: Duration = Duration::from_secs(3 * 60);
const MARK_LIGHT: Duration = Duration::from_millis(80);
const SHORT_RANGE_MS: u32 = 3000;
const LONG_RANGE_MS: u32 = 7000;
const MAX_BASE_CHANGE_MS: u32 = 150;
const RATE: usize = WIRE_SAMPLE_RATE as usize;
const LEAD_FRAMES: usize = RATE * 3 / 4;
const CLICK_FRAMES: usize = RATE * 8 / 1000;

pub(crate) struct Ball {
    /// -1 and 1 are the ends of the lane; zero is the mark.
    pub x: f32,
    /// Zero-based tick whose crossing is still visible.
    pub crossing: Option<u64>,
}

/// Constant speed between turns. Before the first approach the ball waits
/// at the left end, so a long delay never shows crossings for unheard ticks.
pub(crate) fn ball(
    now: Instant,
    first: Instant,
    interval: Duration,
    delay: Duration,
    lag: Duration,
) -> Ball {
    let visible = now + lag;
    let heard = first + delay;
    let elapsed = visible.saturating_duration_since(heard);
    let seconds = elapsed.as_secs_f64() - heard.saturating_duration_since(visible).as_secs_f64();
    let beats = (seconds / interval.as_secs_f64()).max(-0.5);
    let phase = (beats + 0.5).rem_euclid(2.0);
    let crossing = (visible >= heard
        && elapsed.as_nanos() % interval.as_nanos() < MARK_LIGHT.as_nanos())
    .then(|| (elapsed.as_nanos() / interval.as_nanos()) as u64);
    Ball {
        x: (1.0 - 2.0 * (phase - 1.0).abs()) as f32,
        crossing,
    }
}

fn high_tick(tick: u64, period: u32) -> bool {
    tick % u64::from(period) == u64::from(period - 1)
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
        Some(
            (i64::from(self.ms) + i64::from(change) - i64::from(at.change_ms))
                .clamp(0, u32::MAX.into()) as u32,
        )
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
    delay_ms: u32,
    pub max_ms: u32,
    pub period: u32,
}

impl Check {
    pub fn new(
        id: String,
        connection: u64,
        way: WayChoice,
        setting: Setting,
        shown_ms: u32,
    ) -> Self {
        let delay_ms = hundredth(shown_ms);
        let usual_max = match (setting.route, way) {
            (Route::Upnp(_), _) | (Route::AirPlay(_), WayChoice::AirPlayShort) => SHORT_RANGE_MS,
            _ => LONG_RANGE_MS,
        };
        // Include even an unusually large receiver report or previous result.
        let max_ms = usual_max.max(delay_ms);
        let period = (max_ms / TICK_INTERVAL.as_millis() as u32 + 1)
            .next_power_of_two()
            .max(4);
        Self {
            id,
            connection,
            way,
            setting,
            delay_ms,
            max_ms,
            period,
            audio: Arc::new(Mutex::new(TickAudio::new(period, Instant::now()))),
        }
    }

    pub fn delay_ms(&self) -> u32 {
        self.delay_ms
    }

    pub fn set_delay(&mut self, ms: u32, now: Instant) {
        let ms = hundredth(ms.min(self.max_ms));
        if ms != self.delay_ms {
            let mut audio = self.audio.lock().unwrap();
            if audio.playing(now) {
                self.delay_ms = ms;
                audio.deadline = now + IDLE_LIMIT;
            }
        }
    }

    pub(crate) fn high(&self, crossing: Option<u64>) -> bool {
        crossing.is_some_and(|i| high_tick(i, self.period))
    }
}

fn hundredth(ms: u32) -> u32 {
    ms.saturating_add(5) / 10 * 10
}

pub struct TickAudio {
    lead_left: usize,
    first: Option<Instant>,
    next_tick: u32,
    /// Sample within the previous tick if it straddled a packet boundary.
    tail: Option<usize>,
    period: u32,
    deadline: Instant,
}

impl TickAudio {
    fn new(period: u32, now: Instant) -> Self {
        Self {
            lead_left: LEAD_FRAMES,
            first: None,
            next_tick: 0,
            tail: None,
            period,
            deadline: now + IDLE_LIMIT,
        }
    }

    pub(crate) fn playing(&self, now: Instant) -> bool {
        now < self.deadline
    }

    pub(crate) fn first_tick(&self) -> Option<Instant> {
        self.first
    }

    /// Keep the original quiet lead-in. Date the first tick at its exact
    /// sample within its packet, then schedule each subsequent tick against
    /// that clock so capture-rate drift cannot accumulate against the picture.
    pub(crate) fn replace(&mut self, samples: &mut [i16], ingress: Instant, now: Instant) -> bool {
        if !self.playing(now) {
            return false;
        }
        samples.fill(0);
        let channels = WIRE_CHANNELS as usize;
        let frames = samples.len() / channels;
        let first = match self.first {
            Some(at) => at,
            None if self.lead_left >= frames => {
                self.lead_left -= frames;
                return true;
            }
            None => *self.first.insert(ingress + duration_of(self.lead_left)),
        };
        if let Some(offset) = self.tail.take() {
            self.tail = self.click(samples, self.next_tick - 1, offset);
        }
        // If capture was interrupted, resume on the same beat and accent.
        let age = ingress.saturating_duration_since(first);
        let beat = (age.as_nanos() / TICK_INTERVAL.as_nanos()) as u32;
        self.next_tick = self.next_tick.max(beat);
        loop {
            let at = first + TICK_INTERVAL * self.next_tick;
            let frame = (at.saturating_duration_since(ingress).as_secs_f64() * RATE as f64).round()
                as usize;
            if frame >= frames {
                break;
            }
            if ingress.saturating_duration_since(at) < duration_of(CLICK_FRAMES) {
                self.tail = self.click(&mut samples[frame * channels..], self.next_tick, 0);
            }
            self.next_tick += 1;
        }
        true
    }

    fn click(&self, samples: &mut [i16], tick: u32, offset: usize) -> Option<usize> {
        let pitch = if high_tick(tick.into(), self.period) {
            2400.0
        } else {
            1200.0
        };
        let frames = (samples.len() / WIRE_CHANNELS as usize).min(CLICK_FRAMES - offset);
        for (i, frame) in samples
            .chunks_exact_mut(WIRE_CHANNELS as usize)
            .take(frames)
            .enumerate()
        {
            let t = (offset + i) as f32 / RATE as f32;
            let wave = (std::f32::consts::TAU * pitch * t).cos() * (-900.0 * t).exp();
            frame.fill((10000.0 * wave) as i16);
        }
        (offset + frames < CLICK_FRAMES).then_some(offset + frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ball_crosses_once_per_tick_at_full_speed_and_the_delay_shifts_every_crossing() {
        let first = Instant::now();
        let ms = Duration::from_millis;
        for lag in [Duration::ZERO, PICTURE_LAG] {
            for delay in [ms(0), ms(260), ms(2900), ms(7000)] {
                for tick in 0..16 {
                    let at = first + TICK_INTERVAL * tick + delay - lag;
                    let frame = |offset| ball(at + offset, first, TICK_INTERVAL, delay, lag);
                    assert_eq!(frame(ms(0)).x, 0.0);
                    assert_eq!(frame(ms(0)).crossing, Some(tick.into()));
                    let sign = if tick % 2 == 0 { 1.0 } else { -1.0 };
                    for dt in [1, 10, 250, 500, 750, 990, 999] {
                        let expected = sign * (dt.min(1000 - dt) as f32 / 500.0);
                        assert!((frame(ms(dt)).x - expected).abs() < 0.00001);
                    }
                    let moved = ball(at + ms(100), first, TICK_INTERVAL, delay + ms(100), lag);
                    assert_eq!(moved.x, 0.0);
                    assert_eq!(moved.crossing, Some(tick.into()));
                    assert_ne!(frame(ms(100)).x, 0.0);
                }
            }
        }
        let lead = ball(first, first, TICK_INTERVAL, ms(2000), PICTURE_LAG);
        assert_eq!((lead.x, lead.crossing), (-1.0, None));
    }

    #[test]
    fn the_accent_period_exceeds_each_ways_entire_control_range() {
        use crate::airplay::record::AirPlayWay;
        use WayChoice::*;
        for (route, way, shown, max, period) in [
            (
                Route::Upnp(crate::stream_profile::StreamProfile::Wav),
                Native,
                200,
                3000,
                4,
            ),
            (
                Route::AirPlay(AirPlayWay::AIRPLAY1),
                AirPlayShort,
                135,
                3000,
                4,
            ),
            (
                Route::AirPlay(AirPlayWay::AIRPLAY2_REALTIME),
                AirPlayShort,
                2000,
                3000,
                4,
            ),
            (
                Route::AirPlay(AirPlayWay::AIRPLAY2_BUFFERED),
                AirPlaySteady,
                2000,
                7000,
                8,
            ),
            (
                Route::MusicAssistant("127.0.0.1".parse().unwrap()),
                Native,
                0,
                7000,
                8,
            ),
            (Route::Sendspin, Native, 500, 7000, 8),
            (Route::Sendspin, Native, 8100, 8100, 16),
        ] {
            let setting = Setting {
                route,
                own_ms: shown,
                floor_ms: 0,
                change_ms: 0,
            };
            let run = Check::new(String::new(), 1, way, setting, shown);
            assert_eq!((run.max_ms, run.period), (max, period));
            assert!(TICK_INTERVAL * period > Duration::from_millis(max.into()));
            let first = Instant::now();
            let delay = Duration::from_millis(run.delay_ms().into());
            for i in 0..2 * period {
                let at = first + TICK_INTERVAL * i + delay - PICTURE_LAG;
                let lit = |t| run.high(ball(t, first, TICK_INTERVAL, delay, PICTURE_LAG).crossing);
                assert_eq!(lit(at), (i + 1) % period == 0);
                assert!(!lit(at - Duration::from_millis(1)));
                assert!(!lit(at + MARK_LIGHT));
            }
        }
    }

    #[test]
    fn accent_pitch_and_packet_timestamps_keep_matching_after_the_eighth_tick() {
        let start = Instant::now();
        for period in [4, 8] {
            let mut audio = TickAudio::new(period, start);
            let mut frame = 0;
            let mut onsets = 0;
            while frame < RATE * 18 {
                // The click can span three of these packets.
                let mut samples = [32767; 2 * 163];
                let ingress = start + duration_of(frame);
                assert!(audio.replace(&mut samples, ingress, ingress + Duration::from_millis(11)));
                for (i, pair) in samples.chunks_exact(2).enumerate() {
                    let pos = frame + i;
                    assert_eq!(pair[0], pair[1]);
                    let expected = if pos >= LEAD_FRAMES
                        && (pos - LEAD_FRAMES) % RATE < CLICK_FRAMES
                    {
                        let tick = (pos - LEAD_FRAMES) / RATE;
                        let offset = (pos - LEAD_FRAMES) % RATE;
                        if offset == 0 {
                            onsets += 1;
                        }
                        let hz = if (tick + 1) % period as usize == 0 {
                            2400.0
                        } else {
                            1200.0
                        };
                        let t = offset as f32 / RATE as f32;
                        (10000.0 * ((std::f32::consts::TAU * hz * t).cos() * (-900.0 * t).exp()))
                            as i16
                    } else {
                        0
                    };
                    assert_eq!(pair[0], expected, "tick sample at frame {pos}");
                }
                frame += samples.len() / 2;
            }
            assert_eq!(onsets, 18);
            let first = audio.first_tick().unwrap();
            let expected = start + duration_of(LEAD_FRAMES);
            assert!(first.max(expected) - first.min(expected) <= Duration::from_nanos(1));
        }
    }

    #[test]
    fn only_a_change_extends_the_idle_limit_and_expiry_restores_the_next_packet() {
        let setting = Setting {
            route: Route::Sendspin,
            own_ms: 500,
            floor_ms: 0,
            change_ms: 0,
        };
        let mut run = Check::new(String::new(), 1, WayChoice::Native, setting, 500);
        let original_end = run.audio.lock().unwrap().deadline;
        let changed = original_end - Duration::from_secs(1);
        run.set_delay(510, changed);
        run.set_delay(510, original_end);
        let end = changed + IDLE_LIMIT;
        let mut audio = run.audio.lock().unwrap();
        assert_eq!(audio.deadline, end);
        assert!(audio.playing(original_end));
        let mut pc = [123; 4];
        assert!(!audio.replace(&mut pc, end, end));
        assert_eq!(pc, [123; 4]);
        drop(audio);
        run.set_delay(520, end);
        assert_eq!(run.delay_ms(), 510);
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
