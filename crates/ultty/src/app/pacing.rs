//! When to ask the window system for a frame, and whether to draw one when
//! it says to.
//!
//! Every frame is drawn from `WindowEvent::RedrawRequested`. The update loop
//! decides that a frame is due (`update::should_render`: the monitor's
//! [`FrameInterval`], the input echo, synchronized updates) and asks for a
//! redraw; winit delivers it when the window system is ready. On Wayland that is
//! when the compositor's frame callback for the last frame has arrived, so
//! frames follow the compositor's pace and stop while it withholds callbacks
//! (a hidden or minimized window), and presenting never waits on a callback
//! that may not come. On X11, which has no frame callbacks, winit delivers
//! the request on the same loop iteration, so pacing is the frame interval
//! alone, as before.
//!
//! Because the callbacks pace frames on Wayland, the surface presents in
//! Mailbox there rather than FIFO (`renderer::present_mode`): a FIFO present
//! could otherwise be held a further frame by the driver's own throttling.
//!
//! An occluded window draws nothing and asks for nothing until it is shown
//! again; output is still parsed meanwhile.

use std::time::{Duration, Instant};

/// The longest spacing between frames, for a 60 Hz monitor and for one whose
/// rate is unknown.
pub(super) const MAX_FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// The shortest spacing between frames, whatever rate a monitor reports.
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(2);

/// The spacing between frames on a monitor refreshing at `millihertz`: 4%
/// under its refresh period, so a frame is due by the time each refresh
/// comes round.
fn interval_for_refresh_rate(millihertz: Option<u32>) -> Duration {
    millihertz
        .and_then(|rate| 960_000_000_000_u64.checked_div(u64::from(rate)))
        .map_or(MAX_FRAME_INTERVAL, Duration::from_nanos)
        .clamp(MIN_FRAME_INTERVAL, MAX_FRAME_INTERVAL)
}

/// Minimum spacing between a window's frames, following the monitor it is on.
///
/// Wayland reports neither a window's first monitor nor a move to another as
/// a window event, so the rate is looked up again as frames are drawn.
#[derive(Debug, Default)]
pub(super) struct FrameInterval {
    interval: Option<Duration>,
    looked_up_at: Option<Instant>,
}

impl FrameInterval {
    const LOOKUP_INTERVAL: Duration = Duration::from_secs(1);

    pub(super) fn get(&self) -> Duration {
        self.interval.unwrap_or(MAX_FRAME_INTERVAL)
    }

    /// Follow the refresh rate `lookup` reports in millihertz, asking at
    /// most once per [`Self::LOOKUP_INTERVAL`].
    pub(super) fn refresh(&mut self, now: Instant, lookup: impl FnOnce() -> Option<u32>) {
        let fresh = self
            .looked_up_at
            .is_some_and(|at| now.saturating_duration_since(at) < Self::LOOKUP_INTERVAL);
        if fresh {
            return;
        }
        self.looked_up_at = Some(now);
        let interval = interval_for_refresh_rate(lookup());
        if self.interval.replace(interval) != Some(interval) {
            tracing::debug!(interval_us = interval.as_micros(), "frame interval");
        }
    }
}

/// Redraw requests in flight and the window's occlusion.
#[derive(Debug, Default)]
pub(super) struct FramePacing {
    /// A redraw has been requested and `RedrawRequested` has not arrived.
    requested: bool,
    /// The window system reported the window fully hidden.
    occluded: bool,
}

impl FramePacing {
    /// Whether to call `Window::request_redraw` now, given whether a frame
    /// is `due`. Asks once per frame: a request already in flight (on
    /// Wayland, held until the frame callback) covers any later output.
    pub(super) fn should_request(&mut self, due: bool) -> bool {
        if due && !self.requested && !self.occluded {
            self.requested = true;
            true
        } else {
            false
        }
    }

    /// `RedrawRequested` arrived: whether to draw now, given whether a frame
    /// is `due`. A redraw the window system asked for on its own, before the
    /// frame interval is up, draws nothing; the loop asks again when it is.
    pub(super) fn should_draw(&mut self, due: bool) -> bool {
        self.requested = false;
        due && !self.occluded
    }

