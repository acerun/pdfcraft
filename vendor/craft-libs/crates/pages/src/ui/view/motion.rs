//! Temporal motion tracking for `PageView`: zoom settle debounce, fit-resize debounce,
//! scroll-velocity EMA hold and `±2 px` settled texel slack.
//!
//! Uses egui's monotonic frame clock (`f64` seconds) so it is 100 % `wasm32`-compatible and
//! deterministic under headless test fixtures.

use std::collections::HashMap;

/// Debounce window after the last zoom change before submitting sharp renders (seconds).
const ZOOM_SETTLE_SECS: f64 = 0.120;

/// Debounce window after the last viewport-width change in a fit mode before submitting sharp renders (seconds).
const RESIZE_SETTLE_SECS: f64 = 0.100;

/// Cooldown window after fast scrolling or a scrollbar drag ends before submitting sharp renders (seconds).
const SCROLL_SETTLE_SECS: f64 = 0.080;

/// Vertical scroll velocity EMA threshold, in viewports per second, above which sharp/tile renders pause.
const FAST_SCROLL_VIEWPORTS_PER_SEC: f64 = 2.5;

/// Exponential moving average smoothing factor for scroll velocity (`0 < alpha <= 1`).
const SCROLL_VEL_EMA_ALPHA: f64 = 0.35;

/// Exponential decay time constant (seconds) for scroll velocity while stationary.
const SCROLL_VEL_DECAY_SECS: f64 = 0.05;

/// Frame gap (seconds) above which stale scroll velocity resets before sampling a new move.
const SCROLL_VEL_RESET_DT: f64 = 0.25;

/// Texel slack (`±2 px`) around each page's last settled sharp render side to suppress jitter re-renders.
const SETTLED_SIDE_SLACK_PX: u32 = 2;

/// One frame's motion inputs sampled during `PageView`'s pass.
#[derive(Clone, Copy, Debug)]
pub(super) struct MotionSample {
    pub(super) now: f64,
    pub(super) scale: f64,
    pub(super) viewport_width: f64,
    pub(super) viewport_height: f64,
    pub(super) scroll_y: f64,
    pub(super) fitting: bool,
    pub(super) bar_drag: bool,
    pub(super) pointer_zoom: bool,
    pub(super) teleported: bool,
}

/// Rendering hold and wake-up decisions derived from [`MotionState::update`].
#[derive(Clone, Copy, Debug)]
pub(super) struct MotionDecision {
    pub(super) zoom_debouncing: bool,
    pub(super) resize_debouncing: bool,
    pub(super) scroll_held: bool,
    /// Earliest settle deadline (seconds from now) to request a wake-up repaint, if any.
    pub(super) repaint_after: Option<f64>,
    /// Current vertical scroll direction (`+1` down, `-1` up).
    pub(super) scroll_dir: i8,
}

impl MotionDecision {
    /// Whether sharp whole-page rendering for a visible page should be held this pass.
    ///
    /// Fast scrolling and active pointer zooms hold every page (relying on the fast 384 px
    /// preview tier). Zoom/resize settle debounces hold pages that already have a settled sharp
    /// texture so they GPU-scale smoothly without holding back first-frame/unseen renders.
    pub(super) fn hold_sharp_page(&self, pointer_zoom: bool, has_settled: bool) -> bool {
        if pointer_zoom || self.scroll_held {
            return true;
        }
        (self.zoom_debouncing || self.resize_debouncing) && has_settled
    }

    /// Whether high-zoom `512×512` tile rendering should be held this pass.
    pub(super) fn hold_tiles(&self, pointer_zoom: bool, travel: f64) -> bool {
        pointer_zoom || self.zoom_debouncing || self.resize_debouncing || self.scroll_held || travel != 0.0
    }

    /// Whether off-screen sharp page prefetching should pause this pass.
    pub(super) fn pause_sharp_prefetch(&self, pointer_zoom: bool) -> bool {
        pointer_zoom || self.zoom_debouncing || self.resize_debouncing || self.scroll_held
    }
}

/// Persistent per-view motion state stored inside `PageView`'s memory slot.
#[derive(Clone, Debug, Default)]
pub(super) struct MotionState {
    last_time: Option<f64>,
    last_scale: Option<f64>,
    last_viewport_width: Option<f64>,
    last_scroll_y: Option<f64>,
    last_zoom_change: Option<f64>,
    last_viewport_width_change: Option<f64>,
    scroll_vel_ema: f64,
    last_scroll_fast_at: Option<f64>,
    scroll_dir: i8,
    settled_side: HashMap<usize, u32>,
}

impl MotionState {
    /// Advances motion tracking by one real pass and returns hold/repaint decisions.
    pub(super) fn update(&mut self, sample: MotionSample) -> MotionDecision {
        if self.scroll_dir == 0 {
            self.scroll_dir = 1;
        }
        let dt = match self.last_time {
            Some(prev) if sample.now.is_finite() && sample.now > prev => sample.now - prev,
            _ => 0.0,
        };
        if sample.now.is_finite() {
            self.last_time = Some(sample.now);
        }

        self.update_direction(sample);

        // Temporal debounce and velocity hold activate only when real time advances (`dt > 0.0`),
        // so Frame-1 opens and static test passes never hold back initial renders.
        if dt > 0.0 {
            self.update_zoom_and_resize(sample);
            self.update_scroll_velocity(sample, dt);
        } else if sample.bar_drag && sample.now.is_finite() {
            self.last_scroll_fast_at = Some(sample.now);
        }

        self.last_scale = Some(sample.scale);
        self.last_viewport_width = Some(sample.viewport_width);
        self.last_scroll_y = Some(sample.scroll_y);

        self.decide(sample, dt)
    }

