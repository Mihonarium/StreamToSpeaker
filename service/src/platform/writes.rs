//! A write to Windows' audio settings that waits its turn on the audio
//! worker: when it counts as done, and what becomes of one whose caller
//! stopped waiting.
//!
//! A write is done when its result is known. The caller waits for that
//! only so long. A write the worker hasn't started by then is cancelled
//! and never runs. One that is already inside Windows can't be stopped:
//! when it comes back, whatever the app asked of the same setting since
//! (and gave up on behind it) is written, so that Windows ends with what
//! was asked last and not with the older write that came late.
//!
//! Nothing here calls Windows: the worker hands in what does.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{PcOutputId, Role};

/// One of Windows' audio settings and the value asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// The default output of a role.
    Default(Role, PcOutputId),
    /// An output's level, 0–100.
    Level(PcOutputId, u8),
    /// Whether an output is muted.
    Mute(PcOutputId, bool),
    /// The app's own output, switched on again.
    TurnOn,
}

/// The setting a change is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Setting {
    Default(Role),
    Level(PcOutputId),
    Mute(PcOutputId),
    TurnOn,
}

impl Change {
    fn setting(&self) -> Setting {
        match self {
            Change::Default(role, _) => Setting::Default(*role),
            Change::Level(output, _) => Setting::Level(output.clone()),
            Change::Mute(output, _) => Setting::Mute(output.clone()),
            Change::TurnOn => Setting::TurnOn,
        }
    }
}

/// `output` as the default of each of `roles`.
pub(crate) fn defaults(output: &PcOutputId, roles: &[Role]) -> Vec<Change> {
    roles.iter().map(|&role| Change::Default(role, output.clone())).collect()
}

/// An output's level, its mute, or both: only what is given is written, so
/// what isn't keeps the value Windows has now.
pub(crate) fn volume(output: &PcOutputId, level: Option<u8>, muted: Option<bool>) -> Vec<Change> {
    let level = level.map(|level| Change::Level(output.clone(), level));
    let muted = muted.map(|muted| Change::Mute(output.clone(), muted));
    level.into_iter().chain(muted).collect()
}

/// One call into Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Defaults(PcOutputId, Vec<Role>),
    Volume(PcOutputId, Option<u8>, Option<bool>),
    TurnOn,
}

/// The calls that make `changes`, in their order: an output's roles go to
/// Windows together, and so do an output's level and mute.
pub(crate) fn calls(changes: &[Change]) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    for change in changes {
        let joined = match (calls.last_mut(), change) {
            (Some(Call::Defaults(to, roles)), Change::Default(role, output)) if *to == *output => {
                if !roles.contains(role) {
                    roles.push(*role);
                }
                true
            }
            (Some(Call::Volume(of, level, _)), Change::Level(output, value)) if *of == *output => {
                *level = Some(*value);
                true
            }
            (Some(Call::Volume(of, _, muted)), Change::Mute(output, value)) if *of == *output => {
                *muted = Some(*value);
                true
            }
            _ => false,
        };
        if !joined {
            calls.push(match change {
                Change::Default(role, output) => Call::Defaults(output.clone(), vec![*role]),
                Change::Level(output, value) => Call::Volume(output.clone(), Some(*value), None),
                Change::Mute(output, value) => Call::Volume(output.clone(), None, Some(*value)),
                Change::TurnOn => Call::TurnOn,
            });
        }
    }
    calls
}

/// Where a write is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    /// In the queue; its caller waits.
    Waiting,
    /// Inside Windows; its caller waits.
    Running,
    /// Its caller stopped waiting before the worker reached it: it never
    /// runs.
    Cancelled,
    /// Its caller stopped waiting while Windows had it: its result comes
    /// late.
    Late,
    /// Its result is known.
    Done,
}

struct State {
    turn: Turn,
    /// The result, until the caller takes it.
    result: Option<Result<(), String>>,
}

/// A write on its way to the worker and back.
pub(crate) struct Write {
    state: Mutex<State>,
    known: Condvar,
    changes: Vec<Change>,
    /// Its place among everything asked.
    order: u64,
}

