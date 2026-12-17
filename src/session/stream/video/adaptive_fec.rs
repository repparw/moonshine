//! Adaptive per-frame FEC controller driven by client loss feedback.
//!
//! Starts each session at the configured baseline FEC percentage (default 20%)
//! to protect startup frames, steps down along a bounded discrete ladder
//! (e.g. `20% -> 10% -> 5% -> 0%`) during consecutive lossless windows, and
//! immediately restores the baseline on any client loss signal
//! (`RequestIdrFrame` or `InvalidateReferenceFrames`) with a cooldown hold
//! before stepping down again.

use std::time::{Duration, Instant};

use super::VideoStreamConfig;

/// Standard intermediate ladder rungs between the baseline and floor.
const STANDARD_LADDER_STEPS: &[u8] = &[20, 10, 5, 0];

/// Lossless wall-clock window required before stepping down one ladder rung.
pub(crate) const STEP_DOWN_WINDOW: Duration = Duration::from_secs(2);

/// Minimum number of lossless frames required in a window before stepping down,
/// preventing idle/low-fps desktop screens from stepping down after a couple of
/// frames.
pub(crate) const MIN_FRAMES_PER_STEP: u32 = 30;

/// Cooldown duration to hold the baseline FEC percentage after a client loss
/// signal before resuming step-downs.
pub(crate) const LOSS_COOLDOWN: Duration = Duration::from_secs(10);

/// Periodic debug telemetry snapshot for video pipeline summary logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AdaptiveFecTelemetry {
	/// Current FEC percentage selected by the controller.
	pub fec_percentage: u8,
	/// Number of step-down transitions since the previous summary.
	pub step_downs: u32,
	/// Number of loss-triggered ramp-ups since the previous summary.
	pub loss_ramps: u32,
}

/// Per-session adaptive FEC state machine.
pub(crate) struct AdaptiveFecController {
	/// Strictly descending discrete FEC percentages from baseline to floor.
	ladder: Vec<u8>,
	/// Current position in `ladder` (`0` is the configured baseline).
	index: usize,
	/// Earliest instant at which the controller may step down to `index + 1`.
	next_step_at: Instant,
	/// Number of lossless frames processed since the last transition or loss.
	frames_in_window: u32,
	/// Step-down transitions accumulated since the last summary snapshot.
	window_step_downs: u32,
	/// Loss-triggered ramp-ups accumulated since the last summary snapshot.
	window_loss_ramps: u32,
}

impl AdaptiveFecController {
	/// Create a new controller from the stream's video configuration.
	pub fn new(config: &VideoStreamConfig, now: Instant) -> Self {
		let ladder = build_ladder(config.fec_percentage, config.min_fec_percentage, config.adaptive_fec);
		Self {
			ladder,
			index: 0,
			next_step_at: now + STEP_DOWN_WINDOW,
			frames_in_window: 0,
			window_step_downs: 0,
			window_loss_ramps: 0,
		}
	}

	/// Discrete FEC percentages the controller may select, in descending order.
	/// Used to pre-warm `Packetizer`'s Reed-Solomon encoder cache at startup.
	pub fn ladder(&self) -> &[u8] {
		&self.ladder
	}

	/// Currently active FEC percentage.
	pub fn current_fec_percentage(&self) -> u8 {
		self.ladder[self.index]
	}

	/// Record a client loss signal (`RequestIdrFrame` or
	/// `InvalidateReferenceFrames`).
	///
	/// Immediately restores the configured baseline FEC percentage and arms the
	/// cooldown timer so FEC remains elevated before stepping down again.
	pub fn on_loss(&mut self, now: Instant) {
		let previous = self.current_fec_percentage();
		let baseline = self.ladder[0];
		self.index = 0;
		self.next_step_at = now + LOSS_COOLDOWN;
		self.frames_in_window = 0;

		if previous < baseline {
			self.window_loss_ramps = self.window_loss_ramps.saturating_add(1);
			tracing::debug!(
				previous_fec = previous,
				fec_percentage = baseline,
				cooldown_secs = LOSS_COOLDOWN.as_secs(),
				"Adaptive FEC ramped up to baseline after client loss feedback"
			);
		} else if self.ladder.len() > 1 {
			tracing::debug!(
				fec_percentage = baseline,
				cooldown_secs = LOSS_COOLDOWN.as_secs(),
				"Adaptive FEC holding baseline after client loss feedback"
			);
		}
	}

