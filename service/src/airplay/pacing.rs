//! What the realtime senders (AirPlay 1, the general AirPlay 2 realtime
//! stream and the HomePod realtime profile) share about time: how long one
//! packet lasts, how they wait for a packet's slot, how far behind they may
//! fall before they stop sending the late audio, how much audio they keep
//! queued, and the scheduling class their threads ask Windows for.

use std::time::{Duration, Instant};

use crate::airplay::rtp::FRAMES_PER_PACKET;
use crate::pro_audio::ProAudio;
use crate::WIRE_SAMPLE_RATE;

/// Nyx targets three packets before startup. One restores the former
/// single-slot start. An idle source gets silence at the planned slot.
pub const START_CUSHION_PACKETS: u32 = 3;
pub fn startup_cushion() -> Duration { packet_duration() * START_CUSHION_PACKETS }
/// Request a 1 ms multimedia timer period while a media sender runs.
/// None leaves timed capture waits at the system resolution.
pub const MEDIA_TIMER_PERIOD_MS: Option<u32> = Some(1);
/// False uses the ordinary thread sleep for every deadline.
pub const HIGH_RES_MEDIA_TIMER: bool = true;
/// False leaves media sockets at Windows' default QoS classification.
pub const MARK_MEDIA_EF: bool = true;
/// Six-bit expedited forwarding codepoint. MARK_MEDIA_EF disables the request.
pub const MEDIA_DSCP_EF: u32 = 46;
/// Give clock, sync and repair workers MMCSS priority too. False keeps
/// only the existing media-thread priority.
pub const TIMING_THREADS_PRO_AUDIO: bool = true;

pub(crate) fn timing_thread_class(who: &str) -> Option<ProAudio> {
    TIMING_THREADS_PRO_AUDIO.then(|| ProAudio::for_this_thread(who))
}

/// Wall-clock duration of one 352-frame packet (about 7.98 ms).
pub fn packet_duration() -> Duration {
    Duration::from_nanos(FRAMES_PER_PACKET as u64 * 1_000_000_000 / WIRE_SAMPLE_RATE as u64)
}

// ---------------------------------------------------------------------------
// Waiting for a slot
// ---------------------------------------------------------------------------

/// The longest one sleep, or one wait for audio, lasts while a sender waits
/// for a packet's slot; after each the sender reads the clock again.
pub const WAIT_SLICE: Duration = Duration::from_millis(2);

/// Whether the AirPlay 1 sender and the general AirPlay 2 realtime sender
/// wait for a packet's slot in [`WAIT_SLICE`] steps, as the HomePod realtime
/// profile always has, so no sleep or wait for audio runs longer than that
/// before the clock is read again. Going back (false): one sleep for the
/// whole gap to the slot, and waits for audio of up to
/// [`UNSLICED_AUDIO_WAIT`], as before.
pub const SLICED_WAITS: bool = true;

/// The longest wait for audio without [`SLICED_WAITS`].
const UNSLICED_AUDIO_WAIT: Duration = Duration::from_millis(50);

/// The longest single sleep of the AirPlay 1 and general AirPlay 2 senders
/// before a slot (see [`SLICED_WAITS`]).
fn sender_slice() -> Duration {
    if SLICED_WAITS {
        WAIT_SLICE
    } else {
        Duration::MAX
    }
}

/// Sleep until `deadline`, as the AirPlay 1 and general AirPlay 2 senders
/// do before each packet (see [`SLICED_WAITS`]).
pub fn sleep_until(deadline: Instant) {
    sleep_until_in_slices(deadline, sender_slice());
}

/// Sleep until `deadline`, no single sleep longer than `slice`.
pub fn sleep_until_in_slices(deadline: Instant, slice: Duration) {
    #[cfg(windows)]
    use super::windows_media::sleep;
    #[cfg(not(windows))]
    use std::thread::sleep;
    sleep_until_with(deadline, slice, Instant::now, sleep);
}

/// [`sleep_until_in_slices`] on the clock `now` with the sleep `sleep`.
fn sleep_until_with(deadline: Instant, slice: Duration, mut now: impl FnMut() -> Instant, mut sleep: impl FnMut(Duration)) {
    loop {
        let t = now();
        if t >= deadline {
            return;
        }
        sleep((deadline - t).min(slice));
    }
}

/// How long the AirPlay 1 and general AirPlay 2 senders wait for audio at
/// most when `left` remains before the packet's slot (see
/// [`SLICED_WAITS`]).
pub fn audio_wait(left: Duration) -> Duration {
    left.min(if SLICED_WAITS { WAIT_SLICE } else { UNSLICED_AUDIO_WAIT })
}

