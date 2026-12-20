use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use ferriscope::{InputEvent as SeatEvent, PenEvent, PenTool, pen_tilt};
use strum_macros::FromRepr;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;

use self::gamepad::Gamepad;
use self::gamepad::GamepadConfig;
use self::remap::{HoldToHome, HoldTransition};
use self::touch::{Pen, PenToolKind, PointerEventKind, Touch};
use crate::session::compositor::input::{CompositorInput, scroll};
use crate::session::manager::SessionShutdownReason;

use self::{
	gamepad::{GamepadBattery, GamepadInfo, GamepadMotion, GamepadTouch, GamepadUpdate},
	keyboard::Key,
	mouse::{MouseButton, MouseMoveAbsolute, MouseMoveRelative, MouseScrollHorizontal, MouseScrollVertical},
};

use crate::session::stream::control::FeedbackCommand;

pub(crate) mod gamepad;
mod keyboard;
mod mouse;
mod remap;
mod touch;

#[derive(FromRepr)]
#[repr(u32)]
enum InputEventType {
	KeyDown = 0x00000003,
	KeyUp = 0x00000004,
	MouseMoveAbsolute = 0x00000005,
	MouseMoveRelative = 0x00000007,
	MouseButtonDown = 0x00000008,
	MouseButtonUp = 0x00000009,
	MouseScrollVertical = 0x0000000A,
	MouseScrollHorizontal = 0x55000001,
	Touch = 0x55000002,
	Pen = 0x55000003,
	GamepadInfo = 0x55000004, // Called ControllerArrival in Moonlight.
	GamepadTouch = 0x55000005,
	GamepadMotion = 0x55000006,
	GamepadBattery = 0x55000007,
	GamepadUpdate = 0x0000000C,
	GamepadEnableHaptics = 0x0000000D,
	Utf8Text = 0x00000017,
}

#[derive(Debug)]
#[repr(u32)]
enum InputEvent {
	KeyDown(Key),
	KeyUp(Key),
	MouseMoveAbsolute(MouseMoveAbsolute),
	MouseMoveRelative(MouseMoveRelative),
	MouseButtonDown(MouseButton),
	MouseButtonUp(MouseButton),
	MouseScrollVertical(MouseScrollVertical),
	MouseScrollHorizontal(MouseScrollHorizontal),
	Touch(Touch),
	Pen(Pen),
	GamepadInfo(GamepadInfo),
	GamepadTouch(GamepadTouch),
	GamepadMotion(GamepadMotion),
	GamepadBattery(GamepadBattery),
	GamepadUpdate(GamepadUpdate),
	GamepadEnableHaptics,
	Utf8Text(String),
}

impl InputEvent {
	fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		if buffer.len() < 4 {
			tracing::warn!(
				"Expected control message to have at least 4 bytes, got {}",
				buffer.len()
			);
			return Err(());
		}

