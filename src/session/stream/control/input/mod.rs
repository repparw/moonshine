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

/// Maximum number of non-lifecycle auxiliary gamepad events (touch, motion, battery)
/// queued before dropping new auxiliary events while the gamepad thread is busy.
/// Lifecycle events (`GamepadInfo`, `GamepadEnableHaptics`, and disconnect masks)
/// are never dropped.
const MAX_QUEUED_AUX_EVENTS: usize = 64;

struct GamepadQueueState {
	/// Ordered lifecycle events (`GamepadInfo`, `GamepadEnableHaptics`, disconnect
	/// `GamepadUpdate`) and bounded auxiliary events (`GamepadTouch`, `GamepadMotion`,
	/// `GamepadBattery`). Drained before `latest_updates` so lifecycle events always
	/// execute in order before subsequent coalesced updates.
	events: VecDeque<(InputEvent, mpsc::Sender<FeedbackCommand>)>,
	/// Latest coalesced `GamepadUpdate` per gamepad slot (0..16).
	latest_updates: [Option<(GamepadUpdate, mpsc::Sender<FeedbackCommand>)>; 16],
	/// Last observed `active_gamepad_mask` so disconnect transitions (any bit
	/// transitioning 1 -> 0) are promoted into the ordered lifecycle queue.
	last_active_mask: u16,
	/// Number of auxiliary (droppable) events currently in `events`.
	aux_events: usize,
	/// Set when `InputHandler` is dropped.
	closed: bool,
}

/// Lock-light, non-blocking queue bridging `run_control_loop` and `run_gamepad_handler`.
///
/// `push()` never awaits backpressure: `GamepadUpdate` coalesces per slot, auxiliary
/// events are bounded, and lifecycle events (`GamepadInfo`, disconnect masks) are
/// always preserved in order.
struct GamepadEventQueue {
	state: StdMutex<GamepadQueueState>,
	notify: Notify,
}

