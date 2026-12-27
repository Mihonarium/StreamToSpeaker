//! What the fallback capture decides about the sound Windows hands it,
//! before it is resampled: every sample type Windows' mix format can have
//! becomes 16-bit, an output's channels become stereo by where each
//! speaker stands (the centre goes to both sides), and the capture
//! thread's priority is asked for once and the answer kept. Nothing here
//! calls Windows, so tests run it anywhere.

use std::f32::consts::FRAC_1_SQRT_2;

#[inline]
pub(crate) fn clamp_to_i16(v: f32) -> i16 {
    if v >= i16::MAX as f32 {
        i16::MAX
    } else if v <= i16::MIN as f32 {
        i16::MIN
    } else {
        v as i16
    }
}

/// A sample as Windows captured it.
pub(crate) trait Captured: Copy {
    /// The same sample as signed 16-bit.
    fn to_i16(self) -> i16;
}

impl Captured for f32 {
    #[inline]
    fn to_i16(self) -> i16 {
        clamp_to_i16(self * (i16::MAX as f32))
    }
}

impl Captured for f64 {
    #[inline]
    fn to_i16(self) -> i16 {
        clamp_to_i16((self * f64::from(i16::MAX)) as f32)
    }
}

impl Captured for i16 {
    #[inline]
    fn to_i16(self) -> i16 {
        self
    }
}

impl Captured for u16 {
    #[inline]
    fn to_i16(self) -> i16 {
        (self ^ 0x8000) as i16
    }
}

impl Captured for i8 {
    #[inline]
    fn to_i16(self) -> i16 {
        i16::from(self) << 8
    }
}

impl Captured for u8 {
    #[inline]
    fn to_i16(self) -> i16 {
        ((self ^ 0x80) as i8).to_i16()
    }
}

// The wider integers keep their top sixteen bits: a 24-bit sample in a
// 32-bit container lies at the top of it.
impl Captured for i32 {
    #[inline]
    fn to_i16(self) -> i16 {
        (self >> 16) as i16
    }
}

impl Captured for u32 {
    #[inline]
    fn to_i16(self) -> i16 {
        ((self ^ 0x8000_0000) as i32).to_i16()
    }
}

impl Captured for i64 {
    #[inline]
    fn to_i16(self) -> i16 {
        (self >> 48) as i16
    }
}

impl Captured for u64 {
    #[inline]
    fn to_i16(self) -> i16 {
        ((self ^ 0x8000_0000_0000_0000) as i64).to_i16()
    }
}

/// Every sample of a captured block as signed 16-bit, channels as they came.
pub(crate) fn to_i16<T: Captured>(block: &[T]) -> Vec<i16> {
    block.iter().map(|&v| v.to_i16()).collect()
}

// Windows' speaker positions, as the bits of a format's channel mask. The
// channels of a block come in the order of the bits that are set.
const FRONT_LEFT: u32 = 0x1;
const FRONT_RIGHT: u32 = 0x2;
const FRONT_CENTER: u32 = 0x4;
const LOW_FREQUENCY: u32 = 0x8;
const BACK_LEFT: u32 = 0x10;
const BACK_RIGHT: u32 = 0x20;
const FRONT_LEFT_OF_CENTER: u32 = 0x40;
const FRONT_RIGHT_OF_CENTER: u32 = 0x80;
const BACK_CENTER: u32 = 0x100;
const SIDE_LEFT: u32 = 0x200;
const SIDE_RIGHT: u32 = 0x400;
const TOP_CENTER: u32 = 0x800;
const TOP_FRONT_LEFT: u32 = 0x1000;
const TOP_FRONT_CENTER: u32 = 0x2000;
const TOP_FRONT_RIGHT: u32 = 0x4000;
const TOP_BACK_LEFT: u32 = 0x8000;
const TOP_BACK_CENTER: u32 = 0x1_0000;
const TOP_BACK_RIGHT: u32 = 0x2_0000;

/// The layout taken for a number of channels when a format names none:
/// mono, stereo, 2.1, quadraphonic, 5.0, 5.1, 6.1 and 7.1, the positions
/// XAudio2 assumes for a format without a channel mask.
fn usual_layout(channels: u16) -> Option<u32> {
    let front = FRONT_LEFT | FRONT_RIGHT;
    let back = BACK_LEFT | BACK_RIGHT;
    Some(match channels {
        1 => FRONT_CENTER,
        2 => front,
        3 => front | LOW_FREQUENCY,
        4 => front | back,
        5 => front | FRONT_CENTER | SIDE_LEFT | SIDE_RIGHT,
        6 => front | FRONT_CENTER | LOW_FREQUENCY | back,
        7 => front | FRONT_CENTER | LOW_FREQUENCY | back | BACK_CENTER,
        8 => front | FRONT_CENTER | LOW_FREQUENCY | back | SIDE_LEFT | SIDE_RIGHT,
        _ => return None,
    })
}

