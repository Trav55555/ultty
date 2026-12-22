//! Timing of widgets the terminal animates itself: spinners and progress bars.

use std::time::{Duration, Instant};

use crate::animation::{eased_fraction, REFERENCE_FRAME};
use crate::renderer::Renderer;

/// How long a spinner shows each of its glyphs.
const SPINNER_FRAME: Duration = Duration::from_millis(80);

/// How long the indeterminate highlight takes from one end to the other.
const BOUNCE_SWEEP: Duration = Duration::from_micros(666_667);

/// Which of `frames` spinner glyphs shows at `clock`, and for how much longer.
pub(super) fn spinner_frame(clock: Duration, frames: usize) -> (usize, Duration) {
    let frame = SPINNER_FRAME.as_millis();
    let into_frame = Duration::from_millis((clock.as_millis() % frame) as u64);
    let index = (clock.as_millis() / frame % frames as u128) as usize;
    (index, SPINNER_FRAME - into_frame)
}

/// Where the indeterminate highlight is at `clock`, from 0 to 1 and back.
pub(super) fn bounce_position(clock: Duration) -> f32 {
    let sweep = BOUNCE_SWEEP.as_micros();
    let phase = (clock.as_micros() % (2 * sweep)) as f32 / sweep as f32;
    if phase < 1.0 {
        phase
    } else {
        2.0 - phase
    }
}

/// A displayed value that eases toward a target set by the app.
#[derive(Debug, Clone, Copy)]
pub(in crate::renderer) struct EasedValue {
    shown: f32,
    /// When the value last moved; `None` once it reached its target.
    moved_at: Option<Instant>,
}

impl EasedValue {
    pub(super) fn settled(value: f32) -> Self {
        Self {
            shown: value,
            moved_at: None,
        }
    }

    /// Move toward `target` by the time since the last step, and return the
    /// value to show.
    pub(super) fn step(&mut self, target: f32, now: Instant) -> f32 {
        const PER_FRAME: f32 = 0.1;
        const EPSILON: f32 = 0.001;
        let elapsed = self
            .moved_at
            .map_or(REFERENCE_FRAME, |last| now.saturating_duration_since(last));
        let next = self.shown + (target - self.shown) * eased_fraction(PER_FRAME, elapsed);
        if (next - target).abs() < EPSILON {
            *self = Self::settled(target);
        } else {
            self.shown = next;
            self.moved_at = Some(now);
        }
        self.shown
    }

    pub(super) fn is_moving(&self) -> bool {
        self.moved_at.is_some()
    }
}

impl Renderer {
    /// A widget just drawn at `now` looks different again after `wait`.
    pub(super) fn schedule_native_animation(&mut self, now: Instant, wait: Duration) {
        let due = now + wait;
        self.native_animation_due = Some(self.native_animation_due.map_or(due, |at| at.min(due)));
    }

    /// A progress bar just drawn at `now` is still moving. Its motion is slow
    /// enough that 60 frames a second look smooth on any monitor.
    pub(super) fn schedule_progress_frame(&mut self, now: Instant) {
        self.schedule_native_animation(now, REFERENCE_FRAME);
    }
}

#[cfg(test)]
mod tests {
    use super::{bounce_position, spinner_frame, EasedValue, BOUNCE_SWEEP, SPINNER_FRAME};
    use std::time::{Duration, Instant};

    /// A wall-clock time of today's size, where an `f32` of milliseconds
    /// cannot tell two minutes apart.
    const TODAY: Duration = Duration::from_secs(1_798_000_000);

    #[test]
    fn a_spinner_shows_the_next_glyph_when_the_wait_is_over() {
        let (index, wait) = spinner_frame(TODAY + Duration::from_millis(30), 10);
        let (next, full) = spinner_frame(TODAY + Duration::from_millis(30) + wait, 10);
        assert_eq!(next, (index + 1) % 10);
        assert_eq!(full, SPINNER_FRAME);
    }

    #[test]
    fn the_indeterminate_highlight_moves_there_and_back() {
        let start = Duration::from_micros(
            (TODAY.as_micros() - TODAY.as_micros() % (2 * BOUNCE_SWEEP.as_micros())) as u64,
        );
        let at = |sweeps: f32| bounce_position(start + BOUNCE_SWEEP.mul_f32(sweeps));
        assert!(at(0.0) < 0.01);
        assert!((at(0.5) - 0.5).abs() < 0.01);
        assert!((at(1.0) - 1.0).abs() < 0.01);
        assert!((at(1.5) - 0.5).abs() < 0.01);
    }

    #[test]
    fn progress_eases_at_the_same_speed_at_any_frame_rate() {
        let start = Instant::now();
        let shown_after_96_ms = |step: usize| {
            let mut value = EasedValue::settled(0.0);
            for ms in (0..=96).step_by(step) {
                value.step(1.0, start + Duration::from_millis(ms));
            }
            value.shown
        };
        assert!((shown_after_96_ms(16) - shown_after_96_ms(4)).abs() < 1e-3);
    }

    #[test]
    fn progress_stops_at_its_target_and_starts_again_from_rest() {
        let start = Instant::now();
        let mut value = EasedValue::settled(0.5);
        assert_eq!(value.step(0.5, start), 0.5);
        assert!(!value.is_moving());

        let later = start + Duration::from_secs(5);
        assert!(value.step(1.0, later) < 0.6);
        assert!(value.is_moving());
        assert_eq!(value.step(1.0, later + Duration::from_secs(5)), 1.0);
        assert!(!value.is_moving());
    }
}