// ---------------------------------------------------------------------------
// Falling behind
// ---------------------------------------------------------------------------

/// Whether how far behind its slots a sender may fall before it stops
/// sending the late audio follows the receiver's delay (how long after its
/// slot a packet plays). A packet sent late still plays if it arrives within
/// that delay (and carries the audio that queued for its slot, with
/// [`LATE_SLOTS_CARRY_THEIR_AUDIO`]), so:
///
/// - the HomePod realtime profile skips the late slots only once it is more
///   than half the delay behind ([`skip_after`]), which leaves the other half
///   for the late packets to arrive;
/// - the AirPlay 1 and general AirPlay 2 senders re-glue to the clock (pass
///   over every slot that has gone by and drop the queued audio) once they
///   are the whole delay behind ([`reglue_after`]), when no packet that late
///   can still play.
///
/// Going back (false): a fixed [`FIXED_SKIP_AFTER`] and a fixed
/// [`FIXED_REGLUE_AFTER`] whatever the delay, as before.
pub const LATENESS_FOLLOWS_THE_DELAY: bool = true;

/// The HomePod profile's limit without [`LATENESS_FOLLOWS_THE_DELAY`].
pub const FIXED_SKIP_AFTER: Duration = Duration::from_millis(60);

/// The AirPlay 1 and general AirPlay 2 senders' limit without
/// [`LATENESS_FOLLOWS_THE_DELAY`].
pub const FIXED_REGLUE_AFTER: Duration = Duration::from_secs(1);

/// How far behind the HomePod realtime profile may fall before it skips
/// the late slots, for receivers that play `delay` after a packet's slot.
pub fn skip_after(delay: Duration) -> Duration {
    if LATENESS_FOLLOWS_THE_DELAY {
        delay / 2
    } else {
        FIXED_SKIP_AFTER
    }
}

/// How far behind the AirPlay 1 and general AirPlay 2 senders may fall
/// before they re-glue, for a receiver that plays `delay` after a packet's
/// slot.
pub fn reglue_after(delay: Duration) -> Duration {
    if LATENESS_FOLLOWS_THE_DELAY {
        delay
    } else {
        FIXED_REGLUE_AFTER
    }
}

// ---------------------------------------------------------------------------
// Queued audio
// ---------------------------------------------------------------------------

/// How many packets of queued audio a sender on time may hold before it
/// drops the oldest ([`cap_backlog`]). When a slot's audio arrives a moment
/// after the slot, the slot goes out as silence and that audio plays one
/// packet later from then on; without a cap those packets would add up
/// over a long session. Past the mark the oldest audio is dropped (one
/// brief skip), so together they never add more than about 32 ms.
const BACKLOG_HIGH_WATER_PACKETS: usize = 4;

/// How many packets of queued audio a sender on time keeps when it drops
/// the oldest.
const BACKLOG_KEPT_PACKETS: usize = 2;

/// Whether the cap on queued audio ([`cap_backlog`]) leaves room for the
/// audio of the slots a sender is late for. A sender that was held up (a
/// send that blocked, a thread the system did not run) finds the audio of
/// every slot that went by meanwhile queued; while it is less late than
/// [`skip_after`] or [`reglue_after`] allow, it sends those slots at once,
/// and with this each carries the audio that queued for it, in order, which
/// the receiver plays at the slot's time. Once the sender has caught up
/// the room is gone, and the cap is the one a sender on time has. Going
/// back (false): the cap is the same however late the sender is, as
/// before, so all but the newest two packets of that audio are dropped and
/// the late slots go out as silence.
pub const LATE_SLOTS_CARRY_THEIR_AUDIO: bool = true;

/// Bound the audio a sender holds queued and unsent: `ring` holds it,
/// `per_packet` of its items make one packet, and the sender is `late`
/// behind the slot of the packet it sends next (zero when on time). Drops
/// the oldest audio past the cap and returns how many items it dropped.
pub fn cap_backlog<T>(ring: &mut Vec<T>, per_packet: usize, late: Duration) -> usize {
    let room = if LATE_SLOTS_CARRY_THEIR_AUDIO { later_slots_due(late) } else { 0 };
    // The old single-slot start left no planned capture in the queue.
    // Keep the extra captured slots when trimming jitter or catching up.
    let cushion = START_CUSHION_PACKETS.saturating_sub(1) as usize;
    let items = |packets: usize| per_packet.saturating_mul(packets.saturating_add(room).saturating_add(cushion));
    if ring.len() <= items(BACKLOG_HIGH_WATER_PACKETS) {
        return 0;
    }
    let drop = ring.len() - items(BACKLOG_KEPT_PACKETS);
    ring.drain(..drop);
    drop
}