/// How much of the speaker at `position` goes to the left and to the
/// right. Front left and right stay as loud as they are; a speaker in the
/// middle goes to both sides and one at a side or behind to its own side,
/// each 3 dB down; the subwoofer's channel is left out, as is usual for
/// stereo.
fn share(position: u32) -> (f32, f32) {
    const SIDE: f32 = FRAC_1_SQRT_2;
    match position {
        FRONT_LEFT => (1.0, 0.0),
        FRONT_RIGHT => (0.0, 1.0),
        FRONT_CENTER => (SIDE, SIDE),
        BACK_LEFT | SIDE_LEFT | FRONT_LEFT_OF_CENTER | TOP_FRONT_LEFT | TOP_BACK_LEFT => (SIDE, 0.0),
        BACK_RIGHT | SIDE_RIGHT | FRONT_RIGHT_OF_CENTER | TOP_FRONT_RIGHT | TOP_BACK_RIGHT => (0.0, SIDE),
        BACK_CENTER | TOP_CENTER | TOP_FRONT_CENTER | TOP_BACK_CENTER => (0.5, 0.5),
        _ => (0.0, 0.0),
    }
}

/// How an output's channels become stereo.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Downmix {
    /// For each channel of a frame: how much of it goes left and right.
    shares: Vec<(f32, f32)>,
}

impl Downmix {
    /// For an output of `channels` channels that stand where Windows'
    /// channel mask says. Without a mask (or with one that names another
    /// number of speakers) they stand in the usual layout for that many;
    /// where there is none, the first two are left and right and the rest
    /// is left out.
    pub(crate) fn for_layout(channels: u16, mask: Option<u32>) -> Self {
        let n = usize::from(channels);
        let shares = match n {
            0 => Vec::new(),
            // One channel is the whole sound, on both sides.
            1 => vec![(1.0, 1.0)],
            // Two are left and right as they are.
            2 => vec![(1.0, 0.0), (0.0, 1.0)],
            _ => {
                let named = mask.filter(|m| m.count_ones() as usize == n);
                match named.or_else(|| usual_layout(channels)) {
                    Some(layout) => (0..32).map(|bit| 1u32 << bit).filter(|p| layout & p != 0).map(share).collect(),
                    None => {
                        let mut shares = vec![(0.0, 0.0); n];
                        shares[0] = (1.0, 0.0);
                        shares[1] = (0.0, 1.0);
                        shares
                    }
                }
            }
        };
        Self { shares }
    }

    /// The frames of a captured block (16-bit, channels interleaved) as
    /// left and right, at 16-bit scale. A sum louder than full scale is
    /// cut to it when the sound is written out.
    pub(crate) fn stereo(&self, samples: &[i16]) -> Vec<(f32, f32)> {
        if self.shares.is_empty() {
            return Vec::new();
        }
        samples
            .chunks_exact(self.shares.len())
            .map(|frame| {
                frame.iter().zip(&self.shares).fold((0.0, 0.0), |(l, r), (&s, &(to_l, to_r))| {
                    let s = f32::from(s);
                    (l + s * to_l, r + s * to_r)
                })
            })
            .collect()
    }
}

/// The capture thread's priority: asked for by that thread itself, once,
/// and what Windows answered is kept.
#[derive(Default)]
pub(crate) struct ThreadPriority {
    answer: Option<Result<(), String>>,
}

impl ThreadPriority {
    /// Called by the capture thread with each block. The first call asks
    /// (`raise` acts on the thread that calls it) and returns the answer;
    /// later calls ask nothing and return `None`.
    pub(crate) fn first(&mut self, raise: impl FnOnce() -> Result<(), String>) -> Option<&Result<(), String>> {
        if self.answer.is_some() {
            return None;
        }
        self.answer = Some(raise());
        self.answer.as_ref()
    }