	/// Reset the controller back to the configured baseline for a resuming
	/// client without counting it as a loss-triggered ramp-up.
	pub fn reset(&mut self, now: Instant) {
		self.index = 0;
		self.next_step_at = now + STEP_DOWN_WINDOW;
		self.frames_in_window = 0;
	}

	/// Advance the state machine by one lossless frame and return the FEC
	/// percentage to apply to this frame.
	pub fn on_frame(&mut self, now: Instant) -> u8 {
		self.frames_in_window = self.frames_in_window.saturating_add(1);

		if self.index + 1 < self.ladder.len()
			&& now >= self.next_step_at
			&& self.frames_in_window >= MIN_FRAMES_PER_STEP
		{
			let previous = self.current_fec_percentage();
			self.index += 1;
			let next = self.current_fec_percentage();
			self.next_step_at = now + STEP_DOWN_WINDOW;
			self.frames_in_window = 0;
			self.window_step_downs = self.window_step_downs.saturating_add(1);

			tracing::debug!(
				previous_fec = previous,
				fec_percentage = next,
				"Adaptive FEC stepped down after lossless window"
			);
		}

		self.current_fec_percentage()
	}

	/// Return telemetry counters for the periodic pipeline summary and reset
	/// the per-summary transition counters.
	pub fn take_summary_telemetry(&mut self) -> AdaptiveFecTelemetry {
		let telemetry = AdaptiveFecTelemetry {
			fec_percentage: self.current_fec_percentage(),
			step_downs: self.window_step_downs,
			loss_ramps: self.window_loss_ramps,
		};
		self.window_step_downs = 0;
		self.window_loss_ramps = 0;
		telemetry
	}
}

/// Construct a strictly descending ladder from `baseline` down to `floor`.
/// When `adaptive` is `false`, the ladder contains only `[baseline]`.
fn build_ladder(baseline: u8, floor: u8, adaptive: bool) -> Vec<u8> {
	if !adaptive {
		return vec![baseline];
	}
	let floor = floor.min(baseline);
	let mut ladder = vec![baseline];
	for &step in STANDARD_LADDER_STEPS {
		if step < baseline && step > floor {
			ladder.push(step);
		}
	}
	if floor < baseline {
		ladder.push(floor);
	}
	ladder
}

#[cfg(test)]
mod tests {
	use super::*;

	fn config(fec_percentage: u8, adaptive_fec: bool, min_fec_percentage: u8) -> VideoStreamConfig {
		VideoStreamConfig {
			fec_percentage,
			adaptive_fec,
			min_fec_percentage,
			..Default::default()
		}
	}

	#[test]
	fn builds_expected_ladders() {
		assert_eq!(build_ladder(20, 0, true), vec![20, 10, 5, 0]);
		assert_eq!(build_ladder(20, 5, true), vec![20, 10, 5]);
		assert_eq!(build_ladder(20, 20, true), vec![20]);
		assert_eq!(build_ladder(20, 30, true), vec![20]);
		assert_eq!(build_ladder(30, 0, true), vec![30, 20, 10, 5, 0]);
		assert_eq!(build_ladder(15, 3, true), vec![15, 10, 5, 3]);
		assert_eq!(build_ladder(0, 0, true), vec![0]);
		assert_eq!(build_ladder(20, 0, false), vec![20]);
	}