/// How many slots after the next packet's are due already when the sender
/// is `late` behind that packet's slot.
fn later_slots_due(late: Duration) -> usize {
    usize::try_from(late.as_nanos() / packet_duration().as_nanos()).unwrap_or(usize::MAX)
}

// ---------------------------------------------------------------------------
// Thread class
// ---------------------------------------------------------------------------

/// Whether the realtime sender threads ask Windows for the "Pro Audio"
/// scheduling class, as the audio loop does on the capture side, so that a
/// busy PC holds their packets back less. Windows only; nothing elsewhere.
/// Going back (false): they run at the ordinary priority, as before.
pub const SENDER_THREADS_PRO_AUDIO: bool = true;

/// The calling sender thread's scheduling class, held for as long as the
/// result is kept (see [`SENDER_THREADS_PRO_AUDIO`]). `who` names the
/// thread in the log if Windows refuses.
pub(crate) fn sender_thread_class(who: &str) -> Option<ProAudio> {
    SENDER_THREADS_PRO_AUDIO.then(|| ProAudio::for_this_thread(who))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn startup_allows_three_packets_and_requests_fine_windows_media_scheduling() {
        assert_eq!(startup_cushion(), packet_duration() * 3);
        assert!(timing_thread_class("test timing worker").is_some());
        assert!(sender_thread_class("test media worker").is_some());
        assert_eq!(MEDIA_TIMER_PERIOD_MS, Some(1));
        assert!(HIGH_RES_MEDIA_TIMER && MARK_MEDIA_EF);
        assert_eq!(MEDIA_DSCP_EF, 46);
    }

    /// The AirPlay 1 and general AirPlay 2 senders sleep towards a slot in
    /// steps of at most 2 ms, reading the clock after each: a step the
    /// system ends late (here the second, by 1.5 ms) shortens the ones
    /// after it, and the wait still ends at the slot. A wait for audio is
    /// as short.
    #[test]
    fn a_sender_waits_for_its_slot_in_short_steps() {
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let mut slept = Vec::new();
        let deadline = t0 + Duration::from_micros(7_900);
        sleep_until_with(deadline, sender_slice(), || clock.get(), |d| {
            slept.push(d);
            let late = if slept.len() == 2 { Duration::from_micros(1_500) } else { Duration::ZERO };
            clock.set(clock.get() + d + late);
        });
        let ms = Duration::from_millis;
        assert_eq!(slept, [ms(2), ms(2), ms(2), Duration::from_micros(400)]);
        assert_eq!(clock.get(), deadline);
        assert_eq!(audio_wait(ms(7)), ms(2));
        assert_eq!(audio_wait(Duration::from_micros(300)), Duration::from_micros(300));
    }

    /// The HomePod profile skips late slots past half the delay, the other
    /// senders re-glue past the whole of it: at a 2 s delay the profile
    /// sends slots up to a second late (it skipped them past 60 ms), and a
    /// 300 ms delay re-glues past 300 ms (it waited for 1 s). What those
    /// late slots carry: the next test, and each sender's own test of a
    /// stall.
    #[test]
    fn how_late_a_sender_may_fall_follows_the_delay() {
        let ms = Duration::from_millis;
        assert_eq!(skip_after(ms(2000)), ms(1000));
        assert_eq!(skip_after(ms(200)), ms(100));
        assert_eq!(reglue_after(ms(300)), ms(300));
        assert_eq!(reglue_after(ms(2000)), ms(2000));
    }

    /// The cap on queued audio leaves room for the slots a sender is late
    /// for and the two future slots captured at startup. Jitter may use the
    /// same four packets above that cushion as before.
    #[test]
    fn queued_audio_stays_for_the_late_slots() {
        let ms = Duration::from_millis;
        let queued = |packets: u16| (0..packets * 10).collect::<Vec<u16>>(); // 10 items a packet
        let mut ring = queued(31);
        assert_eq!(cap_backlog(&mut ring, 10, ms(200)), 0);
        assert_eq!(ring, queued(31));
        let mut ring = queued(32);
        assert_eq!(cap_backlog(&mut ring, 10, ms(200)), 30);
        assert_eq!(ring, (30..320).collect::<Vec<u16>>());
        let mut ring = queued(6);
        assert_eq!(cap_backlog(&mut ring, 10, Duration::ZERO), 0);
        let mut ring = queued(7);
        assert_eq!(cap_backlog(&mut ring, 10, Duration::from_millis(7)), 30);
        assert_eq!(ring, (30..70).collect::<Vec<u16>>());
    }

    #[test]
    fn a_packet_lasts_352_frames() {
        assert_eq!(packet_duration(), Duration::from_nanos(7_981_859));
    }
}