    /// Whether the thread runs at the raised priority; `None` before the
    /// first block.
    #[cfg(test)]
    fn raised(&self) -> Option<bool> {
        self.answer.as_ref().map(Result::is_ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF: i16 = 16_384;

    fn frame(mix: &Downmix, samples: &[i16]) -> (i16, i16) {
        let out = mix.stereo(samples);
        assert_eq!(out.len(), 1, "one frame in, one out");
        (clamp_to_i16(out[0].0), clamp_to_i16(out[0].1))
    }

    /// The rule: whatever the output's layout, what plays on its centre
    /// speaker is heard on both sides, and left and right stay themselves.
    #[test]
    fn every_layout_with_a_centre_keeps_it_on_both_sides() {
        // (channels, mask, the centre's place in a frame)
        let layouts: &[(u16, Option<u32>, usize)] = &[
            (3, Some(0x7), 2),      // 3.0
            (4, Some(0xF), 2),      // 3.1
            (4, Some(0x107), 2),    // front three and one behind
            (5, Some(0x37), 2),     // 5.0, speakers behind
            (5, Some(0x607), 2),    // 5.0, speakers at the sides
            (5, None, 2),           // five channels, layout not named
            (6, Some(0x3F), 2),     // 5.1, speakers behind
            (6, Some(0x60F), 2),    // 5.1, speakers at the sides
            (6, None, 2),           // six channels, layout not named
            (7, Some(0x70F), 2),    // 6.1
            (7, None, 2),
            (8, Some(0x63F), 2),    // 7.1
            (8, Some(0xFF), 2),     // 7.1 with two more in front
            (8, None, 2),
        ];
        for &(channels, mask, centre) in layouts {
            let mix = Downmix::for_layout(channels, mask);
            let mut only_centre = vec![0i16; usize::from(channels)];
            only_centre[centre] = HALF;
            let (l, r) = frame(&mix, &only_centre);
            let expected = (f32::from(HALF) * FRAC_1_SQRT_2) as i16;
            assert_eq!((l, r), (expected, expected), "{channels} channels, mask {mask:?}: the centre is on both sides");

            let mut only_left = vec![0i16; usize::from(channels)];
            only_left[0] = HALF;
            assert_eq!(frame(&mix, &only_left), (HALF, 0), "{channels} channels, mask {mask:?}: left stays left, as loud");
            let mut only_right = vec![0i16; usize::from(channels)];
            only_right[1] = HALF;
            assert_eq!(frame(&mix, &only_right), (0, HALF), "{channels} channels, mask {mask:?}: right stays right, as loud");
        }
    }

    #[test]
    fn stereo_and_mono_come_through_as_they_did() {
        for mask in [None, Some(0x3), Some(0x30), Some(0x4)] {
            let stereo = Downmix::for_layout(2, mask);
            let samples = [100i16, -200, i16::MAX, i16::MIN, 0, 7];
            let out: Vec<(i16, i16)> = stereo.stereo(&samples).into_iter().map(|(l, r)| (l as i16, r as i16)).collect();
            assert_eq!(out, [(100, -200), (i16::MAX, i16::MIN), (0, 7)], "mask {mask:?}");
            let mono = Downmix::for_layout(1, mask);
            let out: Vec<(i16, i16)> = mono.stereo(&[5, -9]).into_iter().map(|(l, r)| (l as i16, r as i16)).collect();
            assert_eq!(out, [(5, 5), (-9, -9)], "mask {mask:?}");
        }
    }

    #[test]
    fn speakers_behind_and_beside_go_to_their_own_side_and_the_subwoofer_is_left_out() {
        // 5.1 as Windows orders it: left, right, centre, subwoofer, back left, back right.
        let mix = Downmix::for_layout(6, Some(0x3F));
        let side = (f32::from(HALF) * FRAC_1_SQRT_2) as i16;
        assert_eq!(frame(&mix, &[0, 0, 0, HALF, 0, 0]), (0, 0), "the subwoofer's channel");
        assert_eq!(frame(&mix, &[0, 0, 0, 0, HALF, 0]), (side, 0), "back left");
        assert_eq!(frame(&mix, &[0, 0, 0, 0, 0, HALF]), (0, side), "back right");
        // 7.1: the two at the sides come after the two behind.
        let mix = Downmix::for_layout(8, Some(0x63F));
        assert_eq!(frame(&mix, &[0, 0, 0, 0, 0, 0, HALF, 0]), (side, 0), "side left");
        assert_eq!(frame(&mix, &[0, 0, 0, 0, 0, 0, 0, HALF]), (0, side), "side right");
        // 6.1: the one behind in the middle goes to both.
        let mix = Downmix::for_layout(7, Some(0x70F));
        assert_eq!(frame(&mix, &[0, 0, 0, 0, HALF, 0, 0]), (HALF / 2, HALF / 2), "back centre");
        // Quadraphonic has no centre: the third channel is back left.
        let mix = Downmix::for_layout(4, None);
        assert_eq!(frame(&mix, &[0, 0, HALF, 0]), (side, 0));
        // 2.1: the third channel is the subwoofer's.
        let mix = Downmix::for_layout(3, None);
        assert_eq!(frame(&mix, &[HALF, -HALF, HALF]), (HALF, -HALF));
    }

    #[test]
    fn a_layout_nobody_names_keeps_its_first_two_channels() {
        // A mask for another number of speakers says nothing about these.
        let mix = Downmix::for_layout(12, Some(0x3F));
        let mut samples = vec![HALF; 12];
        samples[0] = 300;
        samples[1] = -400;
        assert_eq!(frame(&mix, &samples), (300, -400));
        // A mask that doesn't fit is passed over for the usual layout.
        assert_eq!(Downmix::for_layout(6, Some(0x3)), Downmix::for_layout(6, None));
        assert_eq!(Downmix::for_layout(0, None).stereo(&[1, 2, 3]), Vec::new());
    }

    #[test]
    fn everything_loud_at_once_is_cut_to_full_scale_not_wrapped() {
        let mix = Downmix::for_layout(6, Some(0x3F));
        assert_eq!(frame(&mix, &[i16::MAX; 6]), (i16::MAX, i16::MAX));
        assert_eq!(frame(&mix, &[i16::MIN; 6]), (i16::MIN, i16::MIN));
        // Only whole frames are mixed.
        assert_eq!(mix.stereo(&[1; 11]).len(), 1);
    }

    /// The rule: every sample type Windows' mix format can have is
    /// captured, silence as silence and full scale as full scale.
    #[test]
    fn every_sample_type_becomes_sixteen_bit() {
        // (silence, loudest positive, loudest negative) of each type, as 16-bit.
        fn ends<T: Captured>(silence: T, top: T, bottom: T) -> (i16, i16, i16) {
            (silence.to_i16(), top.to_i16(), bottom.to_i16())
        }
        let full = (0, i16::MAX, i16::MIN);
        assert_eq!(ends(0i8, i8::MAX, i8::MIN), (0, 0x7F00, i16::MIN));
        assert_eq!(ends(0x80u8, u8::MAX, 0), (0, 0x7F00, i16::MIN));
        assert_eq!(ends(0i16, i16::MAX, i16::MIN), full);
        assert_eq!(ends(0x8000u16, u16::MAX, 0), full);
        assert_eq!(ends(0i32, i32::MAX, i32::MIN), full);
        assert_eq!(ends(0x8000_0000u32, u32::MAX, 0), full);
        assert_eq!(ends(0i64, i64::MAX, i64::MIN), full);
        assert_eq!(ends(0x8000_0000_0000_0000u64, u64::MAX, 0), full);
        assert_eq!(ends(0.0f32, 1.0, -1.0), (0, i16::MAX, -i16::MAX));
        assert_eq!(ends(0.0f64, 1.0, -1.0), (0, i16::MAX, -i16::MAX));
        // Louder than full scale is cut, and what isn't a number is silence.
        assert_eq!(ends(f32::NAN, 4.0, -4.0), full);
        assert_eq!(ends(f64::NAN, 4.0, -4.0), full);
    }

    #[test]
    fn a_thirty_two_bit_block_keeps_its_sound() {
        // Half scale and a quiet sample, as a 32-bit integer endpoint gives them.
        let block: [i32; 4] = [0x4000_0000, -0x4000_0000, 0x0001_0000, -0x0001_0000];
        assert_eq!(to_i16(&block), [16_384, -16_384, 1, -1]);
        // A 24-bit sample in a 32-bit container lies in its top bits.
        assert_eq!(to_i16(&[0x7FFF_FF00i32, 0x0000_0100]), [i16::MAX, 0]);
        assert_eq!(to_i16(&[0.5f32, -0.25]), [16_383, -8_191]);
        assert_eq!(to_i16(&[0u16, 0x8000, 0xFFFF]), [i16::MIN, 0, i16::MAX]);
    }

    /// The rule: the priority is asked for once, by the thread itself, and
    /// the answer is known.
    #[test]
    fn the_capture_threads_priority_is_asked_once_and_the_answer_kept() {
        let mut asked = 0;
        let mut priority = ThreadPriority::default();
        assert_eq!(priority.raised(), None);
        for block in 0..5 {
            let answer = priority.first(|| {
                asked += 1;
                Ok(())
            });
            assert_eq!(answer.is_some(), block == 0, "only the first block asks");
        }
        assert_eq!((asked, priority.raised()), (1, Some(true)));

        let mut refused = ThreadPriority::default();
        let answer = refused.first(|| Err("Access is denied. (os error 5)".into())).cloned();
        assert_eq!(answer, Some(Err("Access is denied. (os error 5)".to_string())), "a refusal comes back to be logged");
        assert!(refused.first(|| panic!("asked again")).is_none(), "a refusal isn't asked again with every block");
        assert_eq!(refused.raised(), Some(false));
    }

    #[test]
    fn the_capture_thread_is_the_one_that_asks() {
        // `first` runs `raise` on the thread that calls it: the one that
        // delivers the sound.
        let caller = std::thread::spawn(|| {
            let me = std::thread::current().id();
            let mut priority = ThreadPriority::default();
            let mut ran_on = None;
            priority.first(|| {
                ran_on = Some(std::thread::current().id());
                Ok(())
            });
            (me, ran_on)
        });
        let (capture_thread, ran_on) = caller.join().unwrap();
        assert_eq!(ran_on, Some(capture_thread));
    }
}