	#[test]
	fn starts_at_baseline_and_steps_down_to_zero() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, true, 0), start);
		assert_eq!(ctrl.current_fec_percentage(), 20);
		assert_eq!(ctrl.ladder(), &[20, 10, 5, 0]);

		// Frames before the window elapses stay at 20%.
		for i in 0..MIN_FRAMES_PER_STEP {
			let t = start + Duration::from_millis(i as u64 * 16);
			assert_eq!(ctrl.on_frame(t), 20);
		}

		// Once the window elapses with enough frames, step down 20 -> 10.
		let t1 = start + STEP_DOWN_WINDOW;
		assert_eq!(ctrl.on_frame(t1), 10);

		// Next window: need both MIN_FRAMES_PER_STEP and STEP_DOWN_WINDOW -> 10 -> 5.
		for i in 1..MIN_FRAMES_PER_STEP {
			assert_eq!(ctrl.on_frame(t1 + Duration::from_millis(i as u64 * 16)), 10);
		}
		let t2 = t1 + STEP_DOWN_WINDOW;
		assert_eq!(ctrl.on_frame(t2), 5);

		// Final window: 5 -> 0.
		for i in 1..MIN_FRAMES_PER_STEP {
			assert_eq!(ctrl.on_frame(t2 + Duration::from_millis(i as u64 * 16)), 5);
		}
		let t3 = t2 + STEP_DOWN_WINDOW;
		assert_eq!(ctrl.on_frame(t3), 0);

		// Stays at 0% on subsequent lossless windows.
		for i in 1..=MIN_FRAMES_PER_STEP {
			assert_eq!(
				ctrl.on_frame(t3 + STEP_DOWN_WINDOW + Duration::from_millis(i as u64 * 16)),
				0
			);
		}

		let telemetry = ctrl.take_summary_telemetry();
		assert_eq!(
			telemetry,
			AdaptiveFecTelemetry {
				fec_percentage: 0,
				step_downs: 3,
				loss_ramps: 0,
			}
		);
		// Second snapshot resets per-window counters.
		assert_eq!(
			ctrl.take_summary_telemetry(),
			AdaptiveFecTelemetry {
				fec_percentage: 0,
				step_downs: 0,
				loss_ramps: 0,
			}
		);
	}

	#[test]
	fn respects_minimum_frame_count_before_stepping_down() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, true, 0), start);

		// Even after the time window passes, fewer than MIN_FRAMES_PER_STEP frames
		// must not trigger a step-down.
		let after_window = start + STEP_DOWN_WINDOW + Duration::from_secs(5);
		for _ in 0..(MIN_FRAMES_PER_STEP - 1) {
			assert_eq!(ctrl.on_frame(after_window), 20);
		}
		assert_eq!(ctrl.on_frame(after_window), 10);
	}

	#[test]
	fn loss_immediately_restores_baseline_and_holds_cooldown() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, true, 0), start);

		// Step all the way down to 0%.
		let mut t = start;
		for expected in [10, 5, 0] {
			for _ in 0..MIN_FRAMES_PER_STEP {
				ctrl.on_frame(t);
			}
			t += STEP_DOWN_WINDOW;
			assert_eq!(ctrl.on_frame(t), expected);
		}
		let _ = ctrl.take_summary_telemetry();

		// Loss signal restores 20% immediately on the very next frame.
		let t_loss = t + Duration::from_millis(16);
		ctrl.on_loss(t_loss);
		assert_eq!(ctrl.current_fec_percentage(), 20);
		assert_eq!(ctrl.on_frame(t_loss), 20);

		// Stays at 20% throughout the cooldown even with many frames.
		for i in 1..=MIN_FRAMES_PER_STEP * 2 {
			let ti = t_loss + Duration::from_millis(i as u64 * 16);
			assert!(ti < t_loss + LOSS_COOLDOWN);
			assert_eq!(ctrl.on_frame(ti), 20);
		}
		assert_eq!(ctrl.on_frame(t_loss + LOSS_COOLDOWN - Duration::from_millis(1)), 20);

		// Once cooldown elapses, steps down to 10%.
		assert_eq!(ctrl.on_frame(t_loss + LOSS_COOLDOWN), 10);

		let telemetry = ctrl.take_summary_telemetry();
		assert_eq!(telemetry.fec_percentage, 10);
		assert_eq!(telemetry.loss_ramps, 1);
		assert_eq!(telemetry.step_downs, 1);
	}

	#[test]
	fn disabled_adaptation_stays_at_baseline() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, false, 0), start);
		let mut t = start;
		for _ in 0..5 {
			for _ in 0..MIN_FRAMES_PER_STEP {
				assert_eq!(ctrl.on_frame(t), 20);
			}
			t += STEP_DOWN_WINDOW;
			assert_eq!(ctrl.on_frame(t), 20);
		}
	}

	#[test]
	fn honors_nonzero_floor() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, true, 5), start);
		let mut t = start;
		for expected in [10, 5, 5] {
			for _ in 0..MIN_FRAMES_PER_STEP {
				ctrl.on_frame(t);
			}
			t += STEP_DOWN_WINDOW;
			assert_eq!(ctrl.on_frame(t), expected);
		}
	}

	#[test]
	fn reset_restores_baseline_without_counting_loss_ramp() {
		let start = Instant::now();
		let mut ctrl = AdaptiveFecController::new(&config(20, true, 0), start);
		for _ in 0..MIN_FRAMES_PER_STEP {
			ctrl.on_frame(start);
		}
		assert_eq!(ctrl.on_frame(start + STEP_DOWN_WINDOW), 10);
		let _ = ctrl.take_summary_telemetry();

		ctrl.reset(start + STEP_DOWN_WINDOW + Duration::from_secs(1));
		assert_eq!(ctrl.current_fec_percentage(), 20);
		assert_eq!(ctrl.take_summary_telemetry().loss_ramps, 0);
	}
}
