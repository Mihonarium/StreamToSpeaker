//! A queued output change and the final hand-back meet at the Windows call.
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct OutputEnding {
    deadline: OnceLock<Instant>,
    changing: Mutex<()>,
    returned: OnceLock<()>,
}

impl OutputEnding {
    pub(crate) fn begin(&self) -> Instant {
        *self
            .deadline
            .get_or_init(|| Instant::now() + Duration::from_secs(2))
    }

    #[cfg(any(windows, test))]
    pub(super) fn change(&self, change: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let _changing = self.changing.lock().unwrap();
        if self.deadline.get().is_some() {
            return Err("the app is closing".into());
        }
        change()
    }

    pub(crate) fn finish(&self, return_roles: impl FnOnce()) {
        self.returned.get_or_init(|| {
            let _changing = self.changing.lock().unwrap();
            return_roles();
        });
    }
}

#[cfg(any(windows, test))]
use {
    super::HandbackPlan,
    std::sync::{Arc, RwLock},
};

/// The engine publishes one complete plan at a time. While it replaces the
/// current plan, the previous publication is still available to the session
/// window and the panic hook.
#[cfg(any(windows, test))]
pub(super) struct HandbackPlans {
    current: RwLock<Arc<HandbackPlan>>,
    previous: RwLock<Arc<HandbackPlan>>,
}

#[cfg(any(windows, test))]
impl HandbackPlans {
    pub(super) fn new(plan: HandbackPlan) -> Self {
        let plan = Arc::new(plan);
        Self {
            current: RwLock::new(plan.clone()),
            previous: RwLock::new(plan),
        }
    }

    pub(super) fn publish(&self, plan: HandbackPlan) {
        let next = Arc::new(plan);
        *self.current.write().unwrap() = next.clone();
        *self.previous.write().unwrap() = next;
    }

    pub(super) fn current(&self) -> Arc<HandbackPlan> {
        self.current
            .try_read()
            .map(|plan| plan.clone())
            .unwrap_or_else(|_| self.previous.read().unwrap().clone())
    }

    pub(super) fn try_current(&self) -> Option<Arc<HandbackPlan>> {
        self.current
            .try_read()
            .or_else(|_| self.previous.try_read())
            .ok()
            .map(|plan| plan.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{
        fake::{FakePlatform, HEADPHONES, OURS, SPEAKERS},
        Outputs, PcOutputId, ALL_ROLES,
    };

    #[test]
    fn session_end_during_publication_returns_the_last_complete_plan() {
        let windows = FakePlatform::new();
        windows.choose_in_windows(OURS);
        let mut plan = HandbackPlan::before_driver(&*windows);
        let plans = HandbackPlans::new(plan.clone());
        plan.playback = Some(PcOutputId::new(SPEAKERS));
        plan.calls = Some(PcOutputId::new(HEADPHONES));
        plans.publish(plan.clone());
        let _replacing = plans.current.write().unwrap();
        let snapshot = plans.current();
        assert_eq!(*snapshot, plan);
        snapshot.return_roles(
            || None,
            |role| windows.default_for(role),
            |id, role| windows.set_default(id, &[role]),
        );
        assert_eq!(windows.calls_output(), plan.calls);
        assert_eq!(windows.default_output(), plan.playback);
        let _busy = plans.previous.write().unwrap();
        assert!(plans.try_current().is_none());
    }

    #[test]
    fn handback_waits_for_a_switch_already_inside_windows() {
        use crossbeam_channel::bounded;
        let ending = OutputEnding::default();
        let windows = FakePlatform::new();
        std::thread::scope(|s| {
            let (started, active) = bounded(0);
            let (release, wait) = bounded(0);
            let ending = &ending;
            let windows = &windows;
            s.spawn(move || {
                ending
                    .change(|| {
                        started.send(()).unwrap();
                        wait.recv().unwrap();
                        windows.set_default(&PcOutputId::new(OURS), ALL_ROLES)
                    })
                    .unwrap()
            });
            active.recv().unwrap();
            ending.begin();
            let (done, returned) = bounded(1);
            s.spawn(move || {
                ending.finish(|| windows.choose_in_windows(SPEAKERS));
                done.send(()).unwrap();
            });
            assert!(returned.recv_timeout(Duration::from_millis(50)).is_err());
            release.send(()).unwrap();
            returned.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        assert!(ALL_ROLES
            .iter()
            .all(|&role| windows.default_for(role) == Some(PcOutputId::new(SPEAKERS))));
    }

    #[test]
    fn a_timed_out_queued_switch_cannot_follow_the_final_handback() {
        use crossbeam_channel::bounded;
        let ending = OutputEnding::default();
        let windows = FakePlatform::new();
        let (queued, work) = bounded(1);
        let (reply, result) = bounded(1);
        queued
            .send(|| ending.change(|| windows.set_default(&PcOutputId::new(OURS), ALL_ROLES)))
            .unwrap();
        assert!(result.recv_timeout(Duration::from_millis(2)).is_err());
        ending.begin();
        ending.finish(|| windows.choose_in_windows(SPEAKERS));
        reply.send(work.recv().unwrap()()).unwrap();
        assert!(result.recv().unwrap().is_err());
        assert!(ALL_ROLES
            .iter()
            .all(|&role| windows.default_for(role) == Some(PcOutputId::new(SPEAKERS))));
    }
}