    /// Records a programmatic jump (`go_to` / reposition) after `Pending::finish` so the next
    /// pass does not mistake the jump delta for interactive scroll velocity.
    pub(super) fn note_teleport(&mut self, final_scroll_y: f64) {
        self.last_scroll_y = Some(final_scroll_y);
        self.scroll_vel_ema = 0.0;
    }

    /// Returns the sharp side to request for `page` (in physical pixels), snapping to the last
    /// settled side when within `±SETTLED_SIDE_SLACK_PX` to suppress sub-pixel re-renders.
    pub(super) fn resolve_side(&self, page: usize, desired_px: u32) -> u32 {
        match self.settled_side.get(&page).copied() {
            Some(prev) if prev.abs_diff(desired_px) <= SETTLED_SIDE_SLACK_PX => prev,
            _ => desired_px,
        }
    }

    /// Whether `page` has previously completed or submitted a settled sharp render.
    pub(super) fn has_settled(&self, page: usize) -> bool {
        self.settled_side.contains_key(&page)
    }

    /// Records `side_px` as the settled sharp render side for `page`.
    pub(super) fn record_settled(&mut self, page: usize, side_px: u32) {
        self.settled_side.insert(page, side_px);
    }

    /// Keeps settled side entries only for pages retained in the sharp store.
    pub(super) fn retain_settled(&mut self, mut keep: impl FnMut(&usize) -> bool) {
        self.settled_side.retain(|page, _| keep(page));
    }

    fn update_direction(&mut self, sample: MotionSample) {
        if sample.teleported {
            return;
        }
        let Some(prev_y) = self.last_scroll_y else { return };
        let dy = sample.scroll_y - prev_y;
        if dy > super::OFFSET_EPSILON {
            self.scroll_dir = 1;
        } else if dy < -super::OFFSET_EPSILON {
            self.scroll_dir = -1;
        }
    }

    fn update_zoom_and_resize(&mut self, sample: MotionSample) {
        if let Some(prev_scale) = self.last_scale
            && !super::scale_settled(prev_scale, sample.scale)
        {
            self.last_zoom_change = Some(sample.now);
        }
        if sample.pointer_zoom {
            self.last_zoom_change = Some(sample.now);
        }
        if sample.fitting
            && let Some(prev_w) = self.last_viewport_width
            && (sample.viewport_width - prev_w).abs() > 0.5
        {
            self.last_viewport_width_change = Some(sample.now);
        }
    }

    fn update_scroll_velocity(&mut self, sample: MotionSample, dt: f64) {
        if sample.teleported {
            self.scroll_vel_ema = 0.0;
            return;
        }
        let dy = self.last_scroll_y.map_or(0.0, |prev_y| (sample.scroll_y - prev_y).abs());
        if dt > SCROLL_VEL_RESET_DT {
            self.scroll_vel_ema = 0.0;
        }
        if dy > super::OFFSET_EPSILON {
            let inst_vel = dy / dt.max(1e-4);
            self.scroll_vel_ema = SCROLL_VEL_EMA_ALPHA * inst_vel + (1.0 - SCROLL_VEL_EMA_ALPHA) * self.scroll_vel_ema;
        } else {
            self.scroll_vel_ema *= (-dt / SCROLL_VEL_DECAY_SECS).exp();
            if self.scroll_vel_ema < 1.0 {
                self.scroll_vel_ema = 0.0;
            }
        }
        let threshold = FAST_SCROLL_VIEWPORTS_PER_SEC * sample.viewport_height.max(1.0);
        if sample.bar_drag || self.scroll_vel_ema > threshold {
            self.last_scroll_fast_at = Some(sample.now);
        }
    }

    fn decide(&self, sample: MotionSample, dt: f64) -> MotionDecision {
        let (zoom_debouncing, zoom_rem) = settle_remaining(self.last_zoom_change, sample.now, ZOOM_SETTLE_SECS);
        let (resize_debouncing, resize_rem) = settle_remaining(self.last_viewport_width_change, sample.now, RESIZE_SETTLE_SECS);
        let fast_threshold = FAST_SCROLL_VIEWPORTS_PER_SEC * sample.viewport_height.max(1.0);
        let vel_fast = dt > 0.0 && self.scroll_vel_ema > fast_threshold;
        let (scroll_cooldown, scroll_rem) = settle_remaining(self.last_scroll_fast_at, sample.now, SCROLL_SETTLE_SECS);
        let scroll_held = sample.bar_drag || vel_fast || scroll_cooldown;

        let repaint_after = [
            (!sample.pointer_zoom).then_some(zoom_rem).flatten(),
            resize_rem,
            (!sample.bar_drag && !vel_fast).then_some(scroll_rem).flatten(),
        ]
        .into_iter()
        .flatten()
        .reduce(f64::min);

        MotionDecision { zoom_debouncing, resize_debouncing, scroll_held, repaint_after, scroll_dir: self.scroll_dir }
    }
}

/// Returns `(active, remaining_secs)` for a settle window starting at `changed_at`.
fn settle_remaining(changed_at: Option<f64>, now: f64, window: f64) -> (bool, Option<f64>) {
    let Some(at) = changed_at else { return (false, None) };
    if !now.is_finite() || !at.is_finite() || now < at {
        return (false, None);
    }
    let elapsed = now - at;
    if elapsed < window { (true, Some((window - elapsed).max(0.001))) } else { (false, None) }
}