		let event_type = u32::from_le_bytes(buffer[..4].try_into().unwrap());
		match InputEventType::from_repr(event_type) {
			Some(InputEventType::KeyDown) => Ok(InputEvent::KeyDown(Key::from_bytes(&buffer[4..])?)),
			Some(InputEventType::KeyUp) => Ok(InputEvent::KeyUp(Key::from_bytes(&buffer[4..])?)),
			Some(InputEventType::MouseMoveAbsolute) => Ok(InputEvent::MouseMoveAbsolute(
				MouseMoveAbsolute::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseMoveRelative) => Ok(InputEvent::MouseMoveRelative(
				MouseMoveRelative::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseButtonDown) => {
				Ok(InputEvent::MouseButtonDown(MouseButton::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::MouseButtonUp) => {
				Ok(InputEvent::MouseButtonUp(MouseButton::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::MouseScrollVertical) => Ok(InputEvent::MouseScrollVertical(
				MouseScrollVertical::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::MouseScrollHorizontal) => Ok(InputEvent::MouseScrollHorizontal(
				MouseScrollHorizontal::from_bytes(&buffer[4..])?,
			)),
			Some(InputEventType::Touch) => Ok(InputEvent::Touch(Touch::from_bytes(&buffer[4..])?)),
			Some(InputEventType::Pen) => Ok(InputEvent::Pen(Pen::from_bytes(&buffer[4..])?)),
			Some(InputEventType::GamepadInfo) => Ok(InputEvent::GamepadInfo(GamepadInfo::from_bytes(&buffer[4..])?)),
			Some(InputEventType::GamepadTouch) => Ok(InputEvent::GamepadTouch(GamepadTouch::from_bytes(&buffer[4..])?)),
			Some(InputEventType::GamepadMotion) => {
				Ok(InputEvent::GamepadMotion(GamepadMotion::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadBattery) => {
				Ok(InputEvent::GamepadBattery(GamepadBattery::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadUpdate) => {
				Ok(InputEvent::GamepadUpdate(GamepadUpdate::from_bytes(&buffer[4..])?))
			},
			Some(InputEventType::GamepadEnableHaptics) => Ok(InputEvent::GamepadEnableHaptics),
			Some(InputEventType::Utf8Text) => {
				let text = String::from_utf8(buffer[4..].to_vec())
					.map_err(|e| tracing::warn!("Invalid UTF-8 in text event: {e}"))?;
				if text.is_empty() {
					tracing::warn!("Received empty text event");
					return Err(());
				}
				Ok(InputEvent::Utf8Text(text))
			},
			None => {
				tracing::warn!("Received unknown event type: {event_type}");
				Err(())
			},
		}
	}
}

/// Maximum number of non-lifecycle `GamepadUpdate` state transitions queued per
/// gamepad slot while the gamepad handler is busy. Analog-only updates (same
/// `button_flags` and `active_gamepad_mask`) coalesce in place without consuming
/// additional capacity; under button-transition saturation, the oldest queued
/// update for that slot is evicted so the latest state (including button release)
/// is never dropped.
const MAX_QUEUED_UPDATES_PER_SLOT: usize = 32;

/// Maximum number of non-lifecycle auxiliary gamepad events (touch, motion, battery)
/// queued before dropping new auxiliary events while the gamepad thread is busy.
/// Lifecycle events (`GamepadInfo`, `GamepadEnableHaptics`, and disconnect masks)
/// are bounded separately by `MAX_QUEUED_LIFECYCLE_EVENTS`.
const MAX_QUEUED_AUX_EVENTS: usize = 64;

/// Maximum number of lifecycle events (`GamepadInfo`, `GamepadEnableHaptics`,
/// disconnect masks, and `Resync` barriers) queued while the gamepad handler is
/// stalled. Must exceed the worst-case resync snapshot size (1 `Resync` + 1
/// `GamepadEnableHaptics` + 16 `GamepadInfo` = 18) so collapsing on overflow
/// always reduces the backlog strictly below the cap.
const MAX_QUEUED_LIFECYCLE_EVENTS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueKind {
	Lifecycle { reset_mask: u16 },
	Update { slot: u8 },
	Aux,
}

#[derive(Debug)]
enum GamepadQueueEvent {
	Input {
		event: InputEvent,
		feedback: mpsc::Sender<FeedbackCommand>,
	},
	/// Emitted when queued lifecycle events reach `MAX_QUEUED_LIFECYCLE_EVENTS`.
	/// The gamepad handler drops any slot whose bit is set in `reset_mask` before
	/// applying the re-enqueued snapshot of active controllers and latest inputs.
	Resync { reset_mask: u16 },
}

struct QueueEntry {
	kind: QueueKind,
	item: GamepadQueueEvent,
}

struct GamepadQueueState {
	/// Single FIFO queue preserving strict causal ordering across lifecycle events,
	/// button transitions, and auxiliary events.
	queue: VecDeque<QueueEntry>,
	/// Number of queued non-disconnect `GamepadUpdate` entries per slot (0..16).
	queued_updates: [usize; 16],
	/// Bitmask of slots currently known to be connected (set by `GamepadInfo` or
	/// active bits in `GamepadUpdate`; cleared by `0` bits in `GamepadUpdate`).
	known_slots_mask: u16,
	/// Latest `GamepadInfo` seen per connected slot, cleared on disconnect so
	/// lifecycle overflow resync can recreate active controllers cleanly.
	latest_info: [Option<(GamepadInfo, mpsc::Sender<FeedbackCommand>)>; 16],
	/// Latest active `GamepadUpdate` seen per connected slot, cleared on disconnect
	/// so lifecycle overflow resync preserves the latest input state.
	latest_update: [Option<(GamepadUpdate, mpsc::Sender<FeedbackCommand>)>; 16],
	/// Number of `QueueKind::Lifecycle` entries currently in `queue`.
	lifecycle_events: usize,
	/// Number of auxiliary (droppable) events currently in `queue`.
	aux_events: usize,
	/// Number of times lifecycle overflow triggered an explicit resync.
	resync_count: u64,
	/// Set when `InputHandler` is dropped.
	closed: bool,
}

impl GamepadQueueState {
	/// Collapse an overflowing lifecycle backlog into an explicit `Resync` barrier
	/// followed by the latest `GamepadInfo` for affected connected slots and the
	/// latest `GamepadUpdate` for active slots with pending or reset state.
	fn resync_lifecycle(
		&mut self,
		trigger_reset_mask: u16,
		trigger_update_slot: Option<usize>,
		trigger_haptics: Option<mpsc::Sender<FeedbackCommand>>,
	) {
		let mut reset_mask = trigger_reset_mask;
		let mut haptics_feedback = trigger_haptics;
		for entry in &self.queue {
			if let QueueKind::Lifecycle { reset_mask: m } = entry.kind {
				reset_mask |= m;
			}
			if haptics_feedback.is_none()
				&& let GamepadQueueEvent::Input {
					event: InputEvent::GamepadEnableHaptics,
					feedback,
				} = &entry.item
			{
				haptics_feedback = Some(feedback.clone());
			}
		}

		let mut had_pending_update = self.queued_updates.map(|count| count > 0);
		if let Some(slot) = trigger_update_slot {
			had_pending_update[slot] = true;
		}

		self.queue.clear();
		self.queued_updates = [0; 16];
		self.aux_events = 0;
		self.lifecycle_events = 0;
		self.resync_count += 1;

		tracing::warn!(
			"Gamepad lifecycle queue overflowed ({MAX_QUEUED_LIFECYCLE_EVENTS} events); collapsing backlog into explicit resync (reset_mask={reset_mask:#06x}, resync_count={})",
			self.resync_count
		);

		self.queue.push_back(QueueEntry {
			kind: QueueKind::Lifecycle { reset_mask },
			item: GamepadQueueEvent::Resync { reset_mask },
		});
		self.lifecycle_events += 1;

		if let Some(feedback) = haptics_feedback {
			self.queue.push_back(QueueEntry {
				kind: QueueKind::Lifecycle { reset_mask: 0 },
				item: GamepadQueueEvent::Input {
					event: InputEvent::GamepadEnableHaptics,
					feedback,
				},
			});
			self.lifecycle_events += 1;
		}

		for slot in 0..16 {
			let bit = 1u16 << slot;
			if (reset_mask & bit) != 0
				&& let Some((info, feedback)) = &self.latest_info[slot]
			{
				self.queue.push_back(QueueEntry {
					kind: QueueKind::Lifecycle { reset_mask: bit },
					item: GamepadQueueEvent::Input {
						event: InputEvent::GamepadInfo(info.clone()),
						feedback: feedback.clone(),
					},
				});
				self.lifecycle_events += 1;
			}
		}

		for slot in 0..16 {
			let bit = 1u16 << slot;
			if ((reset_mask & bit) != 0 || had_pending_update[slot])
				&& let Some((update, feedback)) = &self.latest_update[slot]
			{
				self.queue.push_back(QueueEntry {
					kind: QueueKind::Update { slot: slot as u8 },
					item: GamepadQueueEvent::Input {
						event: InputEvent::GamepadUpdate(update.clone()),
						feedback: feedback.clone(),
					},
				});
				self.queued_updates[slot] += 1;
			}
		}
	}
}

/// Lock-light, non-blocking queue bridging `run_control_loop` and `run_gamepad_handler`.
///
/// `push()` never awaits backpressure:
/// - Pure analog `GamepadUpdate` packets (unchanged `button_flags` and
///   `active_gamepad_mask`, with no intervening lifecycle boundary) coalesce in place.
/// - Button press/release transitions are preserved in strict FIFO order; if a slot
///   saturates `MAX_QUEUED_UPDATES_PER_SLOT`, the oldest queued update for that slot
///   is evicted so the latest state (especially button release) is never dropped.
/// - Lifecycle events (`GamepadInfo`, `GamepadEnableHaptics`, disconnect masks) preserve
///   strict ordering with surrounding updates and are bounded by `MAX_QUEUED_LIFECYCLE_EVENTS`;
///   on overflow during a stalled consumer, the backlog collapses into an explicit `Resync`
///   followed by the latest snapshot of active controllers and pending inputs.
/// - Auxiliary events (`GamepadTouch`, `GamepadMotion`, `GamepadBattery`) are bounded
///   by `MAX_QUEUED_AUX_EVENTS` without affecting `GamepadUpdate` or lifecycle events.
struct GamepadEventQueue {
	state: StdMutex<GamepadQueueState>,
	notify: Notify,
}

impl GamepadEventQueue {
	fn new() -> Arc<Self> {
		Arc::new(Self {
			state: StdMutex::new(GamepadQueueState {
				queue: VecDeque::new(),
				queued_updates: [0; 16],
				known_slots_mask: 0,
				latest_info: [const { None }; 16],
				latest_update: [const { None }; 16],
				lifecycle_events: 0,
				aux_events: 0,
				resync_count: 0,
				closed: false,
			}),
			notify: Notify::new(),
		})
	}

	fn push(&self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) {
		{
			let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
			match event {
				InputEvent::GamepadUpdate(update) => {
					let disconnected_mask = state.known_slots_mask & !update.active_gamepad_mask;
					if disconnected_mask != 0 {
						for slot in 0..16 {
							if (disconnected_mask & (1u16 << slot)) != 0 {
								state.latest_info[slot] = None;
								state.latest_update[slot] = None;
							}
						}
					}
					state.known_slots_mask = update.active_gamepad_mask;

					let active_update_slot = if (update.index as usize) < state.latest_update.len()
						&& (update.active_gamepad_mask & (1u16 << update.index)) != 0
					{
						let slot_idx = update.index as usize;
						state.latest_update[slot_idx] = Some((update.clone(), feedback.clone()));
						Some(slot_idx)
					} else {
						None
					};

					if disconnected_mask != 0 {
						if state.lifecycle_events >= MAX_QUEUED_LIFECYCLE_EVENTS {
							state.resync_lifecycle(disconnected_mask, active_update_slot, None);
						} else {
							state.lifecycle_events += 1;
							state.queue.push_back(QueueEntry {
								kind: QueueKind::Lifecycle {
									reset_mask: disconnected_mask,
								},
								item: GamepadQueueEvent::Input {
									event: InputEvent::GamepadUpdate(update),
									feedback,
								},
							});
						}
					} else if (update.index as usize) < state.queued_updates.len() {
						let slot = update.index as u8;

						// Coalesce pure analog updates in-place with the most recent queued
						// update for this slot if button flags and active mask are unchanged
						// and no lifecycle event occurred in between.
						let mut coalesce_idx = None;
						for (idx, entry) in state.queue.iter().enumerate().rev() {
							match entry.kind {
								QueueKind::Lifecycle { .. } => break,
								QueueKind::Update { slot: existing_slot } if existing_slot == slot => {
									if let GamepadQueueEvent::Input {
										event: InputEvent::GamepadUpdate(existing),
										..
									} = &entry.item
										&& existing.button_flags() == update.button_flags()
										&& existing.active_gamepad_mask == update.active_gamepad_mask
									{
										coalesce_idx = Some(idx);
									}
									break;
								},
								_ => {},
							}
						}

						if let Some(idx) = coalesce_idx {
							let entry = &mut state.queue[idx];
							entry.item = GamepadQueueEvent::Input {
								event: InputEvent::GamepadUpdate(update),
								feedback,
							};
						} else {
							let slot_idx = slot as usize;
							if state.queued_updates[slot_idx] >= MAX_QUEUED_UPDATES_PER_SLOT
								&& let Some(pos) = state.queue.iter().position(|e| e.kind == QueueKind::Update { slot })
							{
								state.queue.remove(pos);
								state.queued_updates[slot_idx] -= 1;
							}
							state.queued_updates[slot_idx] += 1;
							state.queue.push_back(QueueEntry {
								kind: QueueKind::Update { slot },
								item: GamepadQueueEvent::Input {
									event: InputEvent::GamepadUpdate(update),
									feedback,
								},
							});
						}
					} else if state.aux_events < MAX_QUEUED_AUX_EVENTS {
						state.aux_events += 1;
						state.queue.push_back(QueueEntry {
							kind: QueueKind::Aux,
							item: GamepadQueueEvent::Input {
								event: InputEvent::GamepadUpdate(update),
								feedback,
							},
						});
					}
				},
				InputEvent::GamepadInfo(info) => {
					let reset_mask = if (info.index as usize) < state.latest_info.len() {
						let idx = info.index as usize;
						state.known_slots_mask |= 1u16 << idx;
						state.latest_info[idx] = Some((info.clone(), feedback.clone()));
						1u16 << idx
					} else {
						0
					};

					if state.lifecycle_events >= MAX_QUEUED_LIFECYCLE_EVENTS {
						state.resync_lifecycle(reset_mask, None, None);
					} else {
						state.lifecycle_events += 1;
						state.queue.push_back(QueueEntry {
							kind: QueueKind::Lifecycle { reset_mask },
							item: GamepadQueueEvent::Input {
								event: InputEvent::GamepadInfo(info),
								feedback,
							},
						});
					}
				},
				InputEvent::GamepadEnableHaptics => {
					if state.lifecycle_events >= MAX_QUEUED_LIFECYCLE_EVENTS {
						state.resync_lifecycle(0, None, Some(feedback));
					} else {
						state.lifecycle_events += 1;
						state.queue.push_back(QueueEntry {
							kind: QueueKind::Lifecycle { reset_mask: 0 },
							item: GamepadQueueEvent::Input {
								event: InputEvent::GamepadEnableHaptics,
								feedback,
							},
						});
					}
				},
				aux_event => {
					if state.aux_events < MAX_QUEUED_AUX_EVENTS {
						state.aux_events += 1;
						state.queue.push_back(QueueEntry {
							kind: QueueKind::Aux,
							item: GamepadQueueEvent::Input {
								event: aux_event,
								feedback,
							},
						});
					} else {
						tracing::trace!("Dropping auxiliary gamepad event while gamepad handler is busy");
					}
				},
			}
		}
		self.notify.notify_one();
	}

	fn close(&self) {
		{
			let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
			state.closed = true;
		}
		self.notify.notify_one();
	}

	fn try_pop(&self) -> Option<GamepadQueueEvent> {
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let entry = state.queue.pop_front()?;
		match entry.kind {
			QueueKind::Lifecycle { .. } => {
				state.lifecycle_events = state.lifecycle_events.saturating_sub(1);
			},
			QueueKind::Update { slot } => {
				state.queued_updates[slot as usize] = state.queued_updates[slot as usize].saturating_sub(1);
			},
			QueueKind::Aux => {
				state.aux_events = state.aux_events.saturating_sub(1);
			},
		}
		Some(entry.item)
	}

	async fn recv(&self) -> Option<GamepadQueueEvent> {
		loop {
			// Register interest before checking the queue so no wakeup is lost.
			let notified = self.notify.notified();
			if let Some(item) = self.try_pop() {
				return Some(item);
			}
			if self.state.lock().unwrap_or_else(|e| e.into_inner()).closed {
				return None;
			}
			notified.await;
		}
	}

	#[cfg(test)]
	fn len(&self) -> usize {
		self.state.lock().unwrap_or_else(|e| e.into_inner()).queue.len()
	}

	#[cfg(test)]
	fn lifecycle_len(&self) -> usize {
		self.state.lock().unwrap_or_else(|e| e.into_inner()).lifecycle_events
	}

	#[cfg(test)]
	fn resync_count(&self) -> u64 {
		self.state.lock().unwrap_or_else(|e| e.into_inner()).resync_count
	}
}

pub(crate) struct InputHandler {
	compositor: CompositorInput,
	gamepad_queue: Arc<GamepadEventQueue>,
}

impl Drop for InputHandler {
	fn drop(&mut self) {
		self.gamepad_queue.close();
	}
}

impl InputHandler {
	pub fn new(
		compositor: CompositorInput,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
	) -> Result<Self, ()> {
		let gamepad_queue = GamepadEventQueue::new();
		let queue_for_thread = Arc::clone(&gamepad_queue);

		std::thread::spawn(move || {
			let rt = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("Failed to create tokio runtime for input handler");

			rt.block_on(async move {
				let local = tokio::task::LocalSet::new();
				local
					.run_until(async move {
						run_gamepad_handler(queue_for_thread, stop_session_manager, gamepad_config).await;
					})
					.await;
			});
		});

		Ok(Self {
			compositor,
			gamepad_queue,
		})
	}

	fn handle_input(&self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		match event {
			InputEvent::KeyDown(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Pressing key: {key:?} (keycode: {code})");
					self.compositor.send(SeatEvent::Key { code, pressed: true });
				}
			},
			InputEvent::KeyUp(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Releasing key: {key:?} (keycode: {code})");
					self.compositor.send(SeatEvent::Key { code, pressed: false });
				}
			},
			InputEvent::MouseMoveAbsolute(event) => {
				tracing::trace!("Absolute mouse movement: {event:?}");
				self.compositor.send(self.compositor.pointer_motion(
					event.x,
					event.y,
					event.screen_width,
					event.screen_height,
				));
			},
			InputEvent::MouseMoveRelative(event) => {
				tracing::trace!("Moving mouse relative: {event:?}");
				self.compositor.send(SeatEvent::PointerMotionDelta {
					dx: f64::from(event.x),
					dy: f64::from(event.y),
				});
			},
			InputEvent::MouseButtonDown(button) => {
				tracing::trace!("Pressing mouse button: {button:?}");
				let code: u32 = button.into();
				self.compositor.send(SeatEvent::PointerButton { code, pressed: true });
			},
			InputEvent::MouseButtonUp(button) => {
				tracing::trace!("Releasing mouse button: {button:?}");
				let code: u32 = button.into();
				self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
			},
			InputEvent::MouseScrollVertical(event) => {
				tracing::trace!("Scrolling vertically: {event:?}");
				self.compositor.send(scroll(event.amount, false));
			},
			InputEvent::MouseScrollHorizontal(event) => {
				tracing::trace!("Scrolling horizontally: {event:?}");
				self.compositor.send(scroll(event.amount, true));
			},
			InputEvent::Touch(event) => {
				tracing::trace!("Touch input: {event:?}");
				let slot = event.pointer_id;
				let (x, y) = self.compositor.touch_point(event.x, event.y);
				let seat_event = match event.event_kind {
					PointerEventKind::Down => Some(SeatEvent::TouchDown { slot, x, y }),
					PointerEventKind::Move => Some(SeatEvent::TouchMotion { slot, x, y }),
					PointerEventKind::Up | PointerEventKind::Cancel => Some(SeatEvent::TouchUp { slot }),
					PointerEventKind::CancelAll => Some(SeatEvent::TouchCancel),
					PointerEventKind::Hover | PointerEventKind::ButtonOnly | PointerEventKind::HoverLeave => None,
				};
				if let Some(seat_event) = seat_event {
					self.compositor.send_touch(seat_event);
				}
			},
			InputEvent::Pen(event) => {
				tracing::trace!("Pen input: {event:?}");
				self.compositor.send(pen_event(&self.compositor, &event));
			},
			InputEvent::Utf8Text(text) => {
				tracing::trace!("Typing clipboard text.");
				self.compositor.send(SeatEvent::Text(text));
			},
			// Gamepad events: forward to gamepad handler thread without awaiting backpressure.
			gamepad_event => {
				self.gamepad_queue.push(gamepad_event, feedback);
			},
		}
		Ok(())
	}

	pub fn handle_raw_input(&self, event: &[u8], feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let event = InputEvent::from_bytes(event)?;
		self.handle_input(event, feedback)
	}
}

/// Per-gamepad slot holding the inputtino wrapper, remap state, and rumble tracking.
struct GamepadSlot {
	/// The underlying inputtino joypad.
	gamepad: Gamepad,

	/// Hold-to-Home button remap state machine.
	remap: HoldToHome,

	/// Channel to send feedback commands (rumble, LED, trigger effects, motion)
	/// back to the client.
	feedback_tx: mpsc::Sender<FeedbackCommand>,

	/// Gamepad index assigned by the client (0-15).
	index: u8,

	/// Wakes the timer task when a new hold-to-Home deadline is set.
	timer_wake: Arc<Notify>,

	/// Rumble intensity for the hold-to-Home activation pulse (0.0-1.0).
	home_rumble_intensity: f64,

	/// Duration of the hold-to-Home activation rumble pulse.
	home_rumble_duration: Duration,

	/// Instant at which the hold-to-Home rumble pulse should be turned off,
	/// or `None` if no pulse is active.
	home_rumble_off_at: Option<Instant>,
}

impl GamepadSlot {
	async fn new(
		info: &GamepadInfo,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
	) -> Result<Self, ()> {
		let gamepad = Gamepad::new(info, feedback_tx.clone()).await?;
		Ok(Self {
			gamepad,
			remap: HoldToHome::new(config),
			feedback_tx,
			index: info.index,
			timer_wake,
			home_rumble_intensity: config.home_button.rumble_intensity,
			home_rumble_duration: Duration::from_millis(config.home_button.rumble_duration_ms),
			home_rumble_off_at: None,
		})
	}

	/// Apply button flags through the remap layer. Returns any transition.
	fn apply_buttons(&mut self, flags: u32, now: Instant) -> HoldTransition {
		let (remapped, transition) = self.remap.apply(flags, now);
		self.gamepad.set_pressed(remapped);
		self.check_rumble(now);
		// Wake the timer task so it can pick up any new deadline.
		self.timer_wake.notify_one();
		self.maybe_fire_rumble(transition, now)
	}

	/// Advance the remap state machine using internally tracked button state.
	fn advance(&mut self, now: Instant) -> HoldTransition {
		self.check_rumble(now);
		let (remapped, transition) = self.remap.advance(now);
		self.gamepad.set_pressed(remapped);
		self.maybe_fire_rumble(transition, now)
	}

	/// The next time at which `advance()` should be called, or `None`.
	/// Includes both remap deadlines and the rumble turn-off deadline.
	fn next_deadline(&self) -> Option<Instant> {
		let remap = self.remap.next_deadline();
		let rumble = self.home_rumble_off_at;
		match (remap, rumble) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(Some(a), None) => Some(a),
			(None, Some(b)) => Some(b),
			(None, None) => None,
		}
	}

	fn check_rumble(&mut self, now: Instant) {
		if let Some(off_at) = self.home_rumble_off_at
			&& now >= off_at
		{
			self.send_rumble(0, 0);
			self.home_rumble_off_at = None;
		}
	}

	fn maybe_fire_rumble(&mut self, transition: HoldTransition, now: Instant) -> HoldTransition {
		if transition == HoldTransition::HomeActivated
			&& self.home_rumble_off_at.is_none()
			&& self.home_rumble_intensity > 0.0
			&& !self.home_rumble_duration.is_zero()
		{
			let intensity = (self.home_rumble_intensity * u16::MAX as f64) as u16;
			self.send_rumble(intensity, intensity);
			self.home_rumble_off_at = Some(now + self.home_rumble_duration);
		}
		transition
	}

	fn send_rumble(&self, low_frequency: u16, high_frequency: u16) {
		let _ = self.feedback_tx.try_send(FeedbackCommand::Rumble(
			crate::session::stream::control::feedback::RumbleCommand {
				id: self.index as u16,
				low_frequency,
				high_frequency,
			},
		));
	}
}

async fn run_gamepad_handler(
	gamepad_queue: Arc<GamepadEventQueue>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	gamepad_config: GamepadConfig,
) {
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::InputHandlerStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	let gamepads = Arc::new(Mutex::new([const { None }; 16]));
	let timer_wake = Arc::new(Notify::new());

	// Spawn a timer task that advances gamepads with pending deadlines.
	let gamepads_timer = gamepads.clone();
	let timer_wake_for_timer = timer_wake.clone();
	tokio::task::spawn_local(run_timer_task(gamepads_timer, timer_wake_for_timer));

	while let Ok(Some(item)) = stop_session_manager.wrap_cancel(gamepad_queue.recv()).await {
		let (command, feedback_tx) = match item {
			GamepadQueueEvent::Resync { reset_mask } => {
				let mut gamepads = gamepads.lock().await;
				for (i, slot) in gamepads.iter_mut().enumerate() {
					if (reset_mask & (1u16 << i)) != 0 && slot.take().is_some() {
						tracing::warn!("Gamepad {} reset due to lifecycle queue overflow resync.", i);
					}
				}
				continue;
			},
			GamepadQueueEvent::Input { event, feedback } => (event, feedback),
		};
		match command {
			InputEvent::GamepadInfo(gamepad) => {
				tracing::debug!("Gamepad info: {gamepad:?}");
				let idx = gamepad.index as usize;
				if idx >= 16 {
					tracing::warn!(
						"Received info for gamepad {}, but we only have 16 slots.",
						gamepad.index
					);
					continue;
				}

				let needs_create = {
					let gamepads = gamepads.lock().await;
					gamepads[idx].is_none()
				};

				if needs_create
					&& let Ok(new_slot) =
						GamepadSlot::new(&gamepad, feedback_tx, &gamepad_config, timer_wake.clone()).await
				{
					let mut gamepads = gamepads.lock().await;
					gamepads[idx] = Some(new_slot);
					tracing::info!("Gamepad {} connected.", gamepad.index);
				}
			},
			InputEvent::GamepadTouch(gamepad_touch) => {
				tracing::trace!("Gamepad touch: {gamepad_touch:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_touch.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received touch for gamepad {}, but we only have {} gamepads.",
						gamepad_touch.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_touch.index as usize].as_mut() {
					Some(slot) => slot.gamepad.touch(&gamepad_touch),
					None => tracing::warn!(
						"Received touch for gamepad {}, but no gamepad is connected.",
						gamepad_touch.index
					),
				}
			},
			InputEvent::GamepadMotion(gamepad_motion) => {
				tracing::trace!("Gamepad motion: {gamepad_motion:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_motion.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received motion for gamepad {}, but we only have {} gamepads.",
						gamepad_motion.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_motion.index as usize].as_mut() {
					Some(slot) => slot.gamepad.set_motion(&gamepad_motion),
					None => tracing::warn!(
						"Received motion for gamepad {}, but no gamepad is connected.",
						gamepad_motion.index
					),
				}
			},
			InputEvent::GamepadBattery(gamepad_battery) => {
				tracing::trace!("Gamepad battery: {gamepad_battery:?}");
				let mut gamepads = gamepads.lock().await;
				if gamepad_battery.index as usize >= gamepads.len() {
					tracing::warn!(
						"Received battery for gamepad {}, but we only have {} gamepads.",
						gamepad_battery.index,
						gamepads.len()
					);
					continue;
				}

				match gamepads[gamepad_battery.index as usize].as_mut() {
					Some(slot) => slot.gamepad.set_battery(&gamepad_battery),
					None => tracing::warn!(
						"Received battery for gamepad {}, but no gamepad is connected.",
						gamepad_battery.index
					),
				}
			},
			InputEvent::GamepadUpdate(gamepad_update) => {
				tracing::trace!("Gamepad update: {gamepad_update:?}");
				let idx = gamepad_update.index as usize;
				if idx >= 16 {
					tracing::warn!(
						"Received update for gamepad {}, but we only have 16 gamepads.",
						gamepad_update.index
					);
					continue;
				}

				// Some clients (e.g. Moonlight Android OSC) send GamepadUpdate without a
				// preceding GamepadInfo. Auto-create a default gamepad in that case.
				let needs_create = {
					let gamepads = gamepads.lock().await;
					gamepads[idx].is_none() && gamepad_update.active_gamepad_mask & (1 << gamepad_update.index) != 0
				};

				if needs_create {
					tracing::debug!(
						"Received update for gamepad {} before arrival, auto-creating default gamepad.",
						gamepad_update.index
					);
					let synthetic_info = GamepadInfo::default_for_index(gamepad_update.index as u8);
					if let Ok(new_slot) = GamepadSlot::new(
						&synthetic_info,
						feedback_tx.clone(),
						&gamepad_config,
						timer_wake.clone(),
					)
					.await
					{
						let mut gamepads = gamepads.lock().await;
						gamepads[idx] = Some(new_slot);
					}
				}

				let mut gamepads = gamepads.lock().await;
				match gamepads[idx].as_mut() {
					Some(slot) => {
						let now = Instant::now();
						slot.apply_buttons(gamepad_update.button_flags(), now);
						slot.gamepad.apply_update(&gamepad_update);
					},
					None => tracing::warn!(
						"Received update for gamepad {}, but no gamepad is connected.",
						gamepad_update.index
					),
				}

				// Disconnect gamepads that are no longer active. The remap state is
				// owned by the GamepadSlot, so dropping it resets the hold-to-Home state.
				for (i, slot) in gamepads.iter_mut().enumerate() {
					if slot.is_some() && gamepad_update.active_gamepad_mask & (1 << i) == 0 {
						tracing::debug!("Gamepad {} disconnected.", i);
						*slot = None;
					}
				}
			},
			InputEvent::GamepadEnableHaptics => {
				tracing::debug!("Received request to enable haptics on gamepads.");
				// We don't actually need to do anything.
			},
			_ => {
				tracing::warn!("Gamepad handler received unexpected non-gamepad event.");
			},
		}
	}

	tracing::debug!("Input handler stopped.");
}

async fn run_timer_task(gamepads: Arc<Mutex<[Option<GamepadSlot>; 16]>>, wake: Arc<Notify>) {
	loop {
		// Find the soonest deadline across all gamepads.
		let next_deadline = {
			let gamepads = gamepads.lock().await;
			gamepads
				.iter()
				.filter_map(|s| s.as_ref().and_then(|s| s.next_deadline()))
				.min()
		};

		let timer = async {
			match next_deadline {
				Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
				None => std::future::pending::<()>().await,
			}
		};

		tokio::select! {
			_ = timer => {},
			_ = wake.notified() => {},
		}

		// Advance any gamepad whose deadline has passed.
		let now = Instant::now();
		let mut gamepads = gamepads.lock().await;
		for slot in gamepads.iter_mut().flatten() {
			if slot.next_deadline().is_some_and(|d| now >= d) {
				slot.advance(now);
			}
		}
	}
}

/// Moonlight's "rotation unknown" value (`LI_ROT_UNKNOWN`).
const PEN_ROTATION_UNKNOWN: u16 = 0xFFFF;
/// Moonlight's "tilt unknown" value (`LI_TILT_UNKNOWN`).
const PEN_TILT_UNKNOWN: u8 = 0xFF;

/// A Moonlight pen event as the compositor seat's pen event.
///
/// Hover reports the distance and a touching pen (down, move) the pressure,
/// both in `0..=1`; a lifted pen (up) reports neither. Cancel and leaving
/// hover range end the pen's proximity.
fn pen_event(compositor: &CompositorInput, pen: &Pen) -> SeatEvent {
	let buttons = u32::from(pen.buttons);
	let kind = match pen.event_kind {
		PointerEventKind::Cancel | PointerEventKind::HoverLeave | PointerEventKind::CancelAll => {
			return SeatEvent::PenLeave;
		},
		PointerEventKind::ButtonOnly => return SeatEvent::PenButtons { buttons },
		kind @ (PointerEventKind::Hover | PointerEventKind::Down | PointerEventKind::Up | PointerEventKind::Move) => {
			kind
		},
	};
	let (x, y) = compositor.touch_point(pen.x, pen.y);
	let contact = matches!(kind, PointerEventKind::Down | PointerEventKind::Move);
	let value = f64::from(pen.pressure_or_distance);
	let tilt = (pen.rotation != PEN_ROTATION_UNKNOWN && pen.tilt != PEN_TILT_UNKNOWN)
		.then(|| pen_tilt(f64::from(pen.rotation), f64::from(pen.tilt)));
	SeatEvent::Pen(PenEvent {
		tool: match pen.tool_kind {
			PenToolKind::Eraser => PenTool::Eraser,
			PenToolKind::Pen | PenToolKind::Unknown => PenTool::Pen,
		},
		x,
		y,
		contact,
		pressure: contact.then_some(value),
		distance: (kind == PointerEventKind::Hover).then_some(value),
		tilt,
		buttons,
	})
}

#[cfg(test)]
mod tests {
	use super::InputEvent;

	#[test]
	fn parses_utf8_text_event() {
		let payload = [0x17, 0x00, 0x00, 0x00, b'h', b'e', b'y'];
		assert!(matches!(
			InputEvent::from_bytes(&payload),
			Ok(InputEvent::Utf8Text(text)) if text == "hey"
		));
	}

	#[test]
	fn rejects_empty_utf8_text_event() {
		let payload = [0x17, 0x00, 0x00, 0x00];
		assert!(InputEvent::from_bytes(&payload).is_err());
	}

	fn pen(event_kind: super::PointerEventKind, tool_kind: super::PenToolKind) -> super::Pen {
		super::Pen {
			event_kind,
			tool_kind,
			buttons: 0b10,
			x: 0.5,
			y: 0.25,
			pressure_or_distance: 0.75,
			rotation: 90,
			tilt: 30,
		}
	}

	#[test]
	fn pen_contact_carries_pressure_and_output_coordinates() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let SeatEvent::Pen(event) = super::pen_event(&compositor, &pen(PointerEventKind::Move, PenToolKind::Pen))
		else {
			panic!("expected a pen event");
		};
		assert_eq!((event.x, event.y), (960.0, 270.0));
		assert!(event.contact);
		assert_eq!(event.pressure, Some(0.75));
		assert_eq!(event.distance, None);
		assert_eq!(event.buttons, 0b10);
		let (tx, ty) = event.tilt.expect("rotation and tilt are known");
		assert!((tx - 30.0).abs() < 1e-9 && ty.abs() < 1e-9);
	}

	#[test]
	fn pen_hover_carries_distance_and_unknown_tilt_is_none() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let mut hover = pen(PointerEventKind::Hover, PenToolKind::Eraser);
		hover.tilt = super::PEN_TILT_UNKNOWN;
		let SeatEvent::Pen(event) = super::pen_event(&compositor, &hover) else {
			panic!("expected a pen event");
		};
		assert_eq!(event.tool, ferriscope::PenTool::Eraser);
		assert!(!event.contact);
		assert_eq!((event.pressure, event.distance), (None, Some(0.75)));
		assert_eq!(event.tilt, None);
	}

	#[test]
	fn pen_lift_buttons_and_leave_map_to_their_events() {
		use super::{PenToolKind, PointerEventKind, SeatEvent};
		let compositor = super::CompositorInput::new(1920, 1080);
		let SeatEvent::Pen(up) = super::pen_event(&compositor, &pen(PointerEventKind::Up, PenToolKind::Pen)) else {
			panic!("expected a pen event");
		};
		assert!(!up.contact);
		assert_eq!((up.pressure, up.distance), (None, None));
		assert_eq!(
			super::pen_event(&compositor, &pen(PointerEventKind::ButtonOnly, PenToolKind::Pen)),
			SeatEvent::PenButtons { buttons: 0b10 }
		);
		for kind in [
			PointerEventKind::Cancel,
			PointerEventKind::HoverLeave,
			PointerEventKind::CancelAll,
		] {
			assert_eq!(
				super::pen_event(&compositor, &pen(kind, PenToolKind::Pen)),
				SeatEvent::PenLeave
			);
		}
	}

	fn make_gamepad_update(index: u16, active_mask: u16, button_flags: u32, lx: i16) -> super::GamepadUpdate {
		let mut buf = [0u8; 26];
		buf[2..4].copy_from_slice(&index.to_le_bytes());
		buf[4..6].copy_from_slice(&active_mask.to_le_bytes());
		buf[8..10].copy_from_slice(&(button_flags as u16).to_le_bytes());
		buf[12..14].copy_from_slice(&lx.to_le_bytes());
		buf[22..24].copy_from_slice(&((button_flags >> 16) as u16).to_le_bytes());
		super::GamepadUpdate::from_bytes(&buf).unwrap()
	}

	fn make_gamepad_motion(index: u8) -> super::GamepadMotion {
		let mut buf = [0u8; 16];
		buf[0] = index;
		buf[1] = 1; // ACCELERATION
		super::GamepadMotion::from_bytes(&buf).unwrap()
	}

	fn pop_input(queue: &super::GamepadEventQueue) -> Option<InputEvent> {
		match queue.try_pop()? {
			super::GamepadQueueEvent::Input { event, .. } => Some(event),
			super::GamepadQueueEvent::Resync { reset_mask } => {
				panic!("unexpected lifecycle resync (reset_mask={reset_mask:#06x})")
			},
		}
	}

	#[test]
	fn gamepad_queue_coalesces_500hz_analog_burst_and_preserves_lifecycle_order() {
		use super::{GamepadEventQueue, GamepadInfo, InputEvent};
		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		// Simulate GamepadInfo followed by a 500 Hz burst of 200 analog-only updates.
		queue.push(
			InputEvent::GamepadInfo(GamepadInfo::default_for_index(0)),
			fb_tx.clone(),
		);
		for i in 0..200i16 {
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0, i)),
				fb_tx.clone(),
			);
		}

		// GamepadInfo must arrive first, followed by only the latest coalesced GamepadUpdate.
		let first = pop_input(&queue).expect("GamepadInfo must be preserved");
		assert!(matches!(first, InputEvent::GamepadInfo(info) if info.index == 0));

		let second = pop_input(&queue).expect("latest GamepadUpdate must be preserved");
		assert!(matches!(
			second,
			InputEvent::GamepadUpdate(u) if u.index == 0 && u.active_gamepad_mask == 0b1 && u.left_stick().0 == 199
		));
		assert!(queue.try_pop().is_none(), "stale analog updates should have coalesced");

		// Now simulate an active update, a disconnect mask, reconnect GamepadInfo, and a new update.
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0x01, 10)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b0, 0, 0)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadInfo(GamepadInfo::default_for_index(0)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0x10, 42)),
			fb_tx.clone(),
		);

		let e0 = pop_input(&queue).expect("pre-disconnect update must stay before disconnect");
		assert!(matches!(e0, InputEvent::GamepadUpdate(u) if u.button_flags() == 0x01 && u.left_stick().0 == 10));
		let e1 = pop_input(&queue).expect("disconnect update must be preserved");
		assert!(matches!(e1, InputEvent::GamepadUpdate(u) if u.active_gamepad_mask == 0b0));
		let e2 = pop_input(&queue).expect("reconnect GamepadInfo must be preserved");
		assert!(matches!(e2, InputEvent::GamepadInfo(info) if info.index == 0));
		let e3 = pop_input(&queue).expect("post-reconnect update must be preserved");
		assert!(matches!(e3, InputEvent::GamepadUpdate(u) if u.button_flags() == 0x10 && u.left_stick().0 == 42));
		assert!(queue.try_pop().is_none());
	}

	#[test]
	fn gamepad_queue_preserves_button_press_and_release_ordering_during_analog_burst() {
		use super::{GamepadEventQueue, InputEvent};
		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		// Rapid tap (press A, analog burst while held, release A, analog burst after release).
		const BTN_A: u32 = 0x1000;
		for lx in 1..=50i16 {
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, BTN_A, lx)),
				fb_tx.clone(),
			);
		}
		for lx in 51..=100i16 {
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0, lx)),
				fb_tx.clone(),
			);
		}

		let press = pop_input(&queue).expect("button press must not be overwritten by release");
		assert!(matches!(
			press,
			InputEvent::GamepadUpdate(u) if u.button_flags() == BTN_A && u.left_stick().0 == 50
		));

		let release = pop_input(&queue).expect("button release must be preserved in order");
		assert!(matches!(
			release,
			InputEvent::GamepadUpdate(u) if u.button_flags() == 0 && u.left_stick().0 == 100
		));
		assert!(queue.try_pop().is_none());
	}

	#[test]
	fn gamepad_queue_preserves_final_button_release_and_ordering_under_saturation() {
		use super::{GamepadEventQueue, InputEvent, MAX_QUEUED_UPDATES_PER_SLOT};
		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		// Saturate slot 0 with 500 alternating press/release transitions, ending with release (0).
		const BTN_A: u32 = 0x1000;
		for seq in 0..500i16 {
			let flags = if seq % 2 == 0 { BTN_A } else { 0 };
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, flags, seq)),
				fb_tx.clone(),
			);
		}

		let mut drained = Vec::new();
		while let Some(event) = pop_input(&queue) {
			match event {
				InputEvent::GamepadUpdate(u) => drained.push((u.button_flags(), u.left_stick().0)),
				other => panic!("unexpected event: {other:?}"),
			}
		}

		assert_eq!(
			drained.len(),
			MAX_QUEUED_UPDATES_PER_SLOT,
			"slot queue must remain bounded under saturation"
		);
		// Surviving transitions must be in strict chronological order.
		for pair in drained.windows(2) {
			assert!(pair[0].1 < pair[1].1, "updates must stay strictly ordered: {pair:?}");
		}
		// Final state must be the last update (seq=499, button released).
		assert_eq!(
			drained.last().copied(),
			Some((0, 499)),
			"final button release must never be dropped under saturation"
		);
	}

	#[test]
	fn gamepad_queue_preserves_ordering_under_aux_saturation_and_multi_slot_bursts() {
		use super::{GamepadEventQueue, GamepadInfo, InputEvent, MAX_QUEUED_AUX_EVENTS};
		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		const BTN_A: u32 = 0x1000;
		const BTN_B: u32 = 0x2000;

		// Flood auxiliary motion events while interleaving multi-slot lifecycle and button transitions.
		for _ in 0..100 {
			queue.push(InputEvent::GamepadMotion(make_gamepad_motion(0)), fb_tx.clone());
		}
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, BTN_A, 1)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadInfo(GamepadInfo::default_for_index(1)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(1, 0b11, BTN_B, 2)),
			fb_tx.clone(),
		);
		for _ in 0..100 {
			queue.push(InputEvent::GamepadMotion(make_gamepad_motion(1)), fb_tx.clone());
		}
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b11, 0, 3)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(1, 0b11, 0, 4)),
			fb_tx.clone(),
		);

		let mut aux_count = 0usize;
		let mut ordered_non_aux = Vec::new();
		while let Some(event) = pop_input(&queue) {
			match event {
				InputEvent::GamepadMotion(_) => aux_count += 1,
				InputEvent::GamepadInfo(info) => ordered_non_aux.push(format!("info:{}", info.index)),
				InputEvent::GamepadUpdate(u) => {
					ordered_non_aux.push(format!("upd:{}:{:#x}:{}", u.index, u.button_flags(), u.left_stick().0));
				},
				other => panic!("unexpected event: {other:?}"),
			}
		}

		assert_eq!(aux_count, MAX_QUEUED_AUX_EVENTS);
		assert_eq!(
			ordered_non_aux,
			vec![
				"upd:0:0x1000:1",
				"info:1",
				"upd:1:0x2000:2",
				"upd:0:0x0:3",
				"upd:1:0x0:4",
			],
			"lifecycle and button press/release events must preserve exact causal order under aux saturation"
		);
	}

	#[tokio::test]
	async fn gamepad_queue_push_is_nonblocking_while_consumer_is_stalled() {
		use super::{GamepadEventQueue, GamepadQueueEvent, InputEvent};
		use std::time::{Duration, Instant};

		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);
		let consumer_queue = std::sync::Arc::clone(&queue);

		// Simulate gamepad handler stalled for 50ms (e.g. Gamepad::new / uinput creation).
		let consumer = tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(50)).await;
			let mut last_release = None;
			while let Some(item) = consumer_queue.recv().await {
				if let GamepadQueueEvent::Input {
					event: InputEvent::GamepadUpdate(u),
					..
				} = item
				{
					last_release = Some((u.button_flags(), u.left_stick().0));
				}
			}
			last_release
		});

		// Push a 500-event burst ending in button release while the consumer is stalled.
		const BTN_A: u32 = 0x1000;
		let start = Instant::now();
		for i in 0..499i16 {
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, BTN_A, i)),
				fb_tx.clone(),
			);
		}
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0, 499)),
			fb_tx.clone(),
		);
		let push_elapsed = start.elapsed();
		queue.close();

		assert!(
			push_elapsed < Duration::from_millis(10),
			"pushing 500 gamepad updates during a 50ms consumer stall took {push_elapsed:?}; expected non-blocking dispatch"
		);

		let final_state = consumer.await.unwrap();
		assert_eq!(
			final_state,
			Some((0, 499)),
			"consumer must observe the final button release after unblocking"
		);
	}

	#[tokio::test]
	async fn gamepad_queue_bounds_lifecycle_backlog_and_resyncs_during_stalled_consumer_reconnect_cycles() {
		use super::{
			GamepadEventQueue, GamepadInfo, GamepadQueueEvent, InputEvent, MAX_QUEUED_AUX_EVENTS,
			MAX_QUEUED_LIFECYCLE_EVENTS, MAX_QUEUED_UPDATES_PER_SLOT,
		};
		use std::time::{Duration, Instant};

		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);
		let consumer_queue = std::sync::Arc::clone(&queue);

		// Simulate gamepad handler stalled for 50ms while repeated disconnect/reconnect cycles arrive.
		let consumer = tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(50)).await;
			let mut drained_count = 0usize;
			let mut resync_masks = Vec::new();
			let mut slot0_connected = false;
			let mut last_state = None;

			while let Some(item) = consumer_queue.recv().await {
				drained_count += 1;
				match item {
					GamepadQueueEvent::Resync { reset_mask } => {
						resync_masks.push(reset_mask);
						if (reset_mask & 0b1) != 0 {
							slot0_connected = false;
						}
					},
					GamepadQueueEvent::Input { event, .. } => match event {
						InputEvent::GamepadInfo(info) if info.index == 0 => {
							slot0_connected = true;
						},
						InputEvent::GamepadUpdate(u) => {
							if u.index == 0 && (u.active_gamepad_mask & 0b1) != 0 {
								slot0_connected = true;
								last_state = Some((u.button_flags(), u.left_stick().0));
							}
							if (u.active_gamepad_mask & 0b1) == 0 {
								slot0_connected = false;
							}
						},
						_ => {},
					},
				}
			}

			(drained_count, resync_masks, slot0_connected, last_state)
		});

		const BTN_A: u32 = 0x1000;
		let max_expected_len = MAX_QUEUED_LIFECYCLE_EVENTS + MAX_QUEUED_UPDATES_PER_SLOT + MAX_QUEUED_AUX_EVENTS;
		let start = Instant::now();
		for cycle in 0..200i16 {
			queue.push(
				InputEvent::GamepadInfo(GamepadInfo::default_for_index(0)),
				fb_tx.clone(),
			);
			queue.push(InputEvent::GamepadEnableHaptics, fb_tx.clone());
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, BTN_A, cycle)),
				fb_tx.clone(),
			);
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0b0, 0, 0)),
				fb_tx.clone(),
			);

			assert!(
				queue.lifecycle_len() <= MAX_QUEUED_LIFECYCLE_EVENTS,
				"lifecycle backlog exceeded cap at cycle {cycle}: {}",
				queue.lifecycle_len()
			);
			assert!(
				queue.len() <= max_expected_len,
				"total queue length exceeded bound at cycle {cycle}: {}",
				queue.len()
			);
		}

		// Final reconnect + button press + button release that must arrive promptly after unblocking.
		queue.push(
			InputEvent::GamepadInfo(GamepadInfo::default_for_index(0)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, BTN_A, 998)),
			fb_tx.clone(),
		);
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b1, 0, 999)),
			fb_tx.clone(),
		);
		let push_elapsed = start.elapsed();
		let resync_count = queue.resync_count();
		queue.close();

		assert!(
			push_elapsed < Duration::from_millis(20),
			"pushing 200 reconnect cycles during a 50ms stall took {push_elapsed:?}; expected non-blocking dispatch"
		);
		assert!(
			resync_count > 0,
			"repeated reconnect cycles must trigger explicit lifecycle overflow resync"
		);

		let (drained_count, resync_masks, slot0_connected, last_state) = consumer.await.unwrap();
		assert!(
			drained_count <= max_expected_len,
			"consumer should drain a bounded backlog after resync, got {drained_count} items"
		);
		assert!(
			resync_masks.iter().any(|&m| (m & 0b1) != 0),
			"consumer must observe an explicit Resync covering slot 0: {resync_masks:?}"
		);
		assert!(slot0_connected, "slot 0 must end connected after final reconnect");
		assert_eq!(
			last_state,
			Some((0, 999)),
			"consumer must observe the final button release after reconnect storm"
		);
	}

	#[test]
	fn gamepad_queue_lifecycle_resync_preserves_unaffected_slot_and_handles_final_disconnect() {
		use super::{GamepadEventQueue, GamepadInfo, GamepadQueueEvent, InputEvent, MAX_QUEUED_LIFECYCLE_EVENTS};

		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);
		const BTN_A: u32 = 0x1000;

		// Slot 0 connects and is already consumed before the stall begins.
		queue.push(
			InputEvent::GamepadInfo(GamepadInfo::default_for_index(0)),
			fb_tx.clone(),
		);
		assert!(matches!(
			pop_input(&queue),
			Some(InputEvent::GamepadInfo(info)) if info.index == 0
		));

		// Consumer stalls: slot 0 sends an active update, while slot 1 flaps 100 times
		// and ends disconnected (active_mask = 0b01).
		queue.push(
			InputEvent::GamepadUpdate(make_gamepad_update(0, 0b01, BTN_A, 77)),
			fb_tx.clone(),
		);
		for seq in 0..100i16 {
			queue.push(
				InputEvent::GamepadInfo(GamepadInfo::default_for_index(1)),
				fb_tx.clone(),
			);
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0b11, BTN_A, seq)),
				fb_tx.clone(),
			);
			queue.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0b01, 0, 0)),
				fb_tx.clone(),
			);
		}

		assert!(queue.resync_count() > 0);
		assert!(queue.lifecycle_len() <= MAX_QUEUED_LIFECYCLE_EVENTS);

		let mut saw_resync = false;
		let mut slot0_resynced = false;
		let mut slot1_resynced = false;
		let mut slot0_last_update = None;
		let mut slot1_connected = false;

		while let Some(item) = queue.try_pop() {
			match item {
				GamepadQueueEvent::Resync { reset_mask } => {
					saw_resync = true;
					slot0_resynced |= (reset_mask & 0b01) != 0;
					slot1_resynced |= (reset_mask & 0b10) != 0;
					if (reset_mask & 0b10) != 0 {
						slot1_connected = false;
					}
				},
				GamepadQueueEvent::Input { event, .. } => match event {
					InputEvent::GamepadInfo(info) if info.index == 1 => {
						slot1_connected = true;
					},
					InputEvent::GamepadUpdate(u) => {
						if u.index == 0 {
							slot0_last_update = Some((u.button_flags(), u.left_stick().0));
						}
						if (u.active_gamepad_mask & 0b10) == 0 {
							slot1_connected = false;
						}
					},
					_ => {},
				},
			}
		}

		assert!(saw_resync, "slot 1 reconnect storm must emit Resync");
		assert!(!slot0_resynced, "unaffected slot 0 must not be reset by slot 1's storm");
		assert!(slot1_resynced, "flapping slot 1 must be included in Resync reset_mask");
		assert_eq!(
			slot0_last_update,
			Some((BTN_A, 77)),
			"unaffected slot 0's pending update must survive lifecycle resync"
		);
		assert!(!slot1_connected, "slot 1 must end disconnected");
	}

	#[test]
	fn gamepad_queue_bounds_enable_haptics_flood() {
		use super::{GamepadEventQueue, GamepadQueueEvent, InputEvent, MAX_QUEUED_LIFECYCLE_EVENTS};

		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		for _ in 0..200 {
			queue.push(InputEvent::GamepadEnableHaptics, fb_tx.clone());
			assert!(queue.lifecycle_len() <= MAX_QUEUED_LIFECYCLE_EVENTS);
		}

		assert!(queue.resync_count() > 0);
		let mut saw_resync = false;
		let mut saw_haptics = false;
		while let Some(item) = queue.try_pop() {
			match item {
				GamepadQueueEvent::Resync { .. } => saw_resync = true,
				GamepadQueueEvent::Input {
					event: InputEvent::GamepadEnableHaptics,
					..
				} => saw_haptics = true,
				other => panic!("unexpected event: {other:?}"),
			}
		}
		assert!(saw_resync, "haptics flood must trigger bounded resync");
		assert!(
			saw_haptics,
			"at least one GamepadEnableHaptics should remain after resync"
		);
	}
}
