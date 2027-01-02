use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use ferriscope::{InputEvent as SeatEvent, PenEvent, PenTool, pen_tilt};
use strum_macros::FromRepr;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::watch;

use self::gamepad::ControllerIdentity;
use self::gamepad::FeedbackDispatcher;
use self::gamepad::Gamepad;
use self::gamepad::GamepadConfig;
use self::pad_sound::{PadSoundConfig, PadSoundMessage};
use self::pointer::{Claim, PointerShare};
use self::remap::{HoldToHome, HoldTransition};
use self::touch::{Pen, PenToolKind, PointerEventKind, Touch};
use crate::session::compositor::input::{CompositorInput, scroll};
use crate::session::manager::SessionShutdownReason;

use self::{
	gamepad::{GamepadBattery, GamepadInfo, GamepadMotion, GamepadTouch, GamepadUpdate},
	keyboard::Key,
	mouse::{MouseButton, MouseMoveAbsolute, MouseMoveRelative, MouseScrollHorizontal, MouseScrollVertical},
};

use crate::clients::Permissions;
use crate::session::stream::control::FeedbackCommand;

pub(crate) mod gamepad;
mod keyboard;
mod mouse;
pub(crate) mod pad_sound;
pub(crate) mod pointer;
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
	PenBarrelRoll = touch::PEN_BARREL_ROLL_MAGIC,
	GamepadInfo = 0x55000004, // Called ControllerArrival in Moonlight.
	GamepadTouch = 0x55000005,
	GamepadMotion = 0x55000006,
	GamepadBattery = 0x55000007,
	GamepadUpdate = 0x0000000C,
	GamepadEnableHaptics = 0x0000000D,
	Utf8Text = 0x00000017,
	/// Which physical controller a gamepad is: its USB vendor and product ID, sent just before
	/// its arrival.
	ControllerIdentity = 0x55000080,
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
	ControllerIdentity(ControllerIdentity),
	PadSound(PadSoundMessage),
}