/// What the caller of a write learns.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// What Windows answered.
    Known(Result<(), String>),
    /// No answer in time, and Windows never got the write: it won't run.
    Cancelled,
    /// No answer in time while Windows has the write: it can't be stopped.
    StillInWindows,
}

impl Write {
    /// The caller waits for the result, `limit` at most. A write that
    /// hasn't started by then is cancelled here.
    pub(crate) fn wait(&self, limit: Duration) -> Outcome {
        let deadline = Instant::now() + limit;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(result) = state.result.take() {
                return Outcome::Known(result);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self.known.wait_timeout(state, left).unwrap().0;
        }
        match state.turn {
            Turn::Waiting | Turn::Cancelled => {
                state.turn = Turn::Cancelled;
                Outcome::Cancelled
            }
            Turn::Running | Turn::Late | Turn::Done => {
                if state.turn == Turn::Running {
                    state.turn = Turn::Late;
                }
                Outcome::StillInWindows
            }
        }
    }

    /// The worker reached the write: whether to run it. One whose caller
    /// stopped waiting doesn't run.
    fn start(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.turn != Turn::Waiting {
            return false;
        }
        state.turn = Turn::Running;
        true
    }

    /// Windows answered. The result goes to the caller that still waits
    /// (`None`), or comes back to the worker when the caller has stopped
    /// waiting: it came late.
    fn finish(&self, result: Result<(), String>) -> Option<Result<(), String>> {
        let mut state = self.state.lock().unwrap();
        let late = state.turn == Turn::Late;
        state.turn = Turn::Done;
        if late {
            return Some(result);
        }
        state.result = Some(result);
        self.known.notify_all();
        None
    }

    fn cancelled(&self) -> bool {
        self.state.lock().unwrap().turn == Turn::Cancelled
    }
}

/// What the app asked of Windows' audio settings, in order: the last ask
/// for each setting.
#[derive(Default)]
pub(crate) struct Asked {
    count: u64,
    last: HashMap<Setting, Arc<Write>>,
}

impl Asked {
    /// A new write of `changes`: the last ask for each setting it names.
    pub(crate) fn ask(&mut self, changes: Vec<Change>) -> Arc<Write> {
        self.count += 1;
        let state = Mutex::new(State { turn: Turn::Waiting, result: None });
        let write = Arc::new(Write { state, known: Condvar::new(), changes, order: self.count });
        for change in &write.changes {
            self.last.insert(change.setting(), write.clone());
        }
        write
    }

    /// `late` changed Windows after its caller had stopped waiting. What
    /// to write now so that Windows ends with what the app asked last: for
    /// each setting of the late write, the value of a later ask that was
    /// cancelled behind it (that one never ran, and nothing else writes
    /// it). Nothing for a setting the late write was the last to ask for,
    /// or whose last ask still waits its turn and runs by itself.
    fn after_late(&self, late: &Write) -> Vec<Change> {
        let mut again = Vec::new();
        for change in &late.changes {
            let setting = change.setting();
            let Some(last) = self.last.get(&setting) else { continue };
            if last.order <= late.order || !last.cancelled() {
                continue;
            }
            for newer in last.changes.iter().filter(|c| c.setting() == setting) {
                if newer != change && !again.contains(newer) {
                    again.push(newer.clone());
                }
            }
        }
        again
    }
}

/// What the worker does in Windows for a write.
pub(crate) trait Carrier {
    /// Make the changes in Windows.
    fn write(&mut self, changes: &[Change]) -> Result<(), String>;
    /// Read Windows' state again, so that the caller reads back what
    /// Windows has after the write.
    fn look(&mut self);
}

