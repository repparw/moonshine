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
pub(crate) mod virtual_pad;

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

const MAX_GAMEPAD_SLOTS: usize = 16;
const MAX_QUEUED_UPDATES_PER_SLOT: usize = 32;
const MAX_QUEUED_LIFECYCLE_EVENTS: usize = 32;
const MAX_QUEUED_AUX_EVENTS: usize = 64;

#[derive(Debug)]
enum GamepadQueueEvent {
	Input(InputEvent),
	Resync { reset_mask: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueEntryKind {
	Update { slot: usize },
	Lifecycle { affected_mask: u16 },
	Aux,
}

struct QueueEntry {
	event: GamepadQueueEvent,
	feedback: mpsc::Sender<FeedbackCommand>,
	kind: QueueEntryKind,
}

fn trigger_transition_state(value: u8) -> (bool, bool) {
	(value > 0, value == u8::MAX)
}

fn can_coalesce_update(prev: &GamepadUpdate, next: &GamepadUpdate) -> bool {
	prev.button_flags() == next.button_flags()
		&& prev.active_gamepad_mask == next.active_gamepad_mask
		&& trigger_transition_state(prev.left_trigger()) == trigger_transition_state(next.left_trigger())
		&& trigger_transition_state(prev.right_trigger()) == trigger_transition_state(next.right_trigger())
}

struct GamepadQueueState {
	entries: VecDeque<QueueEntry>,
	slot_updates: [usize; MAX_GAMEPAD_SLOTS],
	lifecycle_events: usize,
	aux_events: usize,
	connected_mask: u16,
	latest_info: [Option<GamepadInfo>; MAX_GAMEPAD_SLOTS],
	latest_update: [Option<GamepadUpdate>; MAX_GAMEPAD_SLOTS],
	closed: bool,
}

impl GamepadQueueState {
	fn new() -> Self {
		Self {
			entries: VecDeque::new(),
			slot_updates: [0; MAX_GAMEPAD_SLOTS],
			lifecycle_events: 0,
			aux_events: 0,
			connected_mask: 0,
			latest_info: [const { None }; MAX_GAMEPAD_SLOTS],
			latest_update: [const { None }; MAX_GAMEPAD_SLOTS],
			closed: false,
		}
	}

	fn pop_front(&mut self) -> Option<QueueEntry> {
		let entry = self.entries.pop_front()?;
		match entry.kind {
			QueueEntryKind::Update { slot } => {
				self.slot_updates[slot] = self.slot_updates[slot].saturating_sub(1);
			},
			QueueEntryKind::Lifecycle { .. } => {
				self.lifecycle_events = self.lifecycle_events.saturating_sub(1);
			},
			QueueEntryKind::Aux => {
				self.aux_events = self.aux_events.saturating_sub(1);
			},
		}
		Some(entry)
	}

	fn push_aux(&mut self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) {
		if self.aux_events >= MAX_QUEUED_AUX_EVENTS
			&& let Some(pos) = self.entries.iter().position(|e| e.kind == QueueEntryKind::Aux)
		{
			self.entries.remove(pos);
			self.aux_events = self.aux_events.saturating_sub(1);
		}
		self.entries.push_back(QueueEntry {
			event: GamepadQueueEvent::Input(event),
			feedback,
			kind: QueueEntryKind::Aux,
		});
		self.aux_events += 1;
	}

	fn push_lifecycle(
		&mut self,
		event: GamepadQueueEvent,
		feedback: mpsc::Sender<FeedbackCommand>,
		affected_mask: u16,
		incoming_dirty_mask: u16,
	) {
		if self.lifecycle_events < MAX_QUEUED_LIFECYCLE_EVENTS {
			self.entries.push_back(QueueEntry {
				event,
				feedback,
				kind: QueueEntryKind::Lifecycle { affected_mask },
			});
			self.lifecycle_events += 1;
		} else {
			self.resync_lifecycle(feedback, affected_mask, incoming_dirty_mask);
		}
	}

	fn resync_lifecycle(
		&mut self,
		feedback: mpsc::Sender<FeedbackCommand>,
		incoming_affected_mask: u16,
		incoming_dirty_mask: u16,
	) {
		let mut reset_mask = incoming_affected_mask;
		let mut dirty_update_mask = incoming_dirty_mask;
		for entry in &self.entries {
			match entry.kind {
				QueueEntryKind::Lifecycle { affected_mask } => {
					reset_mask |= affected_mask;
					if let GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)) = &entry.event
						&& (update.index as usize) < MAX_GAMEPAD_SLOTS
					{
						dirty_update_mask |= 1 << update.index;
					}
				},
				QueueEntryKind::Update { slot } => {
					dirty_update_mask |= 1 << slot;
				},
				QueueEntryKind::Aux => {},
			}
		}

		tracing::warn!(
			dropped_entries = self.entries.len(),
			reset_mask = format_args!("{reset_mask:#06x}"),
			connected_mask = format_args!("{:#06x}", self.connected_mask),
			"Gamepad lifecycle queue overflowed; collapsing backlog with resync."
		);

		self.entries.clear();
		self.slot_updates = [0; MAX_GAMEPAD_SLOTS];
		self.lifecycle_events = 0;
		self.aux_events = 0;

		self.entries.push_back(QueueEntry {
			event: GamepadQueueEvent::Resync { reset_mask },
			feedback: feedback.clone(),
			kind: QueueEntryKind::Lifecycle {
				affected_mask: reset_mask,
			},
		});
		self.lifecycle_events += 1;

		for slot in 0..MAX_GAMEPAD_SLOTS {
			let bit = 1u16 << slot;
			if (reset_mask & bit) != 0
				&& (self.connected_mask & bit) != 0
				&& let Some(info) = self.latest_info[slot].clone()
			{
				self.entries.push_back(QueueEntry {
					event: GamepadQueueEvent::Input(InputEvent::GamepadInfo(info)),
					feedback: feedback.clone(),
					kind: QueueEntryKind::Lifecycle { affected_mask: bit },
				});
				self.lifecycle_events += 1;
			}
		}

		for slot in 0..MAX_GAMEPAD_SLOTS {
			let bit = 1u16 << slot;
			if (self.connected_mask & bit) != 0
				&& ((dirty_update_mask | reset_mask) & bit) != 0
				&& let Some(mut update) = self.latest_update[slot].clone()
			{
				update.active_gamepad_mask = self.connected_mask;
				self.entries.push_back(QueueEntry {
					event: GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)),
					feedback: feedback.clone(),
					kind: QueueEntryKind::Update { slot },
				});
				self.slot_updates[slot] += 1;
			}
		}
	}

	fn push_event(&mut self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) {
		match event {
			InputEvent::GamepadInfo(info) => {
				let affected_mask = if (info.index as usize) < MAX_GAMEPAD_SLOTS {
					let idx = info.index as usize;
					self.connected_mask |= 1 << idx;
					self.latest_info[idx] = Some(info.clone());
					1u16 << idx
				} else {
					0
				};
				self.push_lifecycle(
					GamepadQueueEvent::Input(InputEvent::GamepadInfo(info)),
					feedback,
					affected_mask,
					0,
				);
			},
			InputEvent::GamepadEnableHaptics => {
				self.push_lifecycle(
					GamepadQueueEvent::Input(InputEvent::GamepadEnableHaptics),
					feedback,
					0,
					0,
				);
			},
			InputEvent::GamepadUpdate(update) => {
				let idx = update.index as usize;
				if idx >= MAX_GAMEPAD_SLOTS {
					self.push_aux(InputEvent::GamepadUpdate(update), feedback);
					return;
				}

				let mut affected_mask = 0u16;
				let active_for_slot = (update.active_gamepad_mask & (1 << idx)) != 0;
				if active_for_slot && (self.connected_mask & (1 << idx)) == 0 {
					self.connected_mask |= 1 << idx;
					self.latest_info[idx].get_or_insert_with(|| GamepadInfo::default_for_index(idx as u8));
					affected_mask |= 1 << idx;
				}

				let disconnected_mask = self.connected_mask & !update.active_gamepad_mask;
				if disconnected_mask != 0 {
					for i in 0..MAX_GAMEPAD_SLOTS {
						if disconnected_mask & (1 << i) != 0 {
							self.connected_mask &= !(1 << i);
							self.latest_info[i] = None;
							self.latest_update[i] = None;
						}
					}
					affected_mask |= disconnected_mask;
				}

				let incoming_dirty_mask = if active_for_slot {
					self.latest_update[idx] = Some(update.clone());
					1u16 << idx
				} else {
					self.latest_update[idx] = None;
					0
				};

				if affected_mask != 0 {
					self.push_lifecycle(
						GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)),
						feedback,
						affected_mask,
						incoming_dirty_mask,
					);
					return;
				}

				for entry in self.entries.iter_mut().rev() {
					match entry.kind {
						QueueEntryKind::Lifecycle { .. } => break,
						QueueEntryKind::Update { slot } if slot == idx => {
							if let GamepadQueueEvent::Input(InputEvent::GamepadUpdate(prev)) = &mut entry.event
								&& can_coalesce_update(prev, &update)
							{
								*prev = update;
								entry.feedback = feedback;
								return;
							}
							break;
						},
						_ => {},
					}
				}

				if self.slot_updates[idx] >= MAX_QUEUED_UPDATES_PER_SLOT
					&& let Some(pos) = self
						.entries
						.iter()
						.position(|e| e.kind == QueueEntryKind::Update { slot: idx })
				{
					self.entries.remove(pos);
					self.slot_updates[idx] = self.slot_updates[idx].saturating_sub(1);
				}

				self.entries.push_back(QueueEntry {
					event: GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)),
					feedback,
					kind: QueueEntryKind::Update { slot: idx },
				});
				self.slot_updates[idx] += 1;
			},
			aux_event => {
				self.push_aux(aux_event, feedback);
			},
		}
	}
}

