//! Transport observations belong to a receiver. A fresh RTP session starts
//! fresh counters but uses the preceding session to choose its redundancy.
use super::timing::ResendStats;
use std::collections::HashMap;
use std::sync::{atomic::Ordering, Arc, Mutex};

/// Disable to send each original just once, even on a lossy short session.
pub const REDUNDANT_MEDIA: bool = true;
/// bassbeef limits extra traffic to leads strictly below a quarter second.
const COPY_BELOW_MS: u32 = 250;
/// Requested packets per thousand originals that justify one or two copies.
/// saundo reports the range of copies, but does not publish these thresholds.
const COPY_THRESHOLDS_PER_MILLE: [u64; 2] = [1, 30];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LossCounts {
    pub originals: u64,
    pub sounding: u64,
    pub requests: u64,
    pub requested: u64,
    pub expired: u64,
}

impl LossCounts {
    fn copies(self, lead_ms: u32) -> usize {
        if !REDUNDANT_MEDIA || lead_ms >= COPY_BELOW_MS || self.originals == 0 {
            return 0;
        }
        COPY_THRESHOLDS_PER_MILLE
            .iter()
            .filter(|&&rate| {
                u128::from(self.requested) * 1000 >= u128::from(self.originals) * u128::from(rate)
            })
            .count()
    }

    pub fn plus(self, b: Self) -> Self {
        Self {
            sounding: self.sounding + b.sounding,
            originals: self.originals + b.originals,
            requests: self.requests + b.requests,
            requested: self.requested + b.requested,
            expired: self.expired + b.expired,
        }
    }
}

impl ResendStats {
    pub fn loss(&self) -> LossCounts {
        LossCounts {
            sounding: self.sounding.load(Ordering::Relaxed),
            originals: self.originals.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            requested: self.requested.load(Ordering::Relaxed),
            expired: self.expired.load(Ordering::Relaxed),
        }
    }
}

/// Only the two counts needed to choose redundancy survive a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResendRatio {
    pub requested: u64,
    pub originals: u64,
}

#[derive(Default, Clone)]
pub struct LossHistory(Arc<Mutex<HashMap<String, LastSession>>>);

struct LastSession {
    current: Arc<ResendStats>,
    preceding: LossCounts,
    saved: Option<ResendRatio>,
}

impl LossHistory {
    pub fn restored(config: &crate::user_config::UserConfig) -> Self {
        let mut history = HashMap::new();
        for (id, speaker) in &config.speaker_settings {
            if let Some(ratio) = speaker.airplay_resend_ratio {
                history.insert(
                    id.clone(),
                    LastSession {
                        current: Arc::default(),
                        saved: Some(ratio),
                        preceding: LossCounts {
                            originals: ratio.originals,
                            requested: ratio.requested,
                            ..Default::default()
                        },
                    },
                );
            }
        }
        Self(Arc::new(Mutex::new(history)))
    }

    /// Failed handshakes and a session without media leave its earlier
    /// observation intact. Each physical member of a pair has its own id.
    pub fn save_into(&self, config: &mut crate::user_config::UserConfig) -> bool {
        let mut changed = false;
        for (id, session) in self.0.lock().unwrap().iter_mut() {
            let counts = session.current.loss();
            let counts = if counts.originals == 0 {
                session.preceding
            } else {
                counts
            };
            if counts.originals == 0 || super::discovery::is_instance_id(id) {
                continue;
            }
            // A clean session needs no disk entry; it also clears a lossy one.
            let ratio = (counts.requested != 0).then_some(ResendRatio {
                requested: counts.requested,
                originals: counts.originals,
            });
            if session.saved != ratio {
                session.saved = ratio;
                config
                    .speaker_settings
                    .entry(id.clone())
                    .or_default()
                    .airplay_resend_ratio = ratio;
                if config.speaker_settings[id].is_default() {
                    config.speaker_settings.remove(id);
                }
                changed = true;
            }
        }
        changed
    }

    pub fn start(&self, id: String, lead_ms: u32) -> MediaTraffic {
        let mut history = self.0.lock().unwrap();
        let preceding = history.get(&id).map_or_else(LossCounts::default, |last| {
            let counts = last.current.loss();
            if counts.originals == 0 {
                last.preceding
            } else {
                counts
            }
        });
        let copies = preceding.copies(lead_ms);
        let saved = history.get(&id).and_then(|last| last.saved);
        let stats = Arc::new(ResendStats::default());
        history.insert(
            id,
            LastSession {
                current: stats.clone(),
                saved,
                preceding,
            },
        );
        MediaTraffic { stats, copies }
    }
}

#[derive(Default, Clone)]
pub struct MediaTraffic {
    pub stats: Arc<ResendStats>,
    copies: usize,
}

impl MediaTraffic {
    /// Same datagram, including marker, ciphertext and nonce. Only originals
    /// enter the ratio and the resend history. One successful send suffices.
    pub fn send<T>(
        &self,
        sounding: bool,
        mut send: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let mut result = send();
        for _ in 0..self.copies {
            let copy = send();
            if result.is_err() {
                result = copy;
            }
        }
        if result.is_ok() {
            self.stats.originals.fetch_add(1, Ordering::Relaxed);
            if sounding {
                self.stats.sounding.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_restarted_sender_uses_only_that_receivers_last_completed_ratio() {
        let id = "airplay:123456789ABC";
        let memory = LossHistory::default();
        let first = memory.start(id.into(), 200);
        first.stats.originals.store(500, Ordering::Relaxed);
        first.stats.requested.store(15, Ordering::Relaxed);
        let mut config = crate::user_config::UserConfig::default();
        assert!(memory.save_into(&mut config));
        let disk = serde_json::to_vec(&config).unwrap();
        let restored = LossHistory::restored(&serde_json::from_slice(&disk).unwrap());
        let _aborted_setup = restored.start(id.into(), 200);
        let retry = restored.start(id.into(), 200);
        assert_eq!(retry.copies, 2);
        assert_eq!(restored.start("airplay:other".into(), 200).copies, 0);
        retry.send(true, || Ok(())).unwrap();
        assert!(restored.save_into(&mut config));
        assert!(!config.speaker_settings.contains_key(id));
        assert!(!restored.save_into(&mut config));
    }

    #[test]
    fn only_the_lossy_receivers_next_short_stream_repeats_its_datagrams() {
        let memory = LossHistory::default();
        for (requested, delay, expected) in [(0, 125, 1), (1, 249, 2), (30, 125, 3), (30, 250, 1)] {
            let old = memory.start("left".into(), 200);
            old.stats.originals.store(1000, Ordering::Relaxed);
            old.stats.requested.store(requested, Ordering::Relaxed);
            let link = memory.start("left".into(), delay);
            let packet = [0x80, 0xe0, 0xff, 0xff, 0xa7, 0x01];
            let mut heard = Vec::new();
            link.send(true, || {
                heard.push(packet);
                Ok(())
            })
            .unwrap();
            assert_eq!(heard, vec![packet; expected]);
            assert!(link
                .send(true, || Err::<(), _>(std::io::Error::other(
                    "socket refused"
                )))
                .is_err());
            assert_eq!(link.stats.loss().originals, 1);
            assert_eq!(link.stats.loss().sounding, 1);
            assert_eq!(memory.start("right".into(), delay).copies, 0);
        }
    }
}