    /// Record the window's occlusion. Returns true when the window has just
    /// been shown again and must draw the content it missed.
    pub(super) fn set_occluded(&mut self, occluded: bool) -> bool {
        let shown = self.occluded && !occluded;
        self.occluded = occluded;
        shown
    }

    /// Whether a pending frame is up to the loop's own frame timer. Not
    /// while a redraw request is in flight (its `RedrawRequested` wakes the
    /// loop) or the window is occluded: polling then would spin for as long
    /// as the compositor withholds frames.
    pub(super) fn frame_timer_applies(&self) -> bool {
        !self.requested && !self.occluded
    }
}

#[cfg(test)]
mod tests {
    use super::{
        interval_for_refresh_rate, FrameInterval, FramePacing, MAX_FRAME_INTERVAL,
        MIN_FRAME_INTERVAL,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn frames_keep_up_with_the_monitor() {
        for hertz in [60, 75, 120, 144, 240] {
            let period = Duration::from_secs(1) / hertz;
            let interval = interval_for_refresh_rate(Some(hertz * 1000));
            assert!(interval < period, "{hertz} Hz: {interval:?}");
            assert!(interval > period * 9 / 10, "{hertz} Hz: {interval:?}");
        }
    }

    #[test]
    fn unknown_and_implausible_rates_stay_in_bounds() {
        assert_eq!(interval_for_refresh_rate(None), MAX_FRAME_INTERVAL);
        assert_eq!(interval_for_refresh_rate(Some(0)), MAX_FRAME_INTERVAL);
        assert_eq!(interval_for_refresh_rate(Some(1_000)), MAX_FRAME_INTERVAL);
        assert_eq!(
            interval_for_refresh_rate(Some(u32::MAX)),
            MIN_FRAME_INTERVAL
        );
    }

    #[test]
    fn a_window_moved_to_another_monitor_follows_its_rate() {
        let start = Instant::now();
        let mut interval = FrameInterval::default();
        assert_eq!(interval.get(), MAX_FRAME_INTERVAL);
        interval.refresh(start, || Some(240_000));
        assert_eq!(interval.get(), Duration::from_millis(4));

        interval.refresh(start + Duration::from_millis(5), || {
            unreachable!("the rate was just looked up")
        });
        interval.refresh(start + Duration::from_secs(1), || Some(60_000));
        assert_eq!(interval.get(), MAX_FRAME_INTERVAL);
    }

    #[test]
    fn a_due_frame_is_requested_once_until_it_is_delivered() {
        let mut pacing = FramePacing::default();
        assert!(!pacing.should_request(false));
        assert!(pacing.should_request(true));
        // Output keeps arriving while the compositor holds the request.
        assert!(!pacing.should_request(true));
        assert!(pacing.should_draw(true));
        assert!(pacing.should_request(true));
    }

    #[test]
    fn a_pending_request_leaves_the_frame_to_the_window_system() {
        let mut pacing = FramePacing::default();
        assert!(pacing.frame_timer_applies());
        pacing.should_request(true);
        assert!(!pacing.frame_timer_applies());
        pacing.should_draw(true);
        assert!(pacing.frame_timer_applies());
    }

    #[test]
    fn an_unrequested_redraw_before_the_frame_is_due_draws_nothing() {
        let mut pacing = FramePacing::default();
        assert!(!pacing.should_draw(false));
        assert!(pacing.should_draw(true));
    }

    #[test]
    fn a_redraw_that_draws_nothing_lets_the_loop_ask_again() {
        let mut pacing = FramePacing::default();
        pacing.should_request(true);
        // A synchronized update began before the redraw was delivered.
        assert!(!pacing.should_draw(false));
        assert!(pacing.frame_timer_applies());
        assert!(pacing.should_request(true));
    }

    #[test]
    fn an_occluded_window_neither_requests_nor_draws_nor_polls() {
        let mut pacing = FramePacing::default();
        assert!(!pacing.set_occluded(true));
        assert!(!pacing.should_request(true));
        assert!(!pacing.should_draw(true));
        assert!(!pacing.frame_timer_applies());
    }

    #[test]
    fn showing_an_occluded_window_draws_once_more() {
        let mut pacing = FramePacing::default();
        pacing.set_occluded(true);
        assert!(pacing.set_occluded(false));
        assert!(!pacing.set_occluded(false));
        assert!(pacing.should_request(true));
        assert!(pacing.should_draw(true));
    }
}