impl InputEvent {
	/// The permission ([`Permissions`] bit) a device needs to send this input.
	fn permission(&self) -> u32 {
		match self {
			Self::KeyDown(_) | Self::KeyUp(_) | Self::Utf8Text(_) => Permissions::KEYBOARD,
			Self::MouseMoveAbsolute(_)
			| Self::MouseMoveRelative(_)
			| Self::MouseButtonDown(_)
			| Self::MouseButtonUp(_)
			| Self::MouseScrollVertical(_)
			| Self::MouseScrollHorizontal(_) => Permissions::MOUSE,
			Self::Touch(_) => Permissions::TOUCH,
			Self::Pen(_) => Permissions::PEN,
			_ => Permissions::CONTROLLER,
		}
	}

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
			Some(InputEventType::PenBarrelRoll) => Ok(InputEvent::Pen(Pen::with_barrel_roll(&buffer[4..])?)),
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
			Some(InputEventType::ControllerIdentity) => Ok(InputEvent::ControllerIdentity(
				ControllerIdentity::from_bytes(&buffer[4..])?,
			)),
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

fn is_replaceable_aux_input(event: &InputEvent) -> bool {
	matches!(
		event,
		InputEvent::GamepadMotion(_)
			| InputEvent::GamepadBattery(_)
			| InputEvent::PadSound(PadSoundMessage::Microphone { .. })
	) || matches!(event, InputEvent::GamepadTouch(touch) if touch.is_replaceable())
}

fn is_replaceable_aux(event: &GamepadQueueEvent) -> bool {
	matches!(event, GamepadQueueEvent::Input(input) if is_replaceable_aux_input(input))
}

struct GamepadQueueState {
	entries: VecDeque<QueueEntry>,
	slot_updates: [usize; MAX_GAMEPAD_SLOTS],
	lifecycle_events: usize,
	aux_events: usize,
	connected_mask: u16,
	reported_active_mask: u16,
	latest_identity: [Option<ControllerIdentity>; MAX_GAMEPAD_SLOTS],
	latest_info: [Option<GamepadInfo>; MAX_GAMEPAD_SLOTS],
	latest_update: [Option<GamepadUpdate>; MAX_GAMEPAD_SLOTS],
	touch_resync_mask: u16,
	touch_resync_feedback: Option<mpsc::Sender<FeedbackCommand>>,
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
			reported_active_mask: 0,
			latest_identity: [None; MAX_GAMEPAD_SLOTS],
			latest_info: [const { None }; MAX_GAMEPAD_SLOTS],
			latest_update: [const { None }; MAX_GAMEPAD_SLOTS],
			touch_resync_mask: 0,
			touch_resync_feedback: None,
			closed: false,
		}
	}

	fn pop_front(&mut self) -> Option<QueueEntry> {
		if self.touch_resync_mask != 0 {
			let slot = self.touch_resync_mask.trailing_zeros() as u8;
			self.touch_resync_mask &= !(1u16 << slot);
			let feedback = if self.touch_resync_mask == 0 {
				self.touch_resync_feedback.take()
			} else {
				self.touch_resync_feedback.clone()
			};
			if let Some(feedback) = feedback {
				return Some(QueueEntry {
					event: GamepadQueueEvent::Input(InputEvent::GamepadTouch(GamepadTouch::cancel_all(slot))),
					feedback,
					kind: QueueEntryKind::Aux,
				});
			}
		}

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
		if self.aux_events >= MAX_QUEUED_AUX_EVENTS {
			if let Some(pos) = self
				.entries
				.iter()
				.position(|e| e.kind == QueueEntryKind::Aux && is_replaceable_aux(&e.event))
			{
				self.entries.remove(pos);
				self.aux_events = self.aux_events.saturating_sub(1);
			} else if is_replaceable_aux_input(&event) {
				// All queued aux slots hold non-replaceable events (such as touch transitions);
				// drop the incoming replaceable sample rather than evicting touch state.
				return;
			} else {
				let evict_pos = self
					.entries
					.iter()
					.position(|e| {
						e.kind == QueueEntryKind::Aux
							&& !matches!(e.event, GamepadQueueEvent::Input(InputEvent::GamepadTouch(_)))
					})
					.or_else(|| self.entries.iter().position(|e| e.kind == QueueEntryKind::Aux));

				if let Some(pos) = evict_pos {
					let removed = self.entries.remove(pos);
					self.aux_events = self.aux_events.saturating_sub(1);
					if let Some(QueueEntry {
						event: GamepadQueueEvent::Input(InputEvent::GamepadTouch(touch)),
						..
					}) = removed
						&& !touch.is_replaceable()
						&& (touch.index as usize) < MAX_GAMEPAD_SLOTS
					{
						self.touch_resync_mask |= 1u16 << touch.index;
						self.touch_resync_feedback = Some(feedback.clone());
					}
				}
			}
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
			self.resync_lifecycle(event, feedback, affected_mask, incoming_dirty_mask);
		}
	}

	fn resync_lifecycle(
		&mut self,
		overflowing_event: GamepadQueueEvent,
		feedback: mpsc::Sender<FeedbackCommand>,
		incoming_affected_mask: u16,
		incoming_dirty_mask: u16,
	) {
		let mut reset_mask = incoming_affected_mask;
		let mut identity_mask = match &overflowing_event {
			GamepadQueueEvent::Input(InputEvent::ControllerIdentity(identity))
				if (identity.index as usize) < MAX_GAMEPAD_SLOTS =>
			{
				1u16 << identity.index
			},
			_ => 0,
		};
		let mut dirty_update_mask = incoming_dirty_mask;
		let mut dropped_touch_mask = 0u16;
		for entry in &self.entries {
			match entry.kind {
				QueueEntryKind::Lifecycle { affected_mask } => {
					reset_mask |= affected_mask;
					match &entry.event {
						GamepadQueueEvent::Input(InputEvent::ControllerIdentity(identity))
							if (identity.index as usize) < MAX_GAMEPAD_SLOTS =>
						{
							identity_mask |= 1u16 << identity.index;
						},
						GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update))
							if (update.index as usize) < MAX_GAMEPAD_SLOTS =>
						{
							dirty_update_mask |= 1 << update.index;
						},
						_ => {},
					}
				},
				QueueEntryKind::Update { slot } => {
					dirty_update_mask |= 1 << slot;
				},
				QueueEntryKind::Aux => {
					if let GamepadQueueEvent::Input(InputEvent::GamepadTouch(touch)) = &entry.event
						&& !touch.is_replaceable()
						&& (touch.index as usize) < MAX_GAMEPAD_SLOTS
					{
						dropped_touch_mask |= 1u16 << touch.index;
					}
				},
			}
		}

		tracing::warn!(
			dropped_entries = self.entries.len(),
			reset_mask = format_args!("{reset_mask:#06x}"),
			identity_mask = format_args!("{identity_mask:#06x}"),
			connected_mask = format_args!("{:#06x}", self.connected_mask),
			"Gamepad lifecycle queue overflowed; collapsing backlog with resync."
		);

		self.entries.clear();
		self.slot_updates = [0; MAX_GAMEPAD_SLOTS];
		self.lifecycle_events = 0;
		self.aux_events = 0;
		self.touch_resync_mask &= !reset_mask;
		let unaffected_touch_mask = dropped_touch_mask & !reset_mask;
		if unaffected_touch_mask != 0 {
			self.touch_resync_mask |= unaffected_touch_mask;
			self.touch_resync_feedback = Some(feedback.clone());
		} else if self.touch_resync_mask == 0 {
			self.touch_resync_feedback = None;
		}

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
			let replay_info = (reset_mask & bit) != 0 && (self.connected_mask & bit) != 0;
			let replay_identity = (identity_mask & bit) != 0 || replay_info;
			if replay_identity && let Some(identity) = self.latest_identity[slot] {
				self.entries.push_back(QueueEntry {
					event: GamepadQueueEvent::Input(InputEvent::ControllerIdentity(identity)),
					feedback: feedback.clone(),
					kind: QueueEntryKind::Lifecycle { affected_mask: 0 },
				});
				self.lifecycle_events += 1;
			}
			if replay_info && let Some(info) = self.latest_info[slot].clone() {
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
				update.active_gamepad_mask = self.reported_active_mask;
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
			InputEvent::ControllerIdentity(identity) => {
				if (identity.index as usize) < MAX_GAMEPAD_SLOTS {
					self.latest_identity[identity.index as usize] = Some(identity);
				}
				self.push_lifecycle(
					GamepadQueueEvent::Input(InputEvent::ControllerIdentity(identity)),
					feedback,
					0,
					0,
				);
			},
			InputEvent::GamepadInfo(info) => {
				let affected_mask = if (info.index as usize) < MAX_GAMEPAD_SLOTS {
					let idx = info.index as usize;
					self.connected_mask |= 1 << idx;
					self.reported_active_mask |= 1 << idx;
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

				let disconnected_mask = (self.connected_mask | self.reported_active_mask) & !update.active_gamepad_mask;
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
				self.reported_active_mask = update.active_gamepad_mask;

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
	/// The inputs the session's device may send ([`Permissions`] bits).
	permissions: Arc<AtomicU32>,
	gamepad_config: GamepadConfig,
	device_tag: String,
	/// The session's one pointer, which the owner and the guests share.
	pointer: PointerShare,
	/// Whose input this handles.
	client: Client,
	/// The keys a guest holds, which go when it leaves.
	keys_down: std::sync::Mutex<Vec<u32>>,
	trouble: Arc<Trouble>,
}

impl Drop for InputHandler {
	fn drop(&mut self) {
		self.gamepad_queue.close();
	}
}

/// What goes wrong with a client's input, for the Stream Doctor.
#[derive(Default)]
struct Trouble {
	/// The kernel made no pad for the client's last controller.
	no_pad: AtomicBool,
	/// When the client last sent input that it may not send.
	refused: std::sync::Mutex<Option<Instant>>,
}

/// How long refused input is a problem after the last of it.
const REFUSED_FOR: Duration = Duration::from_secs(10);

/// Whose input an [`InputHandler`] handles.
#[derive(Clone, Copy, Debug)]
enum Client {
	Owner,
	/// A guest, with its number in the pointer share and the size of its stream, which shows the
	/// output between black bars where the shapes differ.
	Guest {
		id: u32,
		stream: (u32, u32),
		/// The owner's device's second screen: its pointer goes to the compositor's second
		/// output, and it does not share the pointer with the owner, whose device it is.
		second_screen: bool,
	},
}

impl Client {
	fn id(self) -> u32 {
		match self {
			Self::Owner => pointer::OWNER,
			Self::Guest { id, .. } => id,
		}
	}

	/// The first number of the client's pads among the session's pads: the owner's pads keep
	/// their own index, and each guest gets 16 numbers of its own.
	fn pad_base(self) -> u8 {
		match self {
			Self::Owner => 0,
			Self::Guest { id, .. } => ((id - 1) % 15 + 1) as u8 * 16,
		}
	}
}

/// The inputs a guest never sends: its touch and pen would fight the owner's.
const GUEST_NEVER: u32 = Permissions::TOUCH | Permissions::PEN;

impl InputHandler {
	pub fn new(
		compositor: CompositorInput,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: String,
		permissions: Arc<AtomicU32>,
		prepared: Vec<crate::extensions::PreparedController>,
	) -> Result<Self, ()> {
		Self::start(
			compositor,
			stop_session_manager,
			gamepad_config,
			device_tag,
			permissions,
			Client::Owner,
			PointerShare::default(),
			prepared,
		)
	}

	/// An input handler for `client`, with its own gamepad thread, which makes the pads of the
	/// `prepared` controllers at once.
	#[allow(clippy::too_many_arguments)]
	fn start(
		compositor: CompositorInput,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		gamepad_config: GamepadConfig,
		device_tag: String,
		permissions: Arc<AtomicU32>,
		client: Client,
		pointer: PointerShare,
		prepared: Vec<crate::extensions::PreparedController>,
	) -> Result<Self, ()> {
		let gamepad_queue = Arc::new(GamepadEventQueue::new());
		let worker_queue = gamepad_queue.clone();
		let pad_base = client.pad_base();
		let (thread_config, thread_tag) = (gamepad_config.clone(), device_tag.clone());
		let trouble = Arc::new(Trouble::default());
		let thread_trouble = trouble.clone();

		std::thread::spawn(move || {
			let rt = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("Failed to create tokio runtime for input handler");

			rt.block_on(async move {
				let local = tokio::task::LocalSet::new();
				local
					.run_until(async move {
						run_gamepad_handler(
							worker_queue,
							stop_session_manager,
							thread_config,
							thread_tag,
							pad_base,
							prepared,
							thread_trouble,
						)
						.await;
					})
					.await;
			});
		});

		Ok(Self {
			compositor,
			gamepad_queue,
			permissions,
			gamepad_config,
			device_tag,
			pointer,
			client,
			keys_down: std::sync::Mutex::new(Vec::new()),
			trouble,
		})
	}

	/// The input handler of a guest beside the owner of `self`: the same compositor and pointer,
	/// and its own gamepads, which come after the owner's as the next players and stop with
	/// `stop`. `id` is the guest's number in the guest list. `permissions` are the inputs the
	/// guest may send, without touch and pen. Its stream is `stream` in size.
	pub fn guest(
		&self,
		id: u32,
		stop: ShutdownManager<SessionShutdownReason>,
		permissions: Arc<AtomicU32>,
		stream: (u32, u32),
		gamepad: Option<virtual_pad::ProfileKind>,
		second_screen: bool,
	) -> Result<Self, ()> {
		Self::start(
			self.compositor.clone(),
			stop,
			GamepadConfig {
				profile_override: gamepad,
				// The microphone in the session is the owner's.
				sound: (self.gamepad_config.sound.clone()).map(|sound| PadSoundConfig {
					microphone: false,
					..sound
				}),
				..self.gamepad_config.clone()
			},
			self.device_tag.clone(),
			permissions,
			Client::Guest {
				id,
				stream,
				second_screen,
			},
			self.pointer.clone(),
			Vec::new(),
		)
	}

	/// The guest leaves: the owner holds the pointer again, and the guest's buttons and keys go.
	pub fn leave(&self) {
		let buttons = self.pointer.leave(self.client.id());
		let keys = std::mem::take(&mut *self.keys_down());
		if !buttons.is_empty() || !keys.is_empty() {
			tracing::debug!(
				"Guest {} lets go of buttons {buttons:?} and keys {keys:?}.",
				self.client.id()
			);
		}
		for code in buttons {
			self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
		}
		for code in keys {
			self.compositor.send(SeatEvent::Key { code, pressed: false });
		}
	}

	/// Change the inputs a guest may send. A guest that may no longer use the keyboard or the
	/// mouse lets go of what it holds, as if it left.
	pub fn set_permissions(&self, permissions: u32) {
		let before = self.permissions.swap(permissions, Ordering::Relaxed);
		let taken = before & !permissions;
		if taken & (Permissions::KEYBOARD | Permissions::MOUSE) != 0 {
			self.leave();
		}
	}

	/// Give the session's pointer to client `client` (a guest's number, or the owner's), and let
	/// go of the buttons of the client that held it.
	pub fn give_pointer(&self, client: u32) {
		for code in self.pointer.give(client, Instant::now()) {
			self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
		}
	}

	/// The kernel made no pad for the client's last controller.
	pub fn pads_fail(&self) -> bool {
		self.trouble.no_pad.load(Ordering::Relaxed)
	}

	/// The client sends input now that its permissions do not allow.
	pub fn input_refused(&self) -> bool {
		self.refused().is_some_and(|at| at.elapsed() < REFUSED_FOR)
	}

	fn refused(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
		self.trouble
			.refused
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// The client that holds the session's pointer: a guest's number, or the owner's.
	pub fn pointer_holder(&self) -> u32 {
		self.pointer.holder()
	}

	/// The keys a guest pressed and did not let go yet. Empty for the owner.
	fn keys_down(&self) -> std::sync::MutexGuard<'_, Vec<u32>> {
		self.keys_down.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Note a guest's key press or release, for [`Self::leave`].
	fn note_key(&self, code: u32, pressed: bool) {
		if matches!(self.client, Client::Owner) {
			return;
		}
		let mut keys = self.keys_down();
		keys.retain(|&down| down != code);
		if pressed {
			keys.push(code);
		}
	}

	/// Whether this client may use the pointer now; it then holds it.
	fn claim_pointer(&self) -> bool {
		match self.pointer.claim(self.client.id(), Instant::now()) {
			Claim::Granted { release } => {
				for code in release {
					self.compositor.send(SeatEvent::PointerButton { code, pressed: false });
				}
				true
			},
			Claim::Refused => false,
		}
	}

	fn handle_input(&self, event: InputEvent, feedback: mpsc::Sender<FeedbackCommand>) -> Result<(), ()> {
		let needed = event.permission();
		let mut allowed = self.permissions.load(Ordering::Relaxed);
		if matches!(self.client, Client::Guest { .. }) {
			allowed &= !GUEST_NEVER;
		}
		if allowed & needed == 0 {
			tracing::trace!("Dropping input the device may not send: {event:?}");
			*self.refused() = Some(Instant::now());
			return Ok(());
		}
		let second_screen = matches!(
			self.client,
			Client::Guest {
				second_screen: true,
				..
			}
		);
		if needed == Permissions::MOUSE && !second_screen && !self.claim_pointer() {
			tracing::trace!("Dropping pointer input: another client holds the pointer.");
			return Ok(());
		}
		match event {
			InputEvent::KeyDown(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Pressing key: {key:?} (keycode: {code})");
					self.note_key(code, true);
					self.compositor.send(SeatEvent::Key { code, pressed: true });
				}
			},
			InputEvent::KeyUp(key) => {
				if let Some(code) = key.to_linux_keycode() {
					tracing::trace!("Releasing key: {key:?} (keycode: {code})");
					self.note_key(code, false);
					self.compositor.send(SeatEvent::Key { code, pressed: false });
				}
			},
			InputEvent::MouseMoveAbsolute(event) => {
				tracing::trace!("Absolute mouse movement: {event:?}");
				let motion = match self.client {
					Client::Owner => {
						self.compositor
							.pointer_motion(event.x, event.y, event.screen_width, event.screen_height)
					},
					Client::Guest {
						stream,
						second_screen: true,
						..
					} => {
						let (x, y) = second_screen_point(
							(f64::from(event.x), f64::from(event.y)),
							(f64::from(event.screen_width), f64::from(event.screen_height)),
							stream,
						);
						SeatEvent::SecondScreenPointerMotion { x, y }
					},
					Client::Guest { stream, .. } => {
						let (x, y) = pointer::guest_point(
							(f64::from(event.x), f64::from(event.y)),
							(f64::from(event.screen_width), f64::from(event.screen_height)),
							stream,
							self.compositor.size(),
						);
						SeatEvent::PointerMotion { x, y }
					},
				};
				self.compositor.send(motion);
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
				self.pointer.button(self.client.id(), code, true);
				self.compositor.send(SeatEvent::PointerButton { code, pressed: true });
			},
			InputEvent::MouseButtonUp(button) => {
				tracing::trace!("Releasing mouse button: {button:?}");
				let code: u32 = button.into();
				self.pointer.button(self.client.id(), code, false);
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
			InputEvent::Touch(event)
				if let Client::Guest {
					stream,
					second_screen: true,
					..
				} = self.client =>
			{
				// The second output takes no touch: the first finger is the pointer there.
				if event.pointer_id != 0 {
					return Ok(());
				}
				let (x, y) = (
					f64::from(event.x.clamp(0.0, 1.0)) * f64::from(stream.0),
					f64::from(event.y.clamp(0.0, 1.0)) * f64::from(stream.1),
				);
				let motion = SeatEvent::SecondScreenPointerMotion { x, y };
				let left = u32::from(MouseButton::Left);
				match event.event_kind {
					PointerEventKind::Down => {
						self.compositor.send(motion);
						self.compositor.send(SeatEvent::PointerButton {
							code: left,
							pressed: true,
						});
					},
					PointerEventKind::Move => self.compositor.send(motion),
					PointerEventKind::Up | PointerEventKind::Cancel | PointerEventKind::CancelAll => {
						self.compositor.send(SeatEvent::PointerButton {
							code: left,
							pressed: false,
						});
					},
					PointerEventKind::Hover | PointerEventKind::ButtonOnly | PointerEventKind::HoverLeave => {},
				}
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

	/// What the session's device may do ([`Permissions`] bits).
	pub fn permissions(&self) -> Arc<AtomicU32> {
		self.permissions.clone()
	}

	/// The compositor that input goes to.
	pub fn compositor(&self) -> &CompositorInput {
		&self.compositor
	}

	/// The tag of the session's devices.
	pub fn device_tag(&self) -> &str {
		&self.device_tag
	}

	/// Whether the client has every input permission.
	pub fn may_send_all_input(&self) -> bool {
		self.permissions.load(Ordering::Relaxed) & Permissions::INPUT == Permissions::INPUT
	}

	/// Handle a client's message about the sound of its pads.
	pub fn handle_pad_sound(&self, kind: u16, body: &[u8], feedback: mpsc::Sender<FeedbackCommand>) {
		match PadSoundMessage::parse(kind, body) {
			Some(message) => {
				let _ = self.handle_input(InputEvent::PadSound(message), feedback);
			},
			None => tracing::debug!("Dropping a malformed message about a pad's sound ({kind:#06x})."),
		}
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

	/// A pad made at launch for a prepared controller, until the client's controller takes it.
	prepared: Option<PreparedPad>,
}

/// A pad made before its controller arrived: its feedback waits for the client.
struct PreparedPad {
	/// The pad's kind; an arrival that asks for another kind gets a new pad.
	profile: virtual_pad::ProfileKind,
	/// Where the pad's feedback goes once the controller arrives.
	client: watch::Sender<Option<FeedbackDispatcher>>,
}

impl PreparedPad {
	/// A relay for the feedback of a pad whose client is not there yet: it keeps the requests for
	/// motion events and drops the rest (rumble for nobody), and passes everything on once the
	/// client is there.
	fn relay(profile: virtual_pad::ProfileKind) -> (Self, mpsc::Sender<FeedbackCommand>) {
		let (feedback_tx, mut feedback_rx) = mpsc::channel::<FeedbackCommand>(64);
		let (client, mut client_rx) = watch::channel::<Option<FeedbackDispatcher>>(None);
		tokio::task::spawn_local(async move {
			let mut waiting = Vec::new();
			loop {
				tokio::select! {
					command = feedback_rx.recv() => {
						let Some(command) = command else { return };
						let target = client_rx.borrow().clone();
						match target {
							Some(target) => {
								if target.is_retired() {
									return;
								}
								target.send(command);
							},
							None => {
								if matches!(command, FeedbackCommand::EnableMotionEvent(_)) {
									waiting.push(command);
								}
							},
						}
					},
					changed = client_rx.changed() => {
						if changed.is_err() {
							// The pad was given to its controller or dropped; pass on what is left.
							let target = client_rx.borrow().clone();
							if let Some(target) = target {
								if target.is_retired() {
									return;
								}
								for command in waiting.drain(..) {
									target.send(command);
								}
								while let Some(command) = feedback_rx.recv().await {
									if target.is_retired() {
										return;
									}
									target.send(command);
								}
							}
							return;
						}
						let target = client_rx.borrow_and_update().clone();
						if let Some(target) = target {
							if target.is_retired() {
								return;
							}
							for command in waiting.drain(..) {
								target.send(command);
							}
						}
					},
				}
			}
		});
		(Self { profile, client }, feedback_tx)
	}

	/// Bind this prepared pad's relay to the client's feedback channel at the slot boundary,
	/// so a subsequent direct replacement retires any still-queued relay feedback.
	fn bind(self, feedback_tx: mpsc::Sender<FeedbackCommand>, slot: u16) {
		let dispatcher = FeedbackDispatcher::new(feedback_tx, slot);
		self.client.send_replace(Some(dispatcher));
	}
}

impl GamepadSlot {
	async fn new(
		info: &GamepadInfo,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		config: &GamepadConfig,
		timer_wake: Arc<Notify>,
		device_tag: &str,
		pad_base: u8,
	) -> Result<Self, ()> {
		let gamepad = Gamepad::new(info, pad_base.wrapping_add(info.index), feedback_tx, device_tag, config).await?;
		Ok(Self {
			gamepad,
			remap: HoldToHome::new(config),
			index: info.index,
			timer_wake,
			home_rumble_intensity: config.home_button.rumble_intensity,
			home_rumble_duration: Duration::from_millis(config.home_button.rumble_duration_ms),
			home_rumble_off_at: None,
			prepared: None,
		})
	}

	/// Give a prepared pad to its client: its feedback goes to `feedback_tx` from now on.
	fn take(&mut self, feedback_tx: &mpsc::Sender<FeedbackCommand>) {
		if let Some(prepared) = self.prepared.take() {
			tracing::info!(
				index = self.index,
				"The client's controller takes the pad prepared at launch."
			);
			prepared.bind(feedback_tx.clone(), u16::from(self.index));
		}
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
		self.gamepad.send_rumble(low_frequency, high_frequency);
	}
}

async fn run_gamepad_handler(
	gamepad_queue: Arc<GamepadEventQueue>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	gamepad_config: GamepadConfig,
	device_tag: String,
	pad_base: u8,
	prepared: Vec<crate::extensions::PreparedController>,
	trouble: Arc<Trouble>,
) {
	let _session_stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::InputHandlerStopped);
	let _delay_stop = stop_session_manager.delay_shutdown_token();

	let gamepads = Arc::new(Mutex::new([const { None }; MAX_GAMEPAD_SLOTS]));
	// The identity a client sent for each controller, for its next arrival.
	let mut identities: [Option<ControllerIdentity>; 16] = [None; 16];
	let timer_wake = Arc::new(Notify::new());

	// Spawn a timer task that advances gamepads with pending deadlines.
	let gamepads_timer = gamepads.clone();
	let timer_wake_for_timer = timer_wake.clone();
	tokio::task::spawn_local(run_timer_task(gamepads_timer, timer_wake_for_timer));

	// The client's controllers get their pads now, before the game looks for them.
	for controller in &prepared {
		let Some(info) = GamepadInfo::prepared(controller) else {
			tracing::debug!("Not preparing a controller of an unknown kind: {controller:?}");
			continue;
		};
		let (relay, feedback_tx) = PreparedPad::relay(gamepad_config.profile_for(&info));
		if let Ok(mut slot) = GamepadSlot::new(
			&info,
			feedback_tx,
			&gamepad_config,
			timer_wake.clone(),
			&device_tag,
			pad_base,
		)
		.await
		{
			tracing::info!(index = info.index, "Prepared a pad for a controller of the launch.");
			slot.prepared = Some(relay);
			gamepads.lock().await[usize::from(info.index)] = Some(slot);
		}
	}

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
			InputEvent::ControllerIdentity(identity) => {
				tracing::debug!("Controller identity: {identity:?}");
				if let Some(slot) = identities.get_mut(usize::from(identity.index)) {
					*slot = Some(identity);
				}
			},
			InputEvent::GamepadInfo(mut gamepad) => {
				gamepad.identity = identities.get(usize::from(gamepad.index)).copied().flatten();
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
					let mut gamepads = gamepads.lock().await;
					// A pad prepared at launch: the controller takes it when it is the kind it
					// asks for, and gets a new one otherwise.
					let profile = gamepad_config.profile_for(&gamepad);
					if let Some(slot) = gamepads[idx].as_mut()
						&& let Some(prepared) = slot.prepared.as_ref()
					{
						if prepared.profile == profile {
							slot.take(&feedback_tx);
						} else {
							tracing::info!(
								index = idx,
								"The controller is not the kind prepared at launch; replacing its pad."
							);
							gamepads[idx] = None;
						}
					}
					if let Some(slot) = gamepads[idx].as_mut() {
						if slot.gamepad.gains_haptics(&gamepad) {
							tracing::info!(index = idx, "The client now plays the haptics; replacing its pad.");
							gamepads[idx] = None;
						} else {
							slot.gamepad.set_capabilities(&gamepad);
						}
					}
					gamepads[idx].is_none()
				};

				if needs_create {
					let new_slot = GamepadSlot::new(
						&gamepad,
						feedback_tx,
						&gamepad_config,
						timer_wake.clone(),
						&device_tag,
						pad_base,
					)
					.await;
					trouble.no_pad.store(new_slot.is_err(), Ordering::Relaxed);
					if let Ok(new_slot) = new_slot {
						gamepads.lock().await[idx] = Some(new_slot);
					}
				}
			},
			InputEvent::PadSound(message) => {
				if let Some(slot) = gamepads.lock().await[usize::from(message.pad())].as_ref() {
					slot.gamepad.sound_message(&message);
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
						pad_base,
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
						// A prepared pad used before its arrival is the client's all the same.
						slot.take(&feedback_tx);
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
		rotation: pen.barrel_roll.map(f64::from),
		buttons,
	})
}

/// A point of a second screen's stream of `stream` size, which a client gives on a screen of
/// `screen` size: where it is on the second output, which has the stream's size.
fn second_screen_point(point: (f64, f64), screen: (f64, f64), stream: (u32, u32)) -> (f64, f64) {
	let scale = |value: f64, from: f64, to: u32| {
		if from <= 0.0 {
			return 0.0;
		}
		(value / from * f64::from(to)).clamp(0.0, f64::from(to.saturating_sub(1)))
	};
	(scale(point.0, screen.0, stream.0), scale(point.1, screen.1, stream.1))
}

#[cfg(test)]
mod tests {
	use super::InputEvent;

	#[test]
	fn a_second_screen_point_lands_on_the_second_output() {
		assert_eq!(
			super::second_screen_point((640.0, 360.0), (1280.0, 720.0), (1920, 1080)),
			(960.0, 540.0)
		);
		assert_eq!(
			super::second_screen_point((2000.0, -5.0), (1280.0, 720.0), (1920, 1080)),
			(1919.0, 0.0)
		);
		assert_eq!(
			super::second_screen_point((1.0, 1.0), (0.0, 0.0), (1920, 1080)),
			(0.0, 0.0)
		);
	}

	#[test]
	fn each_guest_numbers_its_pads_apart() {
		use super::Client;
		assert_eq!(Client::Owner.pad_base(), 0);
		let first = Client::Guest {
			id: 1,
			stream: (1, 1),
			second_screen: false,
		}
		.pad_base();
		let second = Client::Guest {
			id: 2,
			stream: (1, 1),
			second_screen: false,
		}
		.pad_base();
		assert_eq!((first, second), (16, 32));
		// The 16th guest of a session reuses the first one's numbers, never the owner's.
		assert_eq!(
			Client::Guest {
				id: 16,
				stream: (1, 1),
				second_screen: false
			}
			.pad_base(),
			16
		);
		assert_eq!(
			Client::Guest {
				id: 15,
				stream: (1, 1),
				second_screen: false
			}
			.pad_base(),
			240
		);
	}

	#[test]
	fn parses_utf8_text_event() {
		let payload = [0x17, 0x00, 0x00, 0x00, b'h', b'e', b'y'];
		assert!(matches!(
			InputEvent::from_bytes(&payload),
			Ok(InputEvent::Utf8Text(text)) if text == "hey"
		));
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
			barrel_roll: Some(45),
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
		assert_eq!(event.rotation, Some(45.0));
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

	fn make_gamepad_touch(index: u8, event_type: u8, pointer_id: u32, x: f32, y: f32) -> super::GamepadTouch {
		let mut bytes = Vec::with_capacity(20);
		bytes.push(index);
		bytes.push(event_type);
		bytes.push(0); // reserved
		bytes.push(0); // touchpad
		bytes.extend_from_slice(&pointer_id.to_le_bytes());
		bytes.extend_from_slice(&x.to_le_bytes());
		bytes.extend_from_slice(&y.to_le_bytes());
		bytes.extend_from_slice(&1.0f32.to_le_bytes());
		super::GamepadTouch::from_bytes(&bytes).unwrap()
	}

	#[tokio::test]
	async fn gamepad_queue_coalesces_analog_burst_in_place() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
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

		let mut observed = Vec::new();
		for _ in 0..2 {
			let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)), _)) = queue.pop().await
			else {
				panic!("expected GamepadUpdate");
			};
			let mut pad = super::virtual_pad::PadState::default();
			update.apply_to_pad_state(&mut pad);
			observed.push((update.button_flags(), pad.left_stick.0));
		}
		assert_eq!(observed, vec![(0x1000, 60), (0, 100)]);
	}

	#[tokio::test]
	async fn gamepad_queue_preserves_trigger_taps_during_consumer_stall() {
		for &(name, sequence) in &[
			("full tap 0->255->0", [0u8, 255, 0].as_slice()),
			("partial tap 0->64->0", [0u8, 64, 0].as_slice()),
			("full->partial->release 0->255->16->0", [0u8, 255, 16, 0].as_slice()),
		] {
			let queue = super::GamepadEventQueue::new();
			let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
				.unwrap();
			let _ = queue.pop().await;

			for &trigger in sequence {
				queue
					.push(
						InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, 0, trigger, 0, (0, 0), (0, 0))),
						feedback_tx.clone(),
					)
					.unwrap();
			}

			let mut pad = super::virtual_pad::PadState::default();
			let mut observed = Vec::new();
			for _ in 0..sequence.len() {
				let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)), _)) = queue.pop().await
				else {
					panic!("{name}: expected GamepadUpdate");
				};
				update.apply_to_pad_state(&mut pad);
				observed.push(pad.left_trigger);
			}
			assert_eq!(observed, sequence, "{name}: trigger transitions must not collapse");
		}
	}

	#[tokio::test]
	async fn gamepad_queue_evicts_oldest_per_slot_update_and_aux_on_saturation() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		// Push more distinct button transitions than MAX_QUEUED_UPDATES_PER_SLOT.
		let total_updates = super::MAX_QUEUED_UPDATES_PER_SLOT + 10;
		for i in 0..total_updates {
			let buttons = (i % 2) as u32;
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0001, buttons, 0, 0, (i as i16, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		// Push more aux events than MAX_QUEUED_AUX_EVENTS.
		let total_aux = super::MAX_QUEUED_AUX_EVENTS + 12;
		for i in 0..total_aux {
			queue
				.push(
					InputEvent::GamepadMotion(make_gamepad_motion(0, i as f32)),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.slot_updates[0], super::MAX_QUEUED_UPDATES_PER_SLOT);
			assert_eq!(state.aux_events, super::MAX_QUEUED_AUX_EVENTS);
		}

		let mut popped_updates = Vec::new();
		let mut popped_aux = 0usize;
		queue.close();
		while let Some((event, _)) = queue.pop().await {
			match event {
				super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update)) => {
					let mut pad = super::virtual_pad::PadState::default();
					update.apply_to_pad_state(&mut pad);
					popped_updates.push(pad.left_stick.0);
				},
				super::GamepadQueueEvent::Input(InputEvent::GamepadMotion(_)) => popped_aux += 1,
				other => panic!("unexpected event: {other:?}"),
			}
		}
		assert_eq!(popped_updates.len(), super::MAX_QUEUED_UPDATES_PER_SLOT);
		assert_eq!(popped_updates.first().copied(), Some(10));
		assert_eq!(popped_updates.last().copied(), Some((total_updates - 1) as i16));
		assert_eq!(popped_aux, super::MAX_QUEUED_AUX_EVENTS);
	}

	#[tokio::test]
	async fn gamepad_queue_lifecycle_overflow_resyncs_only_affected_slots_and_preserves_identity() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		// Connect slot 0 and pop it so slot 0 is unaffected by the overflow on slot 1.
		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();
		let _ = queue.pop().await;

		let identity = super::ControllerIdentity {
			index: 1,
			vendor: 0x054C,
			product: 0x09CC,
		};
		queue
			.push(InputEvent::ControllerIdentity(identity), feedback_tx.clone())
			.unwrap();

		// Overflow lifecycle queue on slot 1 while keeping slot 0 connected.
		for i in 0..=super::MAX_QUEUED_LIFECYCLE_EVENTS {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
				.unwrap();
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0003, 0, 0, 0, (i as i16, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		queue.close();
		let mut events = Vec::new();
		while let Some((event, _)) = queue.pop().await {
			events.push(event);
		}

		// First event must be Resync affecting only slot 1 (bit 1), NOT slot 0 (bit 0).
		assert!(matches!(
			events[0],
			super::GamepadQueueEvent::Resync { reset_mask: 0x0002 }
		));
		// Followed by ControllerIdentity(1) then GamepadInfo(1) then latest GamepadUpdate(1).
		assert!(matches!(
			events[1],
			super::GamepadQueueEvent::Input(InputEvent::ControllerIdentity(id)) if id == identity
		));
		assert!(matches!(
			events[2],
			super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(ref info)) if info.index == 1
		));
		assert!(matches!(
			events[3],
			super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(ref u)) if u.index == 1 && u.active_gamepad_mask == 0x0003
		));
	}

	#[tokio::test]
	async fn gamepad_queue_lifecycle_overflow_final_disconnect_does_not_recreate() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		for _ in 0..super::MAX_QUEUED_LIFECYCLE_EVENTS {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
				.unwrap();
		}
		// Final event disconnects slot 0 (active_gamepad_mask == 0) and triggers overflow resync.
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(0, 0x0000, 0, 0, 0, (0, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();

		queue.close();
		let mut events = Vec::new();
		while let Some((event, _)) = queue.pop().await {
			events.push(event);
		}
		assert_eq!(events.len(), 1);
		assert!(matches!(
			events[0],
			super::GamepadQueueEvent::Resync { reset_mask: 0x0001 }
		));
	}

	#[tokio::test]
	async fn gamepad_queue_haptics_flood_is_bounded() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		for _ in 0..200 {
			queue
				.push(InputEvent::GamepadEnableHaptics, feedback_tx.clone())
				.unwrap();
		}
		let state = queue.state.lock().unwrap();
		assert!(state.entries.len() <= super::MAX_QUEUED_LIFECYCLE_EVENTS);
	}

	#[tokio::test]
	async fn isolated_input_dispatch_stall_comparison_vs_mpsc_channel_10() {
		use std::time::{Duration, Instant};
		let stall = Duration::from_millis(50);
		let burst_len = 500i16;
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(64);

		// 1. Baseline (upstream-main): mpsc::channel(10) blocks caller on the 11th event during a worker stall.
		let (base_tx, mut base_rx) = tokio::sync::mpsc::channel::<(InputEvent, _)>(10);
		let base_worker = tokio::spawn(async move {
			tokio::time::sleep(stall).await;
			let mut count = 0usize;
			while base_rx.recv().await.is_some() {
				count += 1;
			}
			count
		});
		let base_start = Instant::now();
		for i in 1..=burst_len {
			let update = make_gamepad_update(0, 0x0001, 0, 0, 0, (i, -i), (0, 0));
			base_tx
				.send((InputEvent::GamepadUpdate(update), feedback_tx.clone()))
				.await
				.unwrap();
		}
		let base_dispatch_elapsed = base_start.elapsed();
		drop(base_tx);
		let base_received = base_worker.await.unwrap();

		// 2. Candidate: GamepadEventQueue returns synchronously without stalling the control loop.
		let queue = std::sync::Arc::new(super::GamepadEventQueue::new());
		let worker_queue = queue.clone();
		let cand_worker = tokio::spawn(async move {
			tokio::time::sleep(stall).await;
			let mut count = 0usize;
			while worker_queue.pop().await.is_some() {
				count += 1;
			}
			count
		});
		let cand_start = Instant::now();
		for i in 1..=burst_len {
			let update = make_gamepad_update(0, 0x0001, 0, 0, 0, (i, -i), (0, 0));
			queue
				.push(InputEvent::GamepadUpdate(update), feedback_tx.clone())
				.unwrap();
		}
		let cand_dispatch_elapsed = cand_start.elapsed();
		queue.close();
		let cand_received = cand_worker.await.unwrap();

		eprintln!(
			"isolated input dispatch (50ms stall, {burst_len} updates): baseline mpsc(10)={base_dispatch_elapsed:?} ({base_received} drained) vs GamepadEventQueue={cand_dispatch_elapsed:?} ({cand_received} drained)"
		);

		assert!(
			base_dispatch_elapsed >= Duration::from_millis(40),
			"baseline mpsc(10) should stall caller during worker pause (got {base_dispatch_elapsed:?})"
		);
		assert!(
			cand_dispatch_elapsed < Duration::from_millis(20),
			"GamepadEventQueue dispatch must not wait for worker stall (got {cand_dispatch_elapsed:?})"
		);
		assert_eq!(base_received, burst_len as usize);
		// Initial auto-connect lifecycle event + 1 coalesced steady-state update = 2 entries.
		assert_eq!(cand_received, 2);
	}

	#[tokio::test]
	async fn gamepad_queue_retains_touch_release_and_cancel_all_under_motion_saturation() {
		let layout = super::gamepad::TouchLayout::new(super::virtual_pad::ProfileKind::DualSense, false);

		for &(release_name, release_type) in &[
			("UP", super::GamepadTouch::UP),
			("CANCEL_ALL", super::GamepadTouch::CANCEL_ALL),
		] {
			for &motion_count in &[super::MAX_QUEUED_AUX_EVENTS - 1, super::MAX_QUEUED_AUX_EVENTS] {
				let queue = super::GamepadEventQueue::new();
				let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);
				let mut pad = super::virtual_pad::PadState::default();
				let mut next_touch_id = 0u8;

				// Connect pad and consume DOWN so contact 0 is active on the virtual pad.
				queue
					.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
					.unwrap();
				let _ = queue.pop().await;

				queue
					.push(
						InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::DOWN, 0, 0.5, 0.5)),
						feedback_tx.clone(),
					)
					.unwrap();
				let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(down)), _)) = queue.pop().await
				else {
					panic!("{release_name} ({motion_count} motions): expected DOWN");
				};
				layout.apply_to_pad_state(&down, &mut next_touch_id, &mut pad);
				assert!(
					pad.touch[0].active,
					"{release_name} ({motion_count} motions): contact must be active after DOWN"
				);

				// Queue release (UP or CANCEL_ALL) followed by 63 or 64 motion samples before the next drain.
				queue
					.push(
						InputEvent::GamepadTouch(make_gamepad_touch(0, release_type, 0, 0.5, 0.5)),
						feedback_tx.clone(),
					)
					.unwrap();
				for i in 0..motion_count {
					queue
						.push(
							InputEvent::GamepadMotion(make_gamepad_motion(0, i as f32)),
							feedback_tx.clone(),
						)
						.unwrap();
				}

				{
					let state = queue.state.lock().unwrap();
					assert_eq!(state.aux_events, super::MAX_QUEUED_AUX_EVENTS);
				}

				queue.close();
				while let Some((event, _)) = queue.pop().await {
					if let super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(touch)) = event {
						layout.apply_to_pad_state(&touch, &mut next_touch_id, &mut pad);
					}
				}

				assert!(
					!pad.touch[0].active,
					"{release_name} ({motion_count} motions): final contact must be inactive after drain"
				);
			}
		}
	}

	#[tokio::test]
	async fn gamepad_queue_resynchronizes_touch_state_on_non_replaceable_touch_overflow() {
		let layout = super::gamepad::TouchLayout::new(super::virtual_pad::ProfileKind::DualSense, false);
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);
		let mut pad = super::virtual_pad::PadState::default();
		let mut next_touch_id = 0u8;

		// Consume DOWN on pointer 0 so contact 0 is active.
		queue
			.push(
				InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::DOWN, 0, 0.25, 0.5)),
				feedback_tx.clone(),
			)
			.unwrap();
		let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(down)), _)) = queue.pop().await else {
			panic!("expected DOWN");
		};
		layout.apply_to_pad_state(&down, &mut next_touch_id, &mut pad);
		assert!(pad.touch[0].active);

		// Queue UP on pointer 0, then overflow the aux queue with non-replaceable DOWN/UP transitions
		// on pointer 1 so UP on pointer 0 is evicted.
		queue
			.push(
				InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::UP, 0, 0.25, 0.5)),
				feedback_tx.clone(),
			)
			.unwrap();
		for i in 0..super::MAX_QUEUED_AUX_EVENTS {
			let event_type = if i % 2 == 0 {
				super::GamepadTouch::DOWN
			} else {
				super::GamepadTouch::UP
			};
			queue
				.push(
					InputEvent::GamepadTouch(make_gamepad_touch(0, event_type, 1, 0.75, 0.5)),
					feedback_tx.clone(),
				)
				.unwrap();
		}

		// A subsequent motion sample must not evict any queued touch transition either.
		queue
			.push(
				InputEvent::GamepadMotion(make_gamepad_motion(0, 1.0)),
				feedback_tx.clone(),
			)
			.unwrap();

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.aux_events, super::MAX_QUEUED_AUX_EVENTS);
		}

		queue.close();
		while let Some((event, _)) = queue.pop().await {
			if let super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(touch)) = event {
				layout.apply_to_pad_state(&touch, &mut next_touch_id, &mut pad);
			}
		}

		assert!(
			!pad.touch[0].active,
			"evicted pointer 0 UP must be resynchronized via CANCEL_ALL so contact 0 ends inactive"
		);
		assert!(!pad.touch[1].active, "pointer 1 ended on UP and must also be inactive");
	}

	#[tokio::test(flavor = "current_thread")]
	async fn prepared_pad_relay_retires_stale_feedback_on_direct_replacement() {
		use super::gamepad::{FeedbackDispatcher, request_motion_events};
		use super::virtual_pad::ProfileKind;
		use crate::session::stream::control::FeedbackCommand;
		use crate::session::stream::control::feedback::RumbleCommand;

		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let local = tokio::task::LocalSet::new();
		local
			.run_until(async {
				let (client_tx, mut client_rx) = tokio::sync::mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
				let pad_id = 1u16;

				// Prepare a pad relay and bind it to the client channel as in GamepadSlot::take.
				let (prepared, relay_tx) = super::PreparedPad::relay(ProfileKind::DualSense);
				let old_dispatcher = FeedbackDispatcher::new(relay_tx, pad_id);
				prepared.bind(client_tx.clone(), pad_id);

				// Queue 45000 via the relay, drop the old dispatcher, then send motion requests
				// and rumble 0 through a direct replacement before yielding (even with an empty client channel).
				old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
					id: pad_id,
					low_frequency: 45_000,
					high_frequency: 45_000,
				}));
				drop(old_dispatcher);

				let replacement = FeedbackDispatcher::new(client_tx.clone(), pad_id);
				request_motion_events(ProfileKind::DualSense, pad_id, &replacement);
				replacement.send(FeedbackCommand::Rumble(RumbleCommand {
					id: pad_id,
					low_frequency: 0,
					high_frequency: 0,
				}));
				drop(replacement);
				drop(client_tx);

				let mut enabled_motion_axes = Vec::new();
				let mut pad_rumbles = Vec::new();
				while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), client_rx.recv())
					.await
					.expect("client feedback drain should not stall")
				{
					match command {
						FeedbackCommand::EnableMotionEvent(cmd) if cmd.id == pad_id => {
							enabled_motion_axes.push((cmd.motion_type, cmd.report_rate));
						},
						FeedbackCommand::Rumble(cmd) if cmd.id == pad_id => {
							pad_rumbles.push((cmd.low_frequency, cmd.high_frequency));
						},
						_ => {},
					}
				}

				assert_eq!(
					enabled_motion_axes,
					vec![(1, 100), (2, 100)],
					"both DualSense motion axes must arrive for the direct replacement pad"
				);
				assert_eq!(
					pad_rumbles,
					vec![(0, 0)],
					"stale relay rumble 45000 must be retired at the client slot boundary and never overtake 0"
				);
			})
			.await;
	}

	#[tokio::test(flavor = "current_thread")]
	async fn prepared_pad_relay_reissues_stop_when_start_already_reached_client() {
		use super::gamepad::{FeedbackDispatcher, request_motion_events};
		use super::virtual_pad::ProfileKind;
		use crate::session::stream::control::FeedbackCommand;
		use crate::session::stream::control::feedback::RumbleCommand;

		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let local = tokio::task::LocalSet::new();
		local
			.run_until(async {
				let (client_tx, mut client_rx) = tokio::sync::mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
				let pad_id = 1u16;

				let (prepared, relay_tx) = super::PreparedPad::relay(ProfileKind::DualSense);
				let old_dispatcher = FeedbackDispatcher::new(relay_tx, pad_id);
				prepared.bind(client_tx.clone(), pad_id);

				// Send rumble 45000 through the relay and let it reach the client channel.
				old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
					id: pad_id,
					low_frequency: 45_000,
					high_frequency: 45_000,
				}));
				let first = tokio::time::timeout(std::time::Duration::from_secs(1), client_rx.recv())
					.await
					.expect("initial relay rumble should reach client")
					.expect("client channel should remain open");
				assert!(matches!(
					first,
					FeedbackCommand::Rumble(RumbleCommand {
						id: 1,
						low_frequency: 45_000,
						high_frequency: 45_000
					})
				));

				// Queue stop via the relay, drop the old dispatcher, and before yielding replace
				// directly with motion requests only (no new rumble).
				old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
					id: pad_id,
					low_frequency: 0,
					high_frequency: 0,
				}));
				drop(old_dispatcher);

				let replacement = FeedbackDispatcher::new(client_tx.clone(), pad_id);
				request_motion_events(ProfileKind::DualSense, pad_id, &replacement);
				drop(replacement);
				drop(client_tx);

				let mut enabled_motion_axes = Vec::new();
				let mut pad_rumbles = Vec::new();
				while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), client_rx.recv())
					.await
					.expect("client feedback drain should not stall")
				{
					match command {
						FeedbackCommand::EnableMotionEvent(cmd) if cmd.id == pad_id => {
							enabled_motion_axes.push((cmd.motion_type, cmd.report_rate));
						},
						FeedbackCommand::Rumble(cmd) if cmd.id == pad_id => {
							pad_rumbles.push((cmd.low_frequency, cmd.high_frequency));
						},
						_ => {},
					}
				}

				assert_eq!(
					pad_rumbles,
					vec![(0, 0)],
					"replacement must reissue a single stop when the relay's start already reached the client"
				);
				assert_eq!(
					enabled_motion_axes,
					vec![(1, 100), (2, 100)],
					"both DualSense motion axes must arrive for the replacement pad"
				);
			})
			.await;
	}

	#[tokio::test]
	async fn gamepad_queue_lifecycle_resync_preserves_prepared_pad_and_explicit_disconnect_still_works() {
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		// Pad 0 was prepared at launch (no arrival sent to the queue yet).
		// Slot 1 reports active mask 0x0003 (both pad 0 and pad 1 active), then overflows
		// the lifecycle queue with slot 1 arrivals.
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0003, 0, 0, 0, (10, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		for _ in 0..super::MAX_QUEUED_LIFECYCLE_EVENTS {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
				.unwrap();
		}

		// Drain the resync sequence without closing the queue yet.
		let mut resync_events = Vec::new();
		for _ in 0..3 {
			let (event, _) = queue.pop().await.expect("expected resync event");
			resync_events.push(event);
		}

		assert!(matches!(
			resync_events[0],
			super::GamepadQueueEvent::Resync { reset_mask: 0x0002 }
		));
		assert!(matches!(
			resync_events[1],
			super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(ref info)) if info.index == 1
		));
		assert!(matches!(
			resync_events[2],
			super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(ref u))
				if u.index == 1 && u.active_gamepad_mask == 0x0003
		));

		// A subsequent explicit 0x0002 must still be treated as disconnecting pad 0.
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0002, 0, 0, 0, (20, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.reported_active_mask, 0x0002);
			assert!(matches!(
				state.entries.back().map(|e| e.kind),
				Some(super::QueueEntryKind::Lifecycle { affected_mask: 0x0001 })
			));
		}

		let (disconnect_event, _) = queue.pop().await.expect("expected disconnect update");
		assert!(matches!(
			disconnect_event,
			super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(ref u))
				if u.index == 1 && u.active_gamepad_mask == 0x0002
		));
	}

	#[tokio::test]
	async fn gamepad_queue_evicts_replaceable_touch_move_before_pad_sound_status() {
		let layout = super::gamepad::TouchLayout::new(super::virtual_pad::ProfileKind::DualSense, false);
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);
		let mut pad = super::virtual_pad::PadState::default();
		let mut next_touch_id = 0u8;

		// Consume DOWN so pointer 0 is active on the virtual pad.
		queue
			.push(
				InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::DOWN, 0, 0.5, 0.5)),
				feedback_tx.clone(),
			)
			.unwrap();
		let Some((super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(down)), _)) = queue.pop().await else {
			panic!("expected DOWN");
		};
		layout.apply_to_pad_state(&down, &mut next_touch_id, &mut pad);
		assert!(pad.touch[0].active);

		// Queue one PadSound::Status and 63 touch moves (filling MAX_QUEUED_AUX_EVENTS), then touch UP.
		queue
			.push(
				InputEvent::PadSound(super::PadSoundMessage::Status { pad: 0, flags: 0x03 }),
				feedback_tx.clone(),
			)
			.unwrap();
		for i in 0..(super::MAX_QUEUED_AUX_EVENTS - 1) {
			let x = (i as f32) / (super::MAX_QUEUED_AUX_EVENTS as f32);
			queue
				.push(
					InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::MOVE, 0, x, 0.5)),
					feedback_tx.clone(),
				)
				.unwrap();
		}
		queue
			.push(
				InputEvent::GamepadTouch(make_gamepad_touch(0, super::GamepadTouch::UP, 0, 0.9, 0.5)),
				feedback_tx.clone(),
			)
			.unwrap();

		{
			let state = queue.state.lock().unwrap();
			assert_eq!(state.aux_events, super::MAX_QUEUED_AUX_EVENTS);
			assert_eq!(state.touch_resync_mask, 0);
		}

		queue.close();
		let mut saw_status = false;
		let mut move_count = 0usize;
		while let Some((event, _)) = queue.pop().await {
			match event {
				super::GamepadQueueEvent::Input(InputEvent::PadSound(super::PadSoundMessage::Status {
					pad: 0,
					flags: 0x03,
				})) => {
					saw_status = true;
				},
				super::GamepadQueueEvent::Input(InputEvent::GamepadTouch(touch)) => {
					if touch.is_replaceable() {
						move_count += 1;
					}
					layout.apply_to_pad_state(&touch, &mut next_touch_id, &mut pad);
				},
				other => panic!("unexpected event: {other:?}"),
			}
		}

		assert!(
			saw_status,
			"PadSound::Status must not be evicted when replaceable touch moves are queued"
		);
		assert_eq!(
			move_count,
			super::MAX_QUEUED_AUX_EVENTS - 2,
			"one replaceable touch move should have been evicted to make room for UP"
		);
		assert!(
			!pad.touch[0].active,
			"touch UP transition must be preserved so contact 0 ends inactive"
		);
	}

	#[tokio::test]
	async fn gamepad_queue_lifecycle_resync_replays_identity_without_resetting_prepared_pad() {
		let ds4_identity = super::ControllerIdentity {
			index: 0,
			vendor: 0x054C,
			product: 0x09CC,
		};

		// Test both overflow boundaries:
		// - 31 slot-1 arrivals: ControllerIdentity(0) is event 33 and overflows before GamepadInfo(0).
		// - 30 slot-1 arrivals: ControllerIdentity(0) is event 32 and GamepadInfo(0) overflows at event 33.
		for &(slot1_arrivals, expect_pad0_reset) in &[
			(super::MAX_QUEUED_LIFECYCLE_EVENTS - 1, false),
			(super::MAX_QUEUED_LIFECYCLE_EVENTS - 2, true),
		] {
			let queue = super::GamepadEventQueue::new();
			let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

			// Pad 0 is prepared at launch (consumer holds it; queue has not seen slot 0 yet).
			queue
				.push(
					InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0003, 0, 0, 0, (10, 0), (0, 0))),
					feedback_tx.clone(),
				)
				.unwrap();
			for _ in 0..slot1_arrivals {
				queue
					.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
					.unwrap();
			}
			queue
				.push(InputEvent::ControllerIdentity(ds4_identity), feedback_tx.clone())
				.unwrap();
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
				.unwrap();

			queue.close();

			let mut pad0_prepared = true;
			let mut pad0_identity: Option<super::ControllerIdentity> = None;
			let mut observed_identity_on_arrival: Option<Option<super::ControllerIdentity>> = None;
			let mut pad0_prepared_at_arrival: Option<bool> = None;
			let mut resync_masks = Vec::new();

			while let Some((event, _)) = queue.pop().await {
				match event {
					super::GamepadQueueEvent::Resync { reset_mask } => {
						resync_masks.push(reset_mask);
						if reset_mask & 0x0001 != 0 {
							pad0_prepared = false;
						}
					},
					super::GamepadQueueEvent::Input(InputEvent::ControllerIdentity(identity))
						if identity.index == 0 =>
					{
						pad0_identity = Some(identity);
					},
					super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(info)) if info.index == 0 => {
						observed_identity_on_arrival = Some(pad0_identity);
						pad0_prepared_at_arrival = Some(pad0_prepared);
					},
					super::GamepadQueueEvent::Input(InputEvent::GamepadUpdate(update))
						if update.active_gamepad_mask & 0x0001 == 0 =>
					{
						pad0_prepared = false;
					},
					_ => {},
				}
			}

			let expected_mask = if expect_pad0_reset { 0x0003 } else { 0x0002 };
			assert_eq!(
				resync_masks,
				vec![expected_mask],
				"slot1_arrivals={slot1_arrivals}: unexpected reset_mask"
			);
			assert_eq!(
				observed_identity_on_arrival,
				Some(Some(ds4_identity)),
				"slot1_arrivals={slot1_arrivals}: DualShock 4 identity must be replayed before GamepadInfo(0)"
			);
			assert_eq!(
				pad0_prepared_at_arrival,
				Some(!expect_pad0_reset),
				"slot1_arrivals={slot1_arrivals}: prepared pad 0 must not be reset solely for ControllerIdentity"
			);
		}
	}

	#[tokio::test]
	async fn gamepad_queue_repeated_lifecycle_overflow_retains_identity_without_resetting_slot() {
		let ds4_identity = super::ControllerIdentity {
			index: 0,
			vendor: 0x054C,
			product: 0x09CC,
		};
		let queue = super::GamepadEventQueue::new();
		let (feedback_tx, _feedback_rx) = tokio::sync::mpsc::channel(4);

		// First overflow happens on ControllerIdentity(0).
		queue
			.push(
				InputEvent::GamepadUpdate(make_gamepad_update(1, 0x0003, 0, 0, 0, (10, 0), (0, 0))),
				feedback_tx.clone(),
			)
			.unwrap();
		for _ in 0..(super::MAX_QUEUED_LIFECYCLE_EVENTS - 1) {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
				.unwrap();
		}
		queue
			.push(InputEvent::ControllerIdentity(ds4_identity), feedback_tx.clone())
			.unwrap();

		// Trigger a second overflow on slot 1 before GamepadInfo(0) arrives.
		for _ in 0..super::MAX_QUEUED_LIFECYCLE_EVENTS {
			queue
				.push(InputEvent::GamepadInfo(make_gamepad_info(1)), feedback_tx.clone())
				.unwrap();
		}
		queue
			.push(InputEvent::GamepadInfo(make_gamepad_info(0)), feedback_tx.clone())
			.unwrap();

		queue.close();

		let mut events = Vec::new();
		while let Some((event, _)) = queue.pop().await {
			events.push(event);
		}

		assert!(matches!(
			events[0],
			super::GamepadQueueEvent::Resync { reset_mask: 0x0002 }
		));
		let identity_pos = events
			.iter()
			.position(
				|e| matches!(e, super::GamepadQueueEvent::Input(InputEvent::ControllerIdentity(id)) if *id == ds4_identity),
			)
			.expect("ControllerIdentity(0) must survive repeated lifecycle overflow");
		let info0_pos = events
			.iter()
			.position(
				|e| matches!(e, super::GamepadQueueEvent::Input(InputEvent::GamepadInfo(info)) if info.index == 0),
			)
			.expect("GamepadInfo(0) must be present");
		assert!(
			identity_pos < info0_pos,
			"ControllerIdentity(0) must be replayed before GamepadInfo(0)"
		);
	}
}