/// The worker's turn for one write: run it unless its caller gave up,
/// let the caller know, and reconcile it if it came late.
pub(crate) fn carry_out(write: &Write, asked: &Mutex<Asked>, windows: &mut impl Carrier) {
    if !write.start() {
        log::info!("a change of Windows' audio settings wasn't made: the app had stopped waiting for it ({:?})", write.changes);
        return;
    }
    let result = windows.write(&write.changes);
    windows.look();
    let Some(late) = write.finish(result) else { return };
    log::info!(
        "Windows finished a change of its audio settings after the app had stopped waiting for it ({:?}): {late:?}",
        write.changes
    );
    if late.is_err() {
        // It changed nothing: there is nothing to put right.
        return;
    }
    let again = asked.lock().unwrap().after_late(write);
    if again.is_empty() {
        return;
    }
    log::info!("writing what the app asked for since: {again:?}");
    if let Err(e) = windows.write(&again) {
        log::warn!("what the app asked for since couldn't be written: {e}");
    }
    windows.look();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::{bounded, unbounded, Receiver, Sender};

    /// Gives up at once: the tests decide where the write is by then.
    const NO_LONGER: Duration = Duration::ZERO;
    const LONG: Duration = Duration::from_secs(20);

    fn out(name: &str) -> PcOutputId {
        PcOutputId::new(name)
    }

    /// Windows, for these tests: every write in the order it was made. A
    /// write of `slow` stays inside "Windows" until it is let go.
    #[derive(Default)]
    struct Windows {
        written: Vec<Change>,
        looks: usize,
        slow: Option<(Change, Sender<()>, Receiver<()>)>,
        refuse: bool,
    }

    impl Windows {
        /// What a setting is now.
        fn now(&self, like: &Change) -> Option<Change> {
            self.written.iter().rev().find(|c| c.setting() == like.setting()).cloned()
        }
    }

    impl Carrier for Windows {
        fn write(&mut self, changes: &[Change]) -> Result<(), String> {
            if let Some((_, inside, let_go)) = self.slow.take_if(|slow| changes.contains(&slow.0)) {
                inside.send(()).unwrap();
                let_go.recv().unwrap();
            }
            if self.refuse {
                return Err("Windows refused".into());
            }
            self.written.extend(changes.iter().cloned());
            Ok(())
        }
        fn look(&mut self) {
            self.looks += 1;
        }
    }

    /// A worker like the real one: one write at a time, in the order asked.
    struct Rig {
        asked: Arc<Mutex<Asked>>,
        jobs: Sender<Arc<Write>>,
        worker: std::thread::JoinHandle<Windows>,
    }

    impl Rig {
        fn start(windows: Windows) -> Rig {
            let asked = Arc::new(Mutex::new(Asked::default()));
            let (jobs, queue) = unbounded::<Arc<Write>>();
            let ledger = asked.clone();
            let worker = std::thread::spawn(move || {
                let mut windows = windows;
                for write in queue {
                    carry_out(&write, &ledger, &mut windows);
                }
                windows
            });
            Rig { asked, jobs, worker }
        }

        /// Ask, as the platform's callers do before they wait.
        fn ask(&self, changes: &[Change]) -> Arc<Write> {
            let write = self.asked.lock().unwrap().ask(changes.to_vec());
            self.jobs.send(write.clone()).unwrap();
            write
        }

        /// What Windows got, once the worker has been through its queue.
        fn end(self) -> Windows {
            drop(self.jobs);
            self.worker.join().unwrap()
        }
    }

    /// A worker whose Windows keeps the write of `change` until `let_go`
    /// is used; `inside` tells when the worker is in it.
    fn slow(change: &Change) -> (Rig, Receiver<()>, Sender<()>) {
        slow_windows(change, false)
    }

    fn slow_windows(change: &Change, refuse: bool) -> (Rig, Receiver<()>, Sender<()>) {
        let (inside_tx, inside) = bounded(1);
        let (let_go, let_go_rx) = bounded(1);
        let windows = Windows { slow: Some((change.clone(), inside_tx, let_go_rx)), refuse, ..Default::default() };
        (Rig::start(windows), inside, let_go)
    }

    #[test]
    fn a_write_is_done_when_windows_has_answered_and_not_before() {
        let ours = [Change::Default(Role::Console, out("ours"))];
        let (rig, inside, let_go) = slow(&ours[0]);
        let write = rig.ask(&ours);
        let waiting = write.clone();
        let caller = std::thread::spawn(move || waiting.wait(LONG));
        inside.recv().unwrap();
        // Queued, and even started, is not done: the caller still waits.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!caller.is_finished(), "the write counted as done before Windows answered");
        let_go.send(()).unwrap();
        assert_eq!(caller.join().unwrap(), Outcome::Known(Ok(())));
        let windows = rig.end();
        assert_eq!((windows.written, windows.looks), (ours.to_vec(), 1), "Windows is read again before the caller is told");
    }

    #[test]
    fn a_refusal_is_the_callers_answer() {
        let rig = Rig::start(Windows { refuse: true, ..Default::default() });
        let write = rig.ask(&[Change::Level(out("ours"), 43)]);
        assert_eq!(write.wait(LONG), Outcome::Known(Err("Windows refused".into())));
        assert!(rig.end().written.is_empty());
    }

    /// The rule, for every kind of write: one whose caller gave up before
    /// the worker reached it never runs, however long the worker lives.
    #[test]
    fn a_write_whose_caller_gave_up_in_the_queue_never_runs() {
        let given_up: [Vec<Change>; 5] = [
            defaults(&out("ours"), &[Role::Console, Role::Multimedia]),
            defaults(&out("speakers"), &[Role::Communications]),
            volume(&out("speakers"), Some(8), None),
            volume(&out("ours"), None, Some(true)),
            vec![Change::TurnOn],
        ];
        for changes in given_up {
            // The worker is held up by an earlier write that Windows keeps.
            let earlier = [Change::Level(out("headphones"), 1)];
            let (rig, inside, let_go) = slow(&earlier[0]);
            let first = rig.ask(&earlier);
            inside.recv().unwrap();
            assert_eq!(rig.ask(&changes).wait(NO_LONGER), Outcome::Cancelled, "{changes:?}");
            let_go.send(()).unwrap();
            assert_eq!(first.wait(LONG), Outcome::Known(Ok(())));
            let windows = rig.end();
            assert_eq!(windows.written, earlier, "{changes:?} ran after its caller had given up");
        }
    }

    #[test]
    fn a_late_write_nothing_was_asked_after_stays_and_windows_is_read_again() {
        let ours = defaults(&out("ours"), &[Role::Console, Role::Multimedia]);
        let (rig, inside, let_go) = slow(&ours[0]);
        let write = rig.ask(&ours);
        inside.recv().unwrap();
        assert_eq!(write.wait(NO_LONGER), Outcome::StillInWindows);
        let_go.send(()).unwrap();
        let windows = rig.end();
        assert_eq!(windows.written, ours, "nothing else was asked: nothing else is written");
        assert_eq!(windows.looks, 1, "what Windows has now is read, for the engine to follow");
    }

    /// The rule, for every setting: a write that comes back late doesn't
    /// stand against what the app asked of the same setting since.
    #[test]
    fn a_late_write_gives_way_to_what_was_asked_since() {
        // (the write Windows keeps, the later ask that was given up on behind it)
        let cases: [(Vec<Change>, Vec<Change>); 4] = [
            (defaults(&out("ours"), &[Role::Console, Role::Multimedia]), defaults(&out("speakers"), &[Role::Console, Role::Multimedia])),
            (defaults(&out("ours"), &[Role::Communications]), defaults(&out("headphones"), &[Role::Communications])),
            (volume(&out("ours"), Some(30), None), volume(&out("ours"), Some(40), None)),
            (volume(&out("speakers"), None, Some(false)), volume(&out("speakers"), None, Some(true))),
        ];
        for (kept, since) in cases {
            let (rig, inside, let_go) = slow(&kept[0]);
            let late = rig.ask(&kept);
            inside.recv().unwrap();
            assert_eq!(late.wait(NO_LONGER), Outcome::StillInWindows);
            assert_eq!(rig.ask(&since).wait(NO_LONGER), Outcome::Cancelled);
            let_go.send(()).unwrap();
            let windows = rig.end();
            for last in &since {
                assert_eq!(windows.now(last).as_ref(), Some(last), "{kept:?} came late and stood against {since:?}");
            }
            assert_eq!(windows.looks, 2, "Windows is read again after it is put right");
        }
    }

    #[test]
    fn only_the_settings_asked_about_since_are_written_again() {
        // Both playback roles went to the app's output late; only the
        // ordinary one was asked back since.
        let kept = defaults(&out("ours"), &[Role::Console, Role::Multimedia]);
        let since = defaults(&out("speakers"), &[Role::Console]);
        let (rig, inside, let_go) = slow(&kept[0]);
        let late = rig.ask(&kept);
        inside.recv().unwrap();
        assert_eq!(late.wait(NO_LONGER), Outcome::StillInWindows);
        // Asked twice since, both given up on: the last one counts.
        assert_eq!(rig.ask(&defaults(&out("headphones"), &[Role::Console])).wait(NO_LONGER), Outcome::Cancelled);
        assert_eq!(rig.ask(&since).wait(NO_LONGER), Outcome::Cancelled);
        let_go.send(()).unwrap();
        assert_eq!(rig.end().written, [kept, since].concat());
    }

    #[test]
    fn a_later_ask_that_still_waits_runs_by_itself_once() {
        let kept = volume(&out("ours"), Some(30), None);
        let since = volume(&out("ours"), Some(40), None);
        let (rig, inside, let_go) = slow(&kept[0]);
        let late = rig.ask(&kept);
        inside.recv().unwrap();
        assert_eq!(late.wait(NO_LONGER), Outcome::StillInWindows);
        let waiting = rig.ask(&since);
        let_go.send(()).unwrap();
        assert_eq!(waiting.wait(LONG), Outcome::Known(Ok(())));
        assert_eq!(rig.end().written, [kept, since].concat(), "written once, in its turn");
    }

    #[test]
    fn a_late_refusal_changes_nothing_and_brings_nothing_back() {
        let kept = defaults(&out("ours"), &[Role::Console]);
        let (rig, inside, let_go) = slow_windows(&kept[0], true);
        let late = rig.ask(&kept);
        inside.recv().unwrap();
        assert_eq!(late.wait(NO_LONGER), Outcome::StillInWindows);
        assert_eq!(rig.ask(&defaults(&out("speakers"), &[Role::Console])).wait(NO_LONGER), Outcome::Cancelled);
        let_go.send(()).unwrap();
        assert!(rig.end().written.is_empty(), "a cancelled write ran although the late one changed nothing");
    }

    /// The rule of the PC's slider: a change of the level writes only the
    /// level, a change of mute only the mute.
    #[test]
    fn a_level_and_a_mute_are_written_apart() {
        let speakers = out("speakers");
        assert_eq!(calls(&volume(&speakers, Some(8), None)), [Call::Volume(speakers.clone(), Some(8), None)]);
        assert_eq!(calls(&volume(&speakers, None, Some(true))), [Call::Volume(speakers.clone(), None, Some(true))]);
        assert_eq!(calls(&volume(&speakers, Some(43), Some(true))), [Call::Volume(speakers.clone(), Some(43), Some(true))]);
        assert!(calls(&volume(&speakers, None, None)).is_empty(), "nothing asked, nothing written");
    }

    #[test]
    fn an_outputs_roles_go_to_windows_in_one_call() {
        let (ours, speakers) = (out("ours"), out("speakers"));
        let both = defaults(&ours, &[Role::Console, Role::Multimedia]);
        assert_eq!(calls(&both), [Call::Defaults(ours.clone(), vec![Role::Console, Role::Multimedia])]);
        let mixed = [defaults(&speakers, &[Role::Console]), defaults(&ours, &[Role::Communications]), volume(&ours, Some(5), Some(false)), vec![Change::TurnOn]]
            .concat();
        assert_eq!(calls(&mixed), [
            Call::Defaults(speakers, vec![Role::Console]),
            Call::Defaults(ours.clone(), vec![Role::Communications]),
            Call::Volume(ours, Some(5), Some(false)),
            Call::TurnOn,
        ]);
    }
}