impl GamepadEventQueue {
	fn new() -> Arc<Self> {
		Arc::new(Self {
			state: StdMutex::new(GamepadQueueState {
				events: VecDeque::new(),
				latest_updates: [const { None }; 16],
				last_active_mask: 0,
				aux_events: 0,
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
					let has_disconnect = (state.last_active_mask & !update.active_gamepad_mask) != 0;
					state.last_active_mask = update.active_gamepad_mask;

					if has_disconnect {
						// Clear any stale coalesced updates for disconnected slots so they
						// cannot run after the disconnect transition.
						for (i, slot) in state.latest_updates.iter_mut().enumerate() {
							if update.active_gamepad_mask & (1 << i) == 0 {
								*slot = None;
							}
						}
						state.events.push_back((InputEvent::GamepadUpdate(update), feedback));
					} else if (update.index as usize) < state.latest_updates.len() {
						let idx = update.index as usize;
						state.latest_updates[idx] = Some((update, feedback));
					} else if state.aux_events < MAX_QUEUED_AUX_EVENTS {
						state.aux_events += 1;
						state.events.push_back((InputEvent::GamepadUpdate(update), feedback));
					}
				},
				InputEvent::GamepadInfo(_) | InputEvent::GamepadEnableHaptics => {
					state.events.push_back((event, feedback));
				},
				aux_event => {
					if state.aux_events < MAX_QUEUED_AUX_EVENTS {
						state.aux_events += 1;
						state.events.push_back((aux_event, feedback));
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

	fn try_pop(&self) -> Option<(InputEvent, mpsc::Sender<FeedbackCommand>)> {
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		if let Some((event, feedback)) = state.events.pop_front() {
			if matches!(
				event,
				InputEvent::GamepadTouch(_) | InputEvent::GamepadMotion(_) | InputEvent::GamepadBattery(_)
			) {
				state.aux_events = state.aux_events.saturating_sub(1);
			}
			return Some((event, feedback));
		}
		for slot in state.latest_updates.iter_mut() {
			if let Some((update, feedback)) = slot.take() {
				return Some((InputEvent::GamepadUpdate(update), feedback));
			}
		}
		None
	}

	async fn recv(&self) -> Option<(InputEvent, mpsc::Sender<FeedbackCommand>)> {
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

/// Minimal backend trait for [`GamepadSlot`] so timer and remap behavior can be
/// unit-tested without opening `/dev/uinput`.
trait GamepadDevice {
	fn set_pressed(&self, button_flags: u32);
}

impl GamepadDevice for Gamepad {
	fn set_pressed(&self, button_flags: u32) {
		Gamepad::set_pressed(self, button_flags);
	}
}

/// Per-gamepad slot holding the inputtino wrapper, remap state, and rumble tracking.
struct GamepadSlot<G = Gamepad> {
	/// The underlying inputtino joypad.
	gamepad: G,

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

impl GamepadSlot<Gamepad> {
	async fn new(
		info: &GamepadInfo,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
	) -> Result<Self, ()> {
		let gamepad = Gamepad::new(info, feedback_tx.clone()).await?;
		Ok(Self::from_device(gamepad, info.index, feedback_tx, config, timer_wake))
	}
}

impl<G: GamepadDevice> GamepadSlot<G> {
	fn from_device(
		gamepad: G,
		index: u8,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
	) -> Self {
		Self {
			gamepad,
			remap: HoldToHome::new(config),
			feedback_tx,
			index,
			timer_wake,
			home_rumble_intensity: config.home_button.rumble_intensity,
			home_rumble_duration: Duration::from_millis(config.home_button.rumble_duration_ms),
			home_rumble_off_at: None,
		}
	}

	/// Apply button flags through the remap layer. Returns any transition.
	fn apply_buttons(&mut self, flags: u32, now: Instant) -> HoldTransition {
		let prev_deadline = self.next_deadline();
		let (remapped, transition) = self.remap.apply(flags, now);
		self.gamepad.set_pressed(remapped);
		self.check_rumble(now);
		let transition = self.maybe_fire_rumble(transition, now);
		let new_deadline = self.next_deadline();
		// Only wake the timer task when a deadline changed and either hold-to-Home
		// remapping is enabled or a deadline (e.g. rumble pulse) is active.
		if new_deadline != prev_deadline && (self.remap.is_enabled() || new_deadline.is_some()) {
			self.timer_wake.notify_one();
		}
		transition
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

	while let Ok(Some((command, feedback_tx))) = stop_session_manager.wrap_cancel(gamepad_queue.recv()).await {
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

				// Acquire `gamepads` once for the common connected-slot path, unlocking
				// only when auto-creating a missing gamepad (e.g. Moonlight Android OSC
				// sending GamepadUpdate before GamepadInfo).
				let mut gamepads_guard = gamepads.lock().await;
				if gamepads_guard[idx].is_none()
					&& gamepad_update.active_gamepad_mask & (1 << gamepad_update.index) != 0
				{
					drop(gamepads_guard);
					tracing::debug!(
						"Received update for gamepad {} before arrival, auto-creating default gamepad.",
						gamepad_update.index
					);
					let synthetic_info = GamepadInfo::default_for_index(gamepad_update.index as u8);
					let new_slot = GamepadSlot::new(
						&synthetic_info,
						feedback_tx.clone(),
						&gamepad_config,
						timer_wake.clone(),
					)
					.await
					.ok();
					gamepads_guard = gamepads.lock().await;
					if gamepads_guard[idx].is_none() {
						gamepads_guard[idx] = new_slot;
					}
				}

				match gamepads_guard[idx].as_mut() {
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
				for (i, slot) in gamepads_guard.iter_mut().enumerate() {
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

async fn run_timer_task<G: GamepadDevice>(gamepads: Arc<Mutex<[Option<GamepadSlot<G>>; 16]>>, wake: Arc<Notify>) {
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

	#[test]
	fn gamepad_queue_coalesces_500hz_bursts_and_preserves_lifecycle_events() {
		use super::{GamepadEventQueue, GamepadInfo, InputEvent};
		let queue = GamepadEventQueue::new();
		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);

		// Simulate GamepadInfo followed by a 500 Hz burst of 200 updates while the handler is busy.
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
		let (first, _) = queue.try_pop().expect("GamepadInfo must be preserved");
		assert!(matches!(first, InputEvent::GamepadInfo(info) if info.index == 0));

		let (second, _) = queue.try_pop().expect("latest GamepadUpdate must be preserved");
		assert!(matches!(second, InputEvent::GamepadUpdate(u) if u.index == 0 && u.active_gamepad_mask == 0b1));
		assert!(queue.try_pop().is_none(), "stale updates should have coalesced");

		// Now simulate a disconnect mask followed immediately by reconnect GamepadInfo and a new update.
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

		let (e1, _) = queue.try_pop().expect("disconnect update must be preserved");
		assert!(matches!(e1, InputEvent::GamepadUpdate(u) if u.active_gamepad_mask == 0b0));
		let (e2, _) = queue.try_pop().expect("reconnect GamepadInfo must be preserved");
		assert!(matches!(e2, InputEvent::GamepadInfo(info) if info.index == 0));
		let (e3, _) = queue.try_pop().expect("post-reconnect update must be preserved");
		assert!(matches!(e3, InputEvent::GamepadUpdate(u) if u.button_flags() == 0x10));
	}

	#[derive(Default)]
	struct MockGamepad {
		pressed: std::sync::atomic::AtomicU32,
	}

	impl super::GamepadDevice for MockGamepad {
		fn set_pressed(&self, button_flags: u32) {
			self.pressed.store(button_flags, std::sync::atomic::Ordering::Relaxed);
		}
	}

	#[tokio::test]
	async fn timer_wake_is_not_signaled_when_hold_to_home_disabled() {
		use super::gamepad::GamepadConfig;
		use super::{GamepadSlot, Instant, Notify};
		use std::sync::Arc;
		use std::sync::atomic::{AtomicUsize, Ordering};

		let wake = Arc::new(Notify::new());
		let wake_count = Arc::new(AtomicUsize::new(0));
		let wake_for_task = Arc::clone(&wake);
		let count_for_task = Arc::clone(&wake_count);
		let watcher = tokio::spawn(async move {
			loop {
				wake_for_task.notified().await;
				count_for_task.fetch_add(1, Ordering::Relaxed);
			}
		});
		tokio::task::yield_now().await;

		let (fb_tx, _fb_rx) = tokio::sync::mpsc::channel(64);
		let config = GamepadConfig::default(); // hold_ms == 0
		let mut slot = GamepadSlot::from_device(MockGamepad::default(), 0, fb_tx, &config, Arc::clone(&wake));

		let now = Instant::now();
		for i in 0..500u32 {
			slot.apply_buttons(i, now + std::time::Duration::from_millis((i * 2) as u64));
		}
		tokio::task::yield_now().await;
		watcher.abort();

		assert_eq!(
			wake_count.load(Ordering::Relaxed),
			0,
			"hold_ms == 0 must produce 0 timer wakeups"
		);
	}

	#[tokio::test]
	async fn hold_to_home_activates_and_fires_rumble_at_deadline() {
		use super::gamepad::{GamepadConfig, HomeButtonConfig};
		use super::remap::{BACK_FLAG, SPECIAL_FLAG};
		use super::{FeedbackCommand, GamepadSlot, Instant, Mutex, Notify, run_timer_task};
		use std::sync::Arc;
		use std::sync::atomic::Ordering;
		use std::time::Duration;

		let wake = Arc::new(Notify::new());
		let (fb_tx, mut fb_rx) = tokio::sync::mpsc::channel(64);
		let config = GamepadConfig {
			home_button: HomeButtonConfig {
				hold_ms: 30,
				rumble_duration_ms: 25,
				rumble_intensity: 0.5,
				suppress_home: false,
			},
		};
		let gamepads: Arc<Mutex<[Option<GamepadSlot<MockGamepad>>; 16]>> = Arc::new(Mutex::new([const { None }; 16]));
		{
			let mut guard = gamepads.lock().await;
			guard[0] = Some(GamepadSlot::from_device(
				MockGamepad::default(),
				0,
				fb_tx,
				&config,
				Arc::clone(&wake),
			));
		}

		let local = tokio::task::LocalSet::new();
		local
			.run_until(async {
				let timer_handle = tokio::task::spawn_local(run_timer_task(Arc::clone(&gamepads), Arc::clone(&wake)));
				tokio::task::yield_now().await;

				let start = Instant::now();
				{
					let mut guard = gamepads.lock().await;
					guard[0].as_mut().unwrap().apply_buttons(BACK_FLAG, start);
				}

				// Wait for the activation rumble pulse (intensity > 0).
				let cmd = tokio::time::timeout(Duration::from_millis(200), fb_rx.recv())
					.await
					.expect("timed out waiting for hold-to-Home rumble")
					.expect("feedback channel closed");
				let activation_elapsed = start.elapsed();
				assert!(
					matches!(cmd, FeedbackCommand::Rumble(ref r) if r.low_frequency > 0 && r.high_frequency > 0),
					"expected non-zero rumble pulse, got {cmd:?}"
				);
				assert!(
					activation_elapsed >= Duration::from_millis(25),
					"activated too early: {activation_elapsed:?}"
				);

				{
					let guard = gamepads.lock().await;
					let pressed = guard[0].as_ref().unwrap().gamepad.pressed.load(Ordering::Relaxed);
					assert_eq!(pressed, SPECIAL_FLAG, "Home/Guide button should be pressed");
				}

				// Wait for the rumble turn-off command (0, 0).
				let off_cmd = tokio::time::timeout(Duration::from_millis(200), fb_rx.recv())
					.await
					.expect("timed out waiting for rumble off")
					.expect("feedback channel closed");
				assert!(
					matches!(off_cmd, FeedbackCommand::Rumble(ref r) if r.low_frequency == 0 && r.high_frequency == 0),
					"expected rumble off (0, 0), got {off_cmd:?}"
				);

				timer_handle.abort();
			})
			.await;
	}
}