struct GamepadEventQueue {
	state: StdMutex<GamepadQueueState>,
	notify: Notify,
}

impl GamepadEventQueue {
	fn new() -> Self {
		Self {
			state: StdMutex::new(GamepadQueueState::new()),
			notify: Notify::new(),
		}
	}

	fn push(&self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if state.closed {
			return Err(());
		}
		state.push_event(event, feedback);
		drop(state);
		self.notify.notify_one();
		Ok(())
	}

	async fn pop(&self) -> Option<(GamepadQueueEvent, mpsc::Sender<FeedbackCommand>)> {
		loop {
			let notified = self.notify.notified();
			tokio::pin!(notified);
			notified.as_mut().enable();
			{
				let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
				if let Some(entry) = state.pop_front() {
					return Some((entry.event, entry.feedback));
				}
				if state.closed {
					return None;
				}
			}
			notified.await;
		}
	}

	fn close(&self) {
		let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		state.closed = true;
		drop(state);
		self.notify.notify_waiters();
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
		device_tag: String,
	) -> Result<Self, ()> {
		let gamepad_queue = Arc::new(GamepadEventQueue::new());
		let worker_queue = gamepad_queue.clone();

		std::thread::spawn(move || {
			let rt = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("Failed to create tokio runtime for input handler");

			rt.block_on(async move {
				let local = tokio::task::LocalSet::new();
				local
					.run_until(async move {
						run_gamepad_handler(worker_queue, stop_session_manager, gamepad_config, device_tag).await;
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
			// Gamepad events: forward to gamepad handler thread without blocking.
			gamepad_event => {
				self.gamepad_queue
					.push(gamepad_event, feedback)
					.map_err(|()| tracing::warn!("Failed to enqueue gamepad event: queue closed"))?;
			},
		}
		Ok(())
	}

	pub fn handle_raw_input(&self, event: &[u8], feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let event = InputEvent::from_bytes(event)?;
		self.handle_input(event, feedback)
	}
}

/// Per-gamepad slot holding the virtual pad, remap state, and rumble tracking.
struct GamepadSlot {
	/// The virtual pad.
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
		device_tag: &str,
	) -> Result<Self, ()> {
		let gamepad = Gamepad::new(info, feedback_tx.clone(), device_tag, config).await?;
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
	device_tag: String,
) {
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::InputHandlerStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	let gamepads = Arc::new(Mutex::new([const { None }; MAX_GAMEPAD_SLOTS]));
	let timer_wake = Arc::new(Notify::new());

	// Spawn a timer task that advances gamepads with pending deadlines.
	let gamepads_timer = gamepads.clone();
	let timer_wake_for_timer = timer_wake.clone();
	tokio::task::spawn_local(run_timer_task(gamepads_timer, timer_wake_for_timer));

	while let Ok(Some((queue_event, feedback_tx))) = stop_session_manager.wrap_cancel(gamepad_queue.pop()).await {
		let command = match queue_event {
			GamepadQueueEvent::Resync { reset_mask } => {
				let mut gamepads = gamepads.lock().await;
				for (i, slot) in gamepads.iter_mut().enumerate() {
					if reset_mask & (1 << i) != 0 && slot.is_some() {
						tracing::debug!("Resetting gamepad {} after lifecycle resync.", i);
						*slot = None;
					}
				}
				continue;
			},
			GamepadQueueEvent::Input(event) => event,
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
						GamepadSlot::new(&gamepad, feedback_tx, &gamepad_config, timer_wake.clone(), &device_tag).await
				{
					let mut gamepads = gamepads.lock().await;
					gamepads[idx] = Some(new_slot);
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
					tracing::info!(
						"Received update for gamepad {} before its arrival, creating a default gamepad.",
						gamepad_update.index
					);
					let synthetic_info = GamepadInfo::default_for_index(gamepad_update.index as u8);
					if let Ok(new_slot) = GamepadSlot::new(
						&synthetic_info,
						feedback_tx.clone(),
						&gamepad_config,
						timer_wake.clone(),
						&device_tag,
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

	fn make_gamepad_info(index: u8) -> super::GamepadInfo {
		let mut bytes = vec![index, 0x01];
		bytes.extend_from_slice(&0u16.to_le_bytes());
		bytes.extend_from_slice(&0u32.to_le_bytes());
		super::GamepadInfo::from_bytes(&bytes).unwrap()
	}

	fn make_gamepad_update(
		index: u16,
		active_mask: u16,
		buttons: u32,
		left_trigger: u8,
		right_trigger: u8,
		left_stick: (i16, i16),
		right_stick: (i16, i16),
	) -> super::GamepadUpdate {
		let mut bytes = [0u8; 26];
		bytes[2..4].copy_from_slice(&index.to_le_bytes());
		bytes[4..6].copy_from_slice(&active_mask.to_le_bytes());
		bytes[8..10].copy_from_slice(&(buttons as u16).to_le_bytes());
		bytes[10] = left_trigger;
		bytes[11] = right_trigger;
		bytes[12..14].copy_from_slice(&left_stick.0.to_le_bytes());
		bytes[14..16].copy_from_slice(&left_stick.1.to_le_bytes());
		bytes[16..18].copy_from_slice(&right_stick.0.to_le_bytes());
		bytes[18..20].copy_from_slice(&right_stick.1.to_le_bytes());
		bytes[22..24].copy_from_slice(&((buttons >> 16) as u16).to_le_bytes());
		super::GamepadUpdate::from_bytes(&bytes).unwrap()
	}

	fn make_gamepad_motion(index: u8, x: f32) -> super::GamepadMotion {
		let mut bytes = Vec::with_capacity(16);
		bytes.push(index);
		bytes.push(2); // Gyroscope
		bytes.extend_from_slice(&0u16.to_le_bytes());
		bytes.extend_from_slice(&x.to_le_bytes());
		bytes.extend_from_slice(&0f32.to_le_bytes());
		bytes.extend_from_slice(&0f32.to_le_bytes());
		super::GamepadMotion::from_bytes(&bytes).unwrap()
	}

	#[tokio::test]
	async fn gamepad_queue_coalesces_analog_burst_in_place() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		// Pop initial info so only analog updates remain.
		assert!(matches!(
			queue.pop().await,
			Some((super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(_)), _))
		));

		for i in 1..=500i16 {
			let update = make_gamepad_update(0, 0x0001, 0, 0, 0, (i, -i), (i * 2, 0));
			queue
				.push(InputEvent::GamepadUpdate(update), feedback_tx.clone())
				.unwrap();
		}

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.entries.len(), 1);
			assert_eq!(state.slot_updates[0], 1);
		}

		let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)), _)) = queue.pop().await else {
			panic!("expected coalesced GamepadUpdate");
		};
		let mut pad = super::virtual_pad::PadState::default();
		update.apply_to_pad_state(&mut pad);
		assert_eq!(pad.left_stick, (500, -500));
		assert_eq!(pad.right_stick, (1000, 0));
	}

	#[tokio::test]
	async fn gamepad_queue_preserves_button_press_and_release_ordering_during_bursts() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		// Button press followed by analog burst, then release, then analog burst.
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0x1000, 0, 0, (10, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		for x in 11..=60i16 {
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0x1000, 0, 0, (x, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, 0, 0, (61, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		for x in 62..=100i16 {
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, 0, 0, (x, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.entries.len(), 2);
		}

		let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(first)), _)) = queue.pop().await else {
			panic!("expected press update");
		};
		let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(second)), _)) = queue.pop().await else {
			panic!("expected release update");
		};
		assert_eq!(first.button_flags(), 0x1000);
		assert_eq!(second.button_flags(), 0);

		// 500 alternating button transitions saturate slot 0 and end in release (0).
		for i in 0..500u32 {
			let flags = if i % 2 == 0 { 0x1000 } else { 0 };
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, flags, 0, 0, (0, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		let queued_count = {
			let state = queue.state.lock().unwrap();
			assert_eq!(state.slot_updates[0], super::MAX_QUEUED_UPDATES_PER_SLOT);
			state.entries.len()
		};
		assert_eq!(queued_count, super::MAX_QUEUED_UPDATES_PER_SLOT);

		let mut last_flags = u32::MAX;
		for _ in 0..queued_count {
			let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(u)), _)) = queue.pop().await else {
				panic!("expected GamepadUpdate");
			};
			last_flags = u.button_flags();
		}
		assert_eq!(last_flags, 0, "final button release must never be dropped");
	}

	#[tokio::test]
	async fn gamepad_queue_preserves_multi_slot_ordering_under_aux_saturation() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;
		let _ = queue.pop().await;

		// Push slot 0 press, flood > MAX_QUEUED_AUX_EVENTS motion packets, then push slot 1 press and slot 0 release.
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0003, 0x0001, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		for i in 0..200 {
			queue
				.push(
					InputEvent::GamepadMotion(make_gamepad_motion(0, i as f32)),
					feedback_tx.clone(),
				)
				.unwrap();
		}
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0003, 0x0002, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0003, 0x0000, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.aux_events, super::MAX_QUEUED_AUX_EVENTS);
			assert_eq!(state.slot_updates[0], 2);
			assert_eq!(state.slot_updates[1], 1);
		}

		queue.close();
		let mut updates = Vec::new();
		let mut aux_count = 0usize;
		while let Some((event, _)) = queue.pop().await {
			match event {
				super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(u)) => {
					updates.push((u.index, u.button_flags()));
				},
				super::GamepadQueueEvent::Input(InputEvent::GamepadMotion(_)) => {
					aux_count += 1;
				},
				other => panic!("unexpected event: {other:?}"),
			}
		}

		assert_eq!(aux_count, super::MAX_QUEUED_AUX_EVENTS);
		assert_eq!(updates, vec![(0, 0x0001), (1, 0x0002), (0, 0x0000)]);
	}

	#[tokio::test]
	async fn gamepad_queue_preserves_trigger_tap_edges_while_consumer_is_stalled() {
		let queue = std::sync::Arc::new(super::GamepadEventQueue::new());
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		let gate = std::sync::Arc::new(tokio::sync::Notify::new());
		let consumer_queue = queue.clone();
		let consumer_gate = gate.clone();

		let consumer = tokio::spawn(async move {
			consumer_gate.notified().await;
			let mut pad = super::virtual_pad::PadState::default();
			let mut observed = Vec::new();
			while let Some((event, _)) = consumer_queue.pop().await {
				if let super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)) = event {
					pad.buttons = update.button_flags();
					update.apply_to_pad_state(&mut pad);
					observed.push((pad.left_trigger, pad.right_trigger));
				}
			}
			observed
		});

		// Yield so consumer is stalled on the Notify gate.
		tokio::task::yield_now().await;

		// Push trigger taps with unchanged button_flags (0) and active_gamepad_mask (0x0001):
		// 1. Left trigger 0 -> 255 -> 0
		// 2. Right trigger 0 -> 64 -> 0 (0 -> N -> 0)
		// 3. Left trigger 0 -> 255 -> 16 -> 0
		let sequence = [(0u8, 0u8), (255, 0), (0, 0), (0, 64), (0, 0), (255, 0), (16, 0), (0, 0)];
		for (lt, rt) in sequence {
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, lt, rt, (0, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		queue.close();
		gate.notify_one();

		let observed = consumer.await.unwrap();
		assert_eq!(observed, sequence);
	}

	#[tokio::test]
	async fn gamepad_queue_bounds_lifecycle_backlog_and_resyncs_during_stalled_consumer_reconnect_cycles() {
		let queue = std::sync::Arc::new(super::GamepadEventQueue::new());
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		let gate = std::sync::Arc::new(tokio::sync::Notify::new());
		let consumer_queue = queue.clone();
		let consumer_gate = gate.clone();

		let consumer = tokio::spawn(async move {
			consumer_gate.notified().await;
			let mut events = Vec::new();
			while let Some((event, _)) = consumer_queue.pop().await {
				events.push(event);
			}
			events
		});

		tokio::task::yield_now().await;

		let start = std::time::Instant::now();
		for _ in 0..200 {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
				.unwrap();
			queue
				.push(InputEvent::GamepadEnableHaptics, feedback_tx.clone())
				.unwrap();
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0x1000, 0, 0, (0, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0000, 0, 0, 0, (0, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}
		// Final state: slot 0 connected with button released.
		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0x1000, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		let push_elapsed = start.elapsed();

		assert!(
			push_elapsed < std::time::Duration::from_millis(50),
			"non-blocking push took too long: {push_elapsed:?}"
		);

		{
			let state = queue.state.lock().unwrap();
			assert!(state.lifecycle_events <= super::MAX_QUEUED_LIFECYCLE_EVENTS);
		}

		queue.close();
		gate.notify_one();
		let events = consumer.await.unwrap();

		assert!(
			events
				.iter()
				.any(|e| matches!(e, super::GamepadQueueEvent::Resync { reset_mask } if *reset_mask == 0x0001)),
			"expected Resync for slot 0"
		);
		let last_update = events
			.iter()
			.rev()
			.find_map(|e| match e {
				super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(u)) => Some(u),
				_ => None,
			})
			.expect("expected final GamepadUpdate");
		assert_eq!(last_update.button_flags(), 0);
		assert_eq!(last_update.active_gamepad_mask, 0x0001);
	}

	#[tokio::test]
	async fn gamepad_queue_lifecycle_resync_preserves_unaffected_slot_and_handles_final_disconnect() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		// Connect slot 1 and drain it so slot 1 is already active in the worker.
		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		// Churn slot 0 while keeping slot 1 active in active_gamepad_mask (bit 1 = 0x0002),
		// ending with slot 0 disconnected.
		for _ in 0..40 {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
				.unwrap();
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0002, 0, 0, 0, (0, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		queue.close();
		let mut saw_resync = false;
		let mut connected = [false; super::MAX_GAMEPAD_SLOTS];
		connected[1] = true;
		let mut slot_1_ever_disconnected = false;
		while let Some((event, _)) = queue.pop().await {
			match event {
				super::GamepadQueueEvent::Resync { reset_mask } => {
					saw_resync = true;
					assert_eq!(reset_mask & 0x0001, 0x0001, "slot 0 must be reset");
					assert_eq!(reset_mask & 0x0002, 0, "unaffected slot 1 must not be reset");
					for (i, is_connected) in connected.iter_mut().enumerate() {
						if reset_mask & (1 << i) != 0 {
							*is_connected = false;
						}
					}
				},
				super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(info)) => {
					connected[info.index as usize] = true;
				},
				super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)) => {
					for (i, is_connected) in connected.iter_mut().enumerate() {
						if update.active_gamepad_mask & (1 << i) == 0 {
							*is_connected = false;
						}
					}
				},
				_ => {},
			}
			if !connected[1] {
				slot_1_ever_disconnected = true;
			}
		}
		assert!(saw_resync, "expected lifecycle Resync");
		assert!(!slot_1_ever_disconnected, "unaffected slot 1 must remain connected");
		assert!(connected[1], "unaffected slot 1 must stay connected");
		assert!(!connected[0], "slot 0 must end disconnected");
	}

	#[tokio::test]
	async fn gamepad_queue_bounds_enable_haptics_flood() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		for _ in 0..200 {
			queue
				.push(InputEvent::GamepadEnableHaptics, feedback_tx.clone())
				.unwrap();
		}

		{
			let state = queue.state.lock().unwrap();
			assert!(state.lifecycle_events <= super::MAX_QUEUED_LIFECYCLE_EVENTS);
		}

		queue.close();
		let mut saw_resync_zero = false;
		while let Some((event, _)) = queue.pop().await {
			if matches!(event, super::GamepadQueueEvent::Resync { reset_mask: 0 }) {
				saw_resync_zero = true;
			}
		}
		assert!(
			saw_resync_zero,
			"haptics flood should resync without resetting any connected slot"
		);
	}

	#[tokio::test]
	async fn gamepad_queue_non_blocking_push_and_coalescing_during_stall() {
		let queue = std::sync::Arc::new(super::GamepadEventQueue::new());
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		let consumer_queue = queue.clone();
		let consumer = tokio::spawn(async move {
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
			let mut drained = Vec::new();
			while let Some((event, _)) = consumer_queue.pop().await {
				drained.push(event);
			}
			drained
		});

		let start = std::time::Instant::now();
		for i in 1..=499i16 {
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0x1000, 0, 0, (i, -i), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, 0, 0, (500, -500), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		let push_elapsed = start.elapsed();

		let queued_entries = {
			let state = queue.state.lock().unwrap();
			state.entries.len()
		};
		eprintln!(
			"[measurement] gamepad coalescing: 500 updates pushed in {:?}, coalesced to {} entries during 50ms stall",
			push_elapsed, queued_entries
		);
		assert!(push_elapsed < std::time::Duration::from_millis(20));
		assert_eq!(queued_entries, 2);

		queue.close();
		let drained = consumer.await.unwrap();
		assert_eq!(drained.len(), 2);
	}

	#[tokio::test]
	async fn gamepad_queue_clean_shutdown_via_close_drop_and_shutdown_manager() {
		// 1. Direct queue.close() wakes a waiting pop().
		let queue = std::sync::Arc::new(super::GamepadEventQueue::new());
		let pop_queue = queue.clone();
		let waiter = tokio::spawn(async move { pop_queue.pop().await });
		tokio::task::yield_now().await;
		queue.close();
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
				.await
				.unwrap()
				.unwrap()
				.is_none()
		);

		// 2. ShutdownManager cancellation stops pop().
		let queue2 = std::sync::Arc::new(super::GamepadEventQueue::new());
		let shutdown = super::ShutdownManager::<super::SessionShutdownReason>::new();
		let pop_queue2 = queue2.clone();
		let shutdown_clone = shutdown.clone();
		let waiter2 = tokio::spawn(async move { shutdown_clone.wrap_cancel(pop_queue2.pop()).await });
		tokio::task::yield_now().await;
		let _ = shutdown.trigger_shutdown(super::SessionShutdownReason::UserStopped);
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), waiter2)
				.await
				.unwrap()
				.unwrap()
				.is_err()
		);

		// 3. Dropping InputHandler closes its queue and lets the worker exit cleanly.
		let shutdown3 = super::ShutdownManager::<super::SessionShutdownReason>::new();
		let handler = super::InputHandler::new(
			super::CompositorInput::new(1920, 1080),
			shutdown3.clone(),
			super::GamepadConfig::default(),
			"test-pad-".to_string(),
		)
		.unwrap();
		drop(handler);
		tokio::time::timeout(std::time::Duration::from_secs(1), shutdown3.wait_shutdown_complete())
			.await
			.expect("dropping InputHandler should terminate worker and complete shutdown");
	}
}
