//! Easing that moves at the same speed whatever the frame rate.

use std::time::Duration;

/// The frame length easing factors are given for: a factor of 0.15 covers 15%
/// of the remaining distance in this time.
pub(crate) const REFERENCE_FRAME: Duration = Duration::from_millis(16);

/// The share of the remaining distance to cover after `elapsed`, for an
/// animation that covers `per_frame` of it every [`REFERENCE_FRAME`]. Steps
/// of any length add up to the same motion.
pub(crate) fn eased_fraction(per_frame: f32, elapsed: Duration) -> f32 {
    let frames = elapsed.as_secs_f32() / REFERENCE_FRAME.as_secs_f32();
    1.0 - (1.0 - per_frame).powf(frames)
}

#[cfg(test)]
mod tests {
    use super::{eased_fraction, REFERENCE_FRAME};
    use std::time::Duration;

    #[test]
    fn a_reference_frame_covers_the_given_share() {
        assert!((eased_fraction(0.15, REFERENCE_FRAME) - 0.15).abs() < 1e-6);
        assert_eq!(eased_fraction(0.15, Duration::ZERO), 0.0);
    }

    #[test]
    fn short_and_long_frames_reach_the_same_place() {
        let after = |step: Duration, steps: u32| {
            (0..steps).fold(0.0_f32, |at, _| {
                at + (1.0 - at) * eased_fraction(0.15, step)
            })
        };
        let at_60_hz = after(Duration::from_millis(16), 10);
        let at_240_hz = after(Duration::from_millis(4), 40);
        assert!(
            (at_60_hz - at_240_hz).abs() < 1e-4,
            "{at_60_hz} {at_240_hz}"
        );
    }
}
