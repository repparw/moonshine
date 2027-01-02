use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};

use serde::{Deserialize, Serialize};
use strum_macros::FromRepr;
use tokio::sync::{Notify, mpsc};

use super::pad_sound::{self, PadSound, PadSoundConfig, PadSoundMessage};
use super::virtual_pad::usb::UsbPad;
use super::virtual_pad::{self, Feedback, PadState, ProfileKind, TouchPoint, VirtualPad};
use crate::session::stream::audio::pipewire::pad_card::PadCard;
use crate::session::stream::control::{
	FeedbackCommand,
	feedback::{EnableMotionEventCommand, RumbleCommand, RumbleTriggersCommand, SetLedCommand, TriggerEffectCommand},
};
use crate::usb::vhci::{self, Vhci};

/// Configuration for the hold-to-Home gamepad button remap.
///
/// When enabled, holding the Back/Select button for `hold_ms` emits the
/// Home/Guide button instead. A short tap (released early) still sends Back.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeButtonConfig {
	/// How long (in milliseconds) the Back button must be held before the
	/// Home/Guide button is emitted instead. While held, the Back button is
	/// withheld; a short tap (released before this duration) still emits Back.
	/// Set to 0 to disable the remap entirely (the default).
	pub hold_ms: u64,

	/// Duration (in milliseconds) of the tactile rumble pulse fired when
	/// hold-to-Home activates. Set to 0 to disable the rumble pulse.
	pub rumble_duration_ms: u64,

	/// Rumble intensity for the hold-to-Home activation pulse (0.0-1.0).
	/// 0.0 means no rumble; 1.0 is maximum intensity.
	pub rumble_intensity: f64,

	/// Suppress the physical Home/Guide button from the client gamepad.
	/// When enabled, an actual Home press from the client is dropped so it
	/// doesn't trigger the host's overlay (Steam, desktop, etc.). The
	/// hold-to-Home remap-generated Home is unaffected.
	pub suppress_home: bool,
}

impl Default for HomeButtonConfig {
	fn default() -> Self {
		Self {
			hold_ms: 0,
			rumble_duration_ms: 50,
			rumble_intensity: 0.5,
			suppress_home: false,
		}
	}
}

/// The virtual pad for a client pad of unknown kind that has motion sensors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionProfile {
	/// Such pads get an Xbox pad, and lose their motion sensors.
	Off,
	/// A DualSense (PS5) pad.
	#[default]
	Dualsense,
	/// A DualShock 4 (PS4) pad.
	Dualshock4,
	/// A Switch Pro Controller.
	SwitchPro,
	/// A Steam Controller (the 2026 model). Only Steam and SDL see it: it has no kernel driver.
	SteamController,
}

/// How the virtual DualSense is connected.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DualSenseConnection {
	/// A wired DualSense, on the kernel's USB/IP driver (`vhci-hcd`).
	#[default]
	Usb,
	/// A Bluetooth DualSense, on uhid.
	Bluetooth,
}

/// Configuration for gamepad input handling.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadConfig {
	/// Configuration for the hold-to-Home button remap.
	pub home_button: HomeButtonConfig,

	/// The virtual pad for a pad of unknown kind that has a gyroscope or an accelerometer:
	/// `"dualsense"` (the default), `"dualshock4"`, `"switch_pro"`, `"steam_controller"` (Steam
	/// and SDL only: no kernel driver binds it) or `"off"` (an Xbox pad without motion). The other
	/// kinds decide their own virtual pad: Xbox pads get an Xbox pad (with no motion sensors, as on
	/// a real Xbox pad), PlayStation pads a DualSense, Nintendo pads a Switch Pro Controller and
	/// Steam pads a Steam Controller (Moonlight 6.2 and later report a Steam Deck's own controller as
	/// a Steam pad, but not Steam's virtual Xbox pad, which Moonlight gets in the Deck's Game Mode).
	pub motion_profile: MotionProfile,

	/// How a virtual DualSense is connected: `"usb"` (the default), a wired pad with its USB sound
	/// card, or `"bluetooth"`. Some games and Protons do not know the Bluetooth one.
	///
	/// `"usb"` needs the kernel module `vhci-hcd`, and write access to its files, as USB
	/// forwarding does (`[usb]`), and a client that plays the DualSense's haptics: some games send
	/// only those to a wired pad, and no rumble. Without them, the pad is a Bluetooth one.
	pub dualsense: DualSenseConnection,

	/// The virtual pad the client picked for every one of its pads (`rlGamepad`), in place of
	/// the one each pad's kind gets.
	#[serde(skip)]
	pub(crate) profile_override: Option<super::virtual_pad::ProfileKind>,

	/// The sound cards of the pads, in a session.
	#[serde(skip)]
	pub(crate) sound: Option<PadSoundConfig>,
}

impl GamepadConfig {
	/// The virtual pad for `info`: the client's pick, or the one for its kind.
	pub(super) fn profile_for(&self, info: &GamepadInfo) -> super::virtual_pad::ProfileKind {
		self.profile_override
			.unwrap_or_else(|| info.profile(self.motion_profile))
	}

	/// Whether `info` would get a wired DualSense, but its client does not play the haptics. A game
	/// may play only the haptics on a wired one, and no rumble: the user would feel nothing.
	fn lacks_haptics(&self, info: &GamepadInfo) -> bool {
		self.profile_for(info) == ProfileKind::DualSense
			&& self.dualsense == DualSenseConnection::Usb
			&& !info.has_haptics()
	}

	/// How a virtual DualSense for `info` is connected: a client that does not play the haptics
	/// never gets a wired one.
	pub(super) fn connection_for(&self, info: &GamepadInfo) -> DualSenseConnection {
		if info.has_haptics() {
			self.dualsense
		} else {
			DualSenseConnection::Bluetooth
		}
	}
}

#[derive(Clone, Copy, Debug, FromRepr)]
#[repr(u8)]
pub(crate) enum GamepadKind {
	Unknown = 0x00,
	Xbox = 0x01,
	PlayStation = 0x02,
	Nintendo = 0x03,
	/// A Steam Controller or Steam Deck: an Xbox layout with touchpads and motion sensors.
	Steam = 0x04,
}

#[derive(Copy, Clone, Debug)]
#[repr(u16)]
enum GamepadCapability {
	/// Reports values between 0x00 and 0xFF for trigger axes.
	_AnalogTriggers = 0x01,

	/// Can rumble.
	_Rumble = 0x02,

	/// Can rumble triggers.
	TriggerRumble = 0x04,

	/// Reports touchpad events.
	_Touchpad = 0x08,

	/// Can report accelerometer events.
	Acceleration = 0x10,

	/// Can report gyroscope events.
	Gyro = 0x20,

	/// Reports battery state.
	_BatteryState = 0x40,

	// Can set RGB LED state.
	_RgbLed = 0x80,

	/// Has two touchpads (left and right, such as a Steam Deck); touch events name the touchpad.
	DualTouchpad = 0x100,

	/// A Steam Controller whose client plays the host's haptic reports on the real pad.
	SteamHaptic = 0x800,

	/// A Steam Controller whose client applies the host's settings writes to the real pad.
	SteamSettings = 0x2000,
}

#[derive(Clone, Debug)]
pub(crate) struct GamepadInfo {
	pub index: u8,
	kind: GamepadKind,
	capabilities: u16,
	_supported_buttons: u32,
	/// Which physical controller it is, when the client said so.
	pub identity: Option<ControllerIdentity>,
}

/// Which physical controller a client's gamepad is (input packet 0x55000080): controller u8,
/// reserved u8, then the USB vendor and product ID, little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControllerIdentity {
	pub index: u8,
	pub vendor: u16,
	pub product: u16,
}

impl ControllerIdentity {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		if buffer.len() < 6 {
			tracing::warn!(
				"Expected at least 6 bytes for a controller identity, got {}.",
				buffer.len()
			);
			return Err(());
		}
		let index = buffer[0];
		if index >= 16 {
			tracing::warn!("Controller identity for controller {index}, but there are only 16.");
			return Err(());
		}
		Ok(Self {
			index,
			vendor: u16::from_le_bytes([buffer[2], buffer[3]]),
			product: u16::from_le_bytes([buffer[4], buffer[5]]),
		})
	}

	/// The virtual pad closest to this controller, if Moonshine has one.
	fn profile(&self) -> Option<ProfileKind> {
		match (self.vendor, self.product) {
			// DualShock 4 (both models) and its wireless adapter.
			(0x054C, 0x05C4 | 0x09CC | 0x0BA0) => Some(ProfileKind::DualShock4),
			// DualSense and DualSense Edge.
			(0x054C, 0x0CE6 | 0x0DF2) => Some(ProfileKind::DualSense),
			(0x057E, _) => Some(ProfileKind::SwitchPro),
			(0x28DE, _) => Some(ProfileKind::SteamController),
			(0x045E, _) => Some(ProfileKind::XboxOne),
			_ => None,
		}
	}
}

impl GamepadInfo {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // kind
			+ std::mem::size_of::<u16>() // capabilities
			+ std::mem::size_of::<u32>() // supported_buttons
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadInfo, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			kind: GamepadKind::from_repr(buffer[1])
				.ok_or_else(|| tracing::warn!("Unknown gamepad kind: {}", buffer[1]))?,
			capabilities: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			_supported_buttons: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			identity: None,
		})
	}

	/// The arrival a prepared controller (`rlControllers`) announced; `None` for an unknown kind.
	pub fn prepared(controller: &crate::extensions::PreparedController) -> Option<Self> {
		Some(Self {
			index: controller.index,
			kind: GamepadKind::from_repr(controller.kind)?,
			capabilities: controller.capabilities,
			_supported_buttons: controller.buttons,
			identity: None,
		})
	}

	pub fn default_for_index(index: u8) -> Self {
		Self {
			index,
			kind: GamepadKind::Unknown,
			capabilities: 0,
			_supported_buttons: 0,
			identity: None,
		}
	}

	fn has_capability(&self, capability: GamepadCapability) -> bool {
		(self.capabilities & capability as u16) != 0
	}

	/// Whether the client plays the DualSense's haptics.
	fn has_haptics(&self) -> bool {
		self.capabilities & pad_sound::HAPTICS_CAPABILITY != 0
	}

	/// The virtual pad for this pad.
	pub(super) fn profile(&self, motion_profile: MotionProfile) -> ProfileKind {
		if let Some(profile) = self.identity.and_then(|identity| identity.profile()) {
			return profile;
		}
		match self.kind {
			GamepadKind::Xbox => return ProfileKind::XboxOne,
			GamepadKind::PlayStation => return ProfileKind::DualSense,
			GamepadKind::Nintendo => return ProfileKind::SwitchPro,
			GamepadKind::Steam => return ProfileKind::SteamController,
			GamepadKind::Unknown => {},
		}
		let has_motion =
			self.has_capability(GamepadCapability::Gyro) || self.has_capability(GamepadCapability::Acceleration);
		if !has_motion {
			return ProfileKind::XboxOne;
		}
		match motion_profile {
			MotionProfile::Off => ProfileKind::XboxOne,
			MotionProfile::Dualsense => ProfileKind::DualSense,
			MotionProfile::Dualshock4 => ProfileKind::DualShock4,
			MotionProfile::SwitchPro => ProfileKind::SwitchPro,
			MotionProfile::SteamController => ProfileKind::SteamController,
		}
	}
}

#[derive(Debug)]
pub(crate) struct GamepadTouch {
	pub index: u8,
	event_type: u8,
	// zero: u8, // Alignment/reserved
	/// The touchpad, for pads with two touchpads: 0 is the left one, 1 the right one.
	touchpad: u8,
	pointer_id: u32,
	pub x: f32,
	pub y: f32,
	_pressure: f32,
}

impl GamepadTouch {
	pub(crate) const DOWN: u8 = 0x01;
	pub(crate) const UP: u8 = 0x02;
	pub(crate) const MOVE: u8 = 0x03;
	pub(crate) const CANCEL: u8 = 0x04;
	pub(crate) const HOVER_LEAVE: u8 = 0x06;
	pub(crate) const CANCEL_ALL: u8 = 0x07;

	pub(crate) fn is_replaceable(&self) -> bool {
		!matches!(
			self.event_type,
			Self::DOWN | Self::UP | Self::CANCEL | Self::HOVER_LEAVE | Self::CANCEL_ALL
		)
	}

	pub(crate) fn cancel_all(index: u8) -> Self {
		Self {
			index,
			event_type: Self::CANCEL_ALL,
			touchpad: 0,
			pointer_id: 0,
			x: 0.0,
			y: 0.0,
			_pressure: 0.0,
		}
	}

	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>()    // index
			+ std::mem::size_of::<u8>()  // event_type
			+ std::mem::size_of::<u8>()  // zero
			+ std::mem::size_of::<u8>()  // touchpad
			+ std::mem::size_of::<u32>() // pointer_id
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // pressure
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadTouch, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			event_type: buffer[1],
			// zero: buffer[2],
			touchpad: buffer[3],
			pointer_id: u32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			x: f32::from_le_bytes(buffer[8..12].try_into().unwrap()).clamp(0.0, 1.0),
			y: f32::from_le_bytes(buffer[12..16].try_into().unwrap()).clamp(0.0, 1.0),
			_pressure: f32::from_le_bytes(buffer[16..20].try_into().unwrap()).clamp(0.0, 1.0),
		})
	}
}

#[derive(Clone, Debug)]
pub(crate) struct GamepadUpdate {
	pub index: u16,
	pub active_gamepad_mask: u16,
	button_flags: u32,
	left_trigger: u8,
	right_trigger: u8,
	left_stick: (i16, i16),
	right_stick: (i16, i16),
}

impl GamepadUpdate {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u16>()   // header
			+ std::mem::size_of::<u16>() // index
			+ std::mem::size_of::<u16>() // active gamepad mask
			+ std::mem::size_of::<u16>() // mid B
			+ std::mem::size_of::<u16>() // button flags
			+ std::mem::size_of::<u8>()  // left trigger
			+ std::mem::size_of::<u8>()  // right trigger
			+ std::mem::size_of::<i16>() // left stick x
			+ std::mem::size_of::<i16>() // left stick y
			+ std::mem::size_of::<i16>() // right stick x
			+ std::mem::size_of::<i16>() // right stick y
			+ std::mem::size_of::<i16>() // tail a
			+ std::mem::size_of::<i16>() // button flags 2
			+ std::mem::size_of::<i16>() // tail b
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadUpdate, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			active_gamepad_mask: u16::from_le_bytes(buffer[4..6].try_into().unwrap()),
			button_flags: u16::from_le_bytes(buffer[8..10].try_into().unwrap()) as u32
				| (u16::from_le_bytes(buffer[22..24].try_into().unwrap()) as u32) << 16,
			left_trigger: buffer[10],
			right_trigger: buffer[11],
			left_stick: (
				i16::from_le_bytes(buffer[12..14].try_into().unwrap()),
				i16::from_le_bytes(buffer[14..16].try_into().unwrap()),
			),
			right_stick: (
				i16::from_le_bytes(buffer[16..18].try_into().unwrap()),
				i16::from_le_bytes(buffer[18..20].try_into().unwrap()),
			),
		})
	}

	pub fn button_flags(&self) -> u32 {
		self.button_flags
	}

	pub fn left_trigger(&self) -> u8 {
		self.left_trigger
	}

	pub fn right_trigger(&self) -> u8 {
		self.right_trigger
	}

	pub(crate) fn apply_to_pad_state(&self, state: &mut virtual_pad::PadState) {
		state.left_stick = self.left_stick;
		state.right_stick = self.right_stick;
		state.left_trigger = self.left_trigger;
		state.right_trigger = self.right_trigger;
	}
}

/// Moonlight's motion types (`LI_MOTION_TYPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum MotionType {
	/// m/s², gravity included.
	Acceleration = 0x01,
	/// Degrees per second.
	Gyroscope = 0x02,
}

#[derive(Debug)]
pub(crate) struct GamepadMotion {
	pub index: u8,
	motion_type: MotionType,
	// zero: [u8; 2], // Alignment/reserved
	x: f32,
	y: f32,
	z: f32,
}

impl GamepadMotion {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // motion type
			+ std::mem::size_of::<u16>() // alignment/reserved
			+ std::mem::size_of::<f32>() // x
			+ std::mem::size_of::<f32>() // y
			+ std::mem::size_of::<f32>() // z
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadMotion, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			motion_type: match buffer[1] {
				1 => MotionType::Acceleration,
				2 => MotionType::Gyroscope,
				_ => {
					tracing::warn!("Unknown gamepad motion type: {}", buffer[1]);
					return Err(());
				},
			},
			// zero: u16::from_le_bytes(buffer[2..4].try_into().unwrap()),
			x: f32::from_le_bytes(buffer[4..8].try_into().unwrap()),
			y: f32::from_le_bytes(buffer[8..12].try_into().unwrap()),
			z: f32::from_le_bytes(buffer[12..16].try_into().unwrap()),
		})
	}
}

#[derive(Debug, FromRepr)]
#[repr(u8)]
enum BatteryState {
	Unknown = 0x00,
	NotPresent = 0x01,
	Discharging = 0x02,
	Charging = 0x03,
	NotCharging = 0x04,
	Full = 0x05,
	PercentageUnknown = 0xFF,
}

#[derive(Debug)]
pub(crate) struct GamepadBattery {
	pub index: u8,
	battery_state: BatteryState,
	battery_percentage: u8,
}

impl GamepadBattery {
	pub fn from_bytes(buffer: &[u8]) -> Result<Self, ()> {
		const EXPECTED_SIZE: usize =
			std::mem::size_of::<u8>() // index
			+ std::mem::size_of::<u8>() // battery state
			+ std::mem::size_of::<u8>() // battery percentage
			+ std::mem::size_of::<u8>() // padding
		;

		if buffer.len() < EXPECTED_SIZE {
			tracing::warn!(
				"Expected at least {EXPECTED_SIZE} bytes for GamepadBattery, got {} bytes.",
				buffer.len()
			);
			return Err(());
		}

		Ok(Self {
			index: buffer[0],
			battery_state: BatteryState::from_repr(buffer[1])
				.ok_or_else(|| tracing::warn!("Unknown battery state: {}", buffer[1]))?,
			battery_percentage: buffer[2],
		})
	}
}

const MAX_PENDING_EXTENSION_FEEDBACK: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplaceableFeedbackKey {
	Rumble(u16),
	RumbleTriggers(u16),
	SetLed(u16),
	TriggerEffect(u16),
	EnableMotionEvent { id: u16, motion_type: u8 },
}

fn replaceable_feedback_key(command: &FeedbackCommand) -> Option<ReplaceableFeedbackKey> {
	match command {
		FeedbackCommand::Rumble(cmd) => Some(ReplaceableFeedbackKey::Rumble(cmd.id)),
		FeedbackCommand::RumbleTriggers(cmd) => Some(ReplaceableFeedbackKey::RumbleTriggers(cmd.id)),
		FeedbackCommand::SetLed(cmd) => Some(ReplaceableFeedbackKey::SetLed(cmd.id)),
		FeedbackCommand::TriggerEffect(cmd) => Some(ReplaceableFeedbackKey::TriggerEffect(cmd.id)),
		FeedbackCommand::EnableMotionEvent(cmd) => Some(ReplaceableFeedbackKey::EnableMotionEvent {
			id: cmd.id,
			motion_type: cmd.motion_type,
		}),
		FeedbackCommand::Extension { .. } => None,
	}
}

enum SentMotorEffect {
	Rumble { slot: u16, active: bool },
	TriggerRumble { slot: u16, active: bool },
}

fn sent_motor_effect(command: &FeedbackCommand) -> Option<SentMotorEffect> {
	match command {
		FeedbackCommand::Rumble(cmd) => Some(SentMotorEffect::Rumble {
			slot: cmd.id,
			active: cmd.low_frequency != 0 || cmd.high_frequency != 0,
		}),
		FeedbackCommand::RumbleTriggers(cmd) => Some(SentMotorEffect::TriggerRumble {
			slot: cmd.id,
			active: cmd.left != 0 || cmd.right != 0,
		}),
		_ => None,
	}
}

struct PendingFeedbackEntry {
	slot: u16,
	generation: u64,
	command: FeedbackCommand,
}

struct PendingFeedback {
	queue: VecDeque<PendingFeedbackEntry>,
	pending_extensions: usize,
	active_handles: usize,
	slot_generations: HashMap<u16, u64>,
	slot_active_rumble: HashSet<u16>,
	slot_active_trigger_rumble: HashSet<u16>,
	exited: bool,
}

impl PendingFeedback {
	fn new() -> Self {
		Self {
			queue: VecDeque::new(),
			pending_extensions: 0,
			active_handles: 0,
			slot_generations: HashMap::new(),
			slot_active_rumble: HashSet::new(),
			slot_active_trigger_rumble: HashSet::new(),
			exited: false,
		}
	}

	fn record_sent(&mut self, effect: Option<SentMotorEffect>) {
		match effect {
			Some(SentMotorEffect::Rumble { slot, active: true }) => {
				self.slot_active_rumble.insert(slot);
			},
			Some(SentMotorEffect::Rumble { slot, active: false }) => {
				self.slot_active_rumble.remove(&slot);
			},
			Some(SentMotorEffect::TriggerRumble { slot, active: true }) => {
				self.slot_active_trigger_rumble.insert(slot);
			},
			Some(SentMotorEffect::TriggerRumble { slot, active: false }) => {
				self.slot_active_trigger_rumble.remove(&slot);
			},
			None => {},
		}
	}

	fn register_slot(&mut self, slot: u16) -> u64 {
		let generation = self.slot_generations.entry(slot).or_insert(0);
		*generation += 1;
		let current_gen = *generation;
		let needs_rumble_stop = self.slot_active_rumble.contains(&slot);
		let needs_trigger_stop = self.slot_active_trigger_rumble.contains(&slot);
		let mut preserved_rumble_stop = false;
		let mut preserved_trigger_stop = false;

		self.queue.retain_mut(|entry| {
			if entry.slot != slot || entry.generation == current_gen {
				return true;
			}
			if needs_rumble_stop
				&& matches!(
					entry.command,
					FeedbackCommand::Rumble(ref cmd) if cmd.low_frequency == 0 && cmd.high_frequency == 0
				) {
				entry.generation = current_gen;
				preserved_rumble_stop = true;
				return true;
			}
			if needs_trigger_stop
				&& matches!(
					entry.command,
					FeedbackCommand::RumbleTriggers(ref cmd) if cmd.left == 0 && cmd.right == 0
				) {
				entry.generation = current_gen;
				preserved_trigger_stop = true;
				return true;
			}
			if replaceable_feedback_key(&entry.command).is_none() {
				self.pending_extensions = self.pending_extensions.saturating_sub(1);
			}
			false
		});

		if needs_rumble_stop && !preserved_rumble_stop {
			self.push(
				slot,
				current_gen,
				FeedbackCommand::Rumble(RumbleCommand {
					id: slot,
					low_frequency: 0,
					high_frequency: 0,
				}),
			);
		}
		if needs_trigger_stop && !preserved_trigger_stop {
			self.push(
				slot,
				current_gen,
				FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
					id: slot,
					left: 0,
					right: 0,
				}),
			);
		}

		self.active_handles += 1;
		current_gen
	}

	fn is_current(&self, slot: u16, generation: u64) -> bool {
		self.slot_generations.get(&slot).copied() == Some(generation)
	}

	fn push(&mut self, slot: u16, generation: u64, command: FeedbackCommand) {
		if let Some(key) = replaceable_feedback_key(&command) {
			if let Some(existing) = self
				.queue
				.iter_mut()
				.find(|entry| replaceable_feedback_key(&entry.command) == Some(key))
			{
				existing.slot = slot;
				existing.generation = generation;
				existing.command = command;
				return;
			}
			self.queue.push_back(PendingFeedbackEntry {
				slot,
				generation,
				command,
			});
			return;
		}

		if self.pending_extensions >= MAX_PENDING_EXTENSION_FEEDBACK
			&& let Some(pos) = self
				.queue
				.iter()
				.position(|entry| replaceable_feedback_key(&entry.command).is_none())
		{
			self.queue.remove(pos);
			self.pending_extensions = self.pending_extensions.saturating_sub(1);
		}
		self.queue.push_back(PendingFeedbackEntry {
			slot,
			generation,
			command,
		});
		self.pending_extensions += 1;
	}

	fn pop_front(&mut self) -> Option<FeedbackCommand> {
		while let Some(entry) = self.queue.pop_front() {
			if replaceable_feedback_key(&entry.command).is_none() {
				self.pending_extensions = self.pending_extensions.saturating_sub(1);
			}
			if self.is_current(entry.slot, entry.generation) {
				return Some(entry.command);
			}
		}
		None
	}

	fn enqueue_terminal_stops(&mut self) -> bool {
		let mut rumble_slots: Vec<u16> = self.slot_active_rumble.iter().copied().collect();
		rumble_slots.sort_unstable();
		for slot in rumble_slots {
			let generation = self.slot_generations.get(&slot).copied().unwrap_or(0);
			self.push(
				slot,
				generation,
				FeedbackCommand::Rumble(RumbleCommand {
					id: slot,
					low_frequency: 0,
					high_frequency: 0,
				}),
			);
		}

		let mut trigger_slots: Vec<u16> = self.slot_active_trigger_rumble.iter().copied().collect();
		trigger_slots.sort_unstable();
		for slot in trigger_slots {
			let generation = self.slot_generations.get(&slot).copied().unwrap_or(0);
			self.push(
				slot,
				generation,
				FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
					id: slot,
					left: 0,
					right: 0,
				}),
			);
		}

		!self.queue.is_empty()
	}
}

struct FeedbackChannelState {
	tx: mpsc::Sender<FeedbackCommand>,
	pending: StdMutex<PendingFeedback>,
	wake: Notify,
}

fn feedback_channel_registry() -> &'static StdMutex<Vec<Weak<FeedbackChannelState>>> {
	static REGISTRY: OnceLock<StdMutex<Vec<Weak<FeedbackChannelState>>>> = OnceLock::new();
	REGISTRY.get_or_init(|| StdMutex::new(Vec::new()))
}

/// Non-blocking feedback sender that buffers commands on transient channel saturation
/// and flushes them asynchronously via `reserve().await` once the consumer drains.
///
/// Coalescing is strictly confined to replaceable per-pad state (`Rumble`, `RumbleTriggers`,
/// `SetLed`, `TriggerEffect`, and per-axis `EnableMotionEvent`); `Extension` commands are
/// never coalesced and use a separate bounded FIFO budget so floods cannot evict motion
/// enable requests or rumble stops.
///
/// Dispatchers targeting the same client feedback channel share a single flush loop and
/// track per-slot generations so retired pad instances cannot overtake newer state after
/// pad replacement (for example, when `gains_haptics` replaces a pad at the same index).
pub(crate) struct FeedbackDispatcher {
	shared: Arc<FeedbackChannelState>,
	slot: u16,
	generation: u64,
}

impl Clone for FeedbackDispatcher {
	fn clone(&self) -> Self {
		let mut state = self
			.shared
			.pending
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.active_handles += 1;
		drop(state);
		Self {
			shared: self.shared.clone(),
			slot: self.slot,
			generation: self.generation,
		}
	}
}

impl Drop for FeedbackDispatcher {
	fn drop(&mut self) {
		let mut state = self
			.shared
			.pending
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.active_handles = state.active_handles.saturating_sub(1);
		let should_wake = state.active_handles == 0;
		drop(state);
		if should_wake {
			self.shared.wake.notify_one();
		}
	}
}

impl FeedbackDispatcher {
	pub(crate) fn new(tx: mpsc::Sender<FeedbackCommand>, slot: u16) -> Self {
		let mut registry = feedback_channel_registry()
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		registry.retain(|entry| entry.strong_count() > 0);

		for entry in registry.iter() {
			if let Some(shared) = entry.upgrade()
				&& shared.tx.same_channel(&tx)
			{
				let mut state = shared.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
				if !state.exited {
					let generation = state.register_slot(slot);
					let should_wake = !state.queue.is_empty();
					drop(state);
					if should_wake {
						shared.wake.notify_one();
					}
					return Self {
						shared,
						slot,
						generation,
					};
				}
			}
		}

		let mut pending = PendingFeedback::new();
		let generation = pending.register_slot(slot);
		let shared = Arc::new(FeedbackChannelState {
			tx,
			pending: StdMutex::new(pending),
			wake: Notify::new(),
		});
		registry.push(Arc::downgrade(&shared));
		drop(registry);

		tokio::spawn(run_feedback_flush_loop(shared.clone()));
		Self {
			shared,
			slot,
			generation,
		}
	}

	pub(crate) fn is_retired(&self) -> bool {
		let state = self
			.shared
			.pending
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		state.exited || !state.is_current(self.slot, self.generation)
	}

	pub(crate) fn send(&self, command: FeedbackCommand) {
		let mut state = self
			.shared
			.pending
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if state.exited || !state.is_current(self.slot, self.generation) {
			return;
		}
		if state.queue.is_empty() {
			let effect = sent_motor_effect(&command);
			match self.shared.tx.try_send(command) {
				Ok(()) => {
					state.record_sent(effect);
					return;
				},
				Err(mpsc::error::TrySendError::Closed(_)) => return,
				Err(mpsc::error::TrySendError::Full(cmd)) => {
					state.push(self.slot, self.generation, cmd);
				},
			}
		} else {
			state.push(self.slot, self.generation, command);
		}
		drop(state);
		self.shared.wake.notify_one();
	}
}

async fn run_feedback_flush_loop(shared: Arc<FeedbackChannelState>) {
	loop {
		let has_pending = {
			let mut state = shared.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
			if state.queue.is_empty() {
				if state.active_handles == 0 {
					if state.enqueue_terminal_stops() {
						true
					} else {
						state.exited = true;
						return;
					}
				} else {
					false
				}
			} else {
				true
			}
		};

		if !has_pending {
			let notified = shared.wake.notified();
			tokio::pin!(notified);
			notified.as_mut().enable();
			{
				let mut state = shared.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
				if !state.queue.is_empty() {
					continue;
				}
				if state.active_handles == 0 {
					if state.enqueue_terminal_stops() {
						continue;
					}
					state.exited = true;
					return;
				}
			}
			notified.await;
			continue;
		}

		let Ok(permit) = shared.tx.reserve().await else {
			let mut state = shared.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
			state.queue.clear();
			state.pending_extensions = 0;
			state.exited = true;
			return;
		};

		// Send while holding the pending lock so a concurrent fast-path try_send
		// cannot overtake a reserved flush command on the same channel.
		let mut state = shared.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if let Some(command) = state.pop_front() {
			state.record_sent(sent_motor_effect(&command));
			permit.send(command);
		}
	}
}

pub(super) fn request_motion_events(kind: ProfileKind, id: u16, feedback: &FeedbackDispatcher) {
	if kind.has_motion() {
		// Ask the client for gyroscope and accelerometer events.
		for motion_type in [MotionType::Acceleration, MotionType::Gyroscope] {
			feedback.send(FeedbackCommand::EnableMotionEvent(EnableMotionEventCommand {
				id,
				report_rate: 100,
				motion_type: motion_type as u8,
			}));
		}
	}
}

pub(crate) struct Gamepad {
	/// The virtual pad that buttons, sticks, triggers, touchpad and motion go to.
	pad: Pad,
	/// The client's controller index (0-15).
	id: u16,
	/// Non-blocking feedback dispatcher that flushes queued commands when the control channel drains.
	feedback: FeedbackDispatcher,
	/// The pad stands in for a wired DualSense, as its client did not play the haptics.
	lacks_haptics: bool,
	/// The next touch contact number (7 bits).
	next_touch_id: u8,
	/// Where the client's touches go on the virtual pad.
	touch_layout: TouchLayout,
	/// The pad's number among the session's pads.
	number: u8,
	/// A DualSense's sound, and its card, once the client has a pad that plays it.
	sound: Option<(Arc<PadSound>, PadSoundConfig)>,
	card: Option<PadCard>,
}

/// How the virtual pad is made.
pub(crate) enum Pad {
	Uhid(VirtualPad),
	/// A wired DualSense.
	Usb(UsbPad),
}

impl Pad {
	/// Change the state and send it.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		match self {
			Self::Uhid(pad) => pad.update(change),
			Self::Usb(pad) => pad.update(change),
		}
	}

	/// The pad's nodes, once the driver made them (see [`VirtualPad::nodes`]).
	pub fn nodes(&self) -> Vec<String> {
		match self {
			Self::Uhid(pad) => pad.nodes(),
			Self::Usb(pad) => pad.nodes().to_vec(),
		}
	}

	/// The sysfs path of the pad's own sound card, for a wired pad.
	fn sound_card(&self) -> Option<&str> {
		match self {
			Self::Uhid(_) => None,
			Self::Usb(pad) => pad.sound_card(),
		}
	}
}

/// Where the client's touches go on the virtual pad's touch points ([`PadState::touch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TouchLayout {
	/// Each finger (pointer 0 and 1) has its own point on the whole touchpad.
	Fingers,
	/// Two touchpads on a pad with one: the left one is the touchpad's left half, the right one
	/// its right half.
	Halves,
	/// The Steam Controller's trackpads: point 0 is the right one, point 1 the left one. A client
	/// with one touchpad has only the right one.
	Trackpads { dual: bool },
}

impl TouchLayout {
	pub(super) fn new(profile: ProfileKind, dual_touchpad: bool) -> Self {
		match profile {
			ProfileKind::SteamController => Self::Trackpads { dual: dual_touchpad },
			_ if dual_touchpad => Self::Halves,
			_ => Self::Fingers,
		}
	}

	/// The touch point and the X position for a touch, or `None` to ignore the touch.
	fn place(self, touch: &GamepadTouch) -> Option<(usize, f32)> {
		let finger = usize::try_from(touch.pointer_id).ok()?;
		match self {
			Self::Fingers => (finger < 2).then_some((finger, touch.x)),
			Self::Halves => match touch.touchpad {
				pad @ (0 | 1) if finger == 0 => Some((usize::from(pad), (f32::from(pad) + touch.x) / 2.0)),
				_ => None,
			},
			Self::Trackpads { dual: true } => match touch.touchpad {
				0 if finger == 0 => Some((1, touch.x)),
				1 if finger == 0 => Some((0, touch.x)),
				_ => None,
			},
			Self::Trackpads { dual: false } => (finger == 0).then_some((0, touch.x)),
		}
	}

	pub(super) fn apply_to_pad_state(
		self,
		touch: &GamepadTouch,
		next_touch_id: &mut u8,
		state: &mut virtual_pad::PadState,
	) {
		let pressed = match touch.event_type {
			GamepadTouch::DOWN | GamepadTouch::MOVE => true,
			GamepadTouch::UP | GamepadTouch::CANCEL | GamepadTouch::HOVER_LEAVE => false,
			GamepadTouch::CANCEL_ALL => {
				state.touch.iter_mut().for_each(|point| point.active = false);
				return;
			},
			// Hover and button-only events do not touch the pad.
			_ => return,
		};
		let Some((slot, x)) = self.place(touch) else {
			return;
		};
		let point = &mut state.touch[slot];
		if !pressed {
			point.active = false;
			return;
		}
		if !point.active {
			// A new contact gets a new number.
			*next_touch_id = (*next_touch_id + 1) & 0x7F;
			point.id = *next_touch_id;
		}
		*point = TouchPoint {
			id: point.id,
			active: true,
			x,
			y: touch.y,
		};
	}
}

impl Gamepad {
	/// `device_tag` becomes the start of the pad's `phys`, so the udev rule and the sandbox's device
	/// task can recognize the session's pads. The pad's address (its `uniq`) and the end of its
	/// `phys` are `number`, its number among the session's pads: the owner's index for the
	/// owner's pads, so their identity (Steam's saved settings, SDL's serial) stays the same, and a
	/// number of their own for a guest's, so that no two pads look like one controller.
	pub async fn new(
		info: &GamepadInfo,
		number: u8,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		device_tag: &str,
		config: &GamepadConfig,
	) -> Result<Self, ()> {
		let kind = config.profile_for(info);
		let mac = [0x00, 0x11, 0x22, 0x33, number, 0x00];
		let phys = format!("{device_tag}{number}");
		// The udev rule recognizes the sandbox's input nodes by this name or by the HID device's
		// `phys`. Games show the name that SDL or Steam give the vendor and product ID instead.
		let name = format!("{}{}", kind.name(), crate::sandbox::NAME_SUFFIX);

		let id = u16::from(info.index);
		let trigger_rumble = info.has_capability(GamepadCapability::TriggerRumble);
		let steam_haptic = info.has_capability(GamepadCapability::SteamHaptic);
		let steam_settings = info.has_capability(GamepadCapability::SteamSettings);
		let sound = (config.sound.clone())
			.filter(|_| kind == ProfileKind::DualSense)
			.map(|config| {
				let sound = PadSound::new(id, config.microphone, feedback_tx.clone());
				(Arc::new(sound), config)
			});
		let feedback = FeedbackDispatcher::new(feedback_tx, id);
		let on_feedback = {
			let feedback_dispatcher = feedback.clone();
			let sound = sound.as_ref().map(|(sound, _)| sound.clone());
			move |feedback| {
				let feedback = match (feedback, &sound) {
					(Feedback::Sound { stream, frames }, Some(sound)) => return sound.play(stream, &frames),
					(Feedback::SoundControl(fields), Some(sound)) => return sound.control(fields),
					(Feedback::Sound { .. } | Feedback::SoundControl(_), None) => return,
					(feedback, _) => feedback,
				};
				let wanted = match feedback {
					// Only clients that say their pad has trigger motors expect trigger rumble.
					Feedback::TriggerRumble { .. } => trigger_rumble,
					// A client that plays the Steam Controller's haptic reports gets its rumble
					// report as one of them, so not as rumble too.
					Feedback::Rumble { .. } => !(steam_haptic && kind == ProfileKind::SteamController),
					Feedback::SteamHaptic(_) => steam_haptic,
					Feedback::SteamSettings { .. } => steam_settings,
					_ => true,
				};
				if !wanted {
					return;
				}
				feedback_dispatcher.send(feedback_command(id, feedback));
			}
		};
		let vhci = Vhci::new(vhci::CONTROLLER);
		let lacks_haptics = config.lacks_haptics(info);
		if lacks_haptics {
			tracing::info!(
				index = info.index,
				profile = ?kind,
				"The client does not play the DualSense's haptics, so its pad is not a wired DualSense: some games would not rumble."
			);
		}
		let wired = if kind != ProfileKind::DualSense || config.connection_for(info) != DualSenseConnection::Usb {
			None
		} else if !vhci.available() {
			tracing::info!(
				"The virtual DualSense is a Bluetooth one: a wired one needs the kernel module vhci-hcd, and write access to its files."
			);
			None
		} else {
			let (tag, on_feedback) = (device_tag.to_string(), on_feedback.clone());
			tokio::task::spawn_blocking(move || UsbPad::new(vhci, &tag, mac, on_feedback))
				.await
				.unwrap_or_else(|e| Err(std::io::Error::other(e)))
				.map_err(|e| tracing::warn!("Failed to create a wired DualSense, using a Bluetooth one: {e}"))
				.ok()
		};
		let pad = match wired {
			Some(pad) => Pad::Usb(pad),
			None => Pad::Uhid(
				VirtualPad::new(kind, &name, &phys, mac, on_feedback)
					.map_err(|e| tracing::warn!("Failed to create gamepad: {e}"))?,
			),
		};
		tracing::info!(
			index = info.index,
			client_kind = ?info.kind,
			capabilities = format_args!("{:#06x}", info.capabilities),
			profile = ?kind,
			wired = matches!(pad, Pad::Usb(_)),
			"Gamepad connected."
		);

		request_motion_events(kind, id, &feedback);

		let touch_layout = TouchLayout::new(kind, info.has_capability(GamepadCapability::DualTouchpad));
		let mut gamepad = Self {
			pad,
			id,
			feedback,
			lacks_haptics,
			number,
			next_touch_id: 0,
			touch_layout,
			sound,
			card: None,
		};
		gamepad.set_capabilities(info);
		Ok(gamepad)
	}

	/// Whether the pad stands in for a wired DualSense, and its client now plays the haptics. When
	/// the haptics go, the pad stays, as games do not expect it to go.
	pub fn gains_haptics(&self, info: &GamepadInfo) -> bool {
		self.lacks_haptics && info.has_haptics()
	}

	/// The client announced the pad, or announced it again because its sound came or went. A card
	/// stays as long as the pad, as games do not expect it to go.
	pub fn set_capabilities(&mut self, info: &GamepadInfo) {
		let Some((sound, config)) = &self.sound else {
			return;
		};
		let haptics = info.has_haptics();
		sound.set_haptics(haptics);
		if haptics && self.card.is_none() {
			self.card = PadCard::new(&config.socket, self.number, self.pad.sound_card(), sound.clone())
				.map_err(|e| tracing::warn!("Failed to make a pad's sound card: {e}"))
				.ok();
		}
	}

	/// Send a rumble command for this gamepad without blocking, surviving transient channel saturation.
	pub fn send_rumble(&self, low_frequency: u16, high_frequency: u16) {
		self.feedback.send(FeedbackCommand::Rumble(RumbleCommand {
			id: self.id,
			low_frequency,
			high_frequency,
		}));
	}

	/// Apply button flags to the gamepad.
	pub fn set_pressed(&self, button_flags: u32) {
		self.pad.update(|state| state.buttons = button_flags);
	}

	/// Apply a gamepad update (sticks, triggers) to the device.
	pub fn apply_update(&self, update: &GamepadUpdate) {
		self.pad.update(|state| update.apply_to_pad_state(state));
	}

	pub fn touch(&mut self, touch: &GamepadTouch) {
		let layout = self.touch_layout;
		let next_touch_id = &mut self.next_touch_id;
		self.pad
			.update(|state| layout.apply_to_pad_state(touch, next_touch_id, state));
	}

	pub fn set_motion(&self, motion: &GamepadMotion) {
		let values = [motion.x, motion.y, motion.z];
		self.pad.update(|state| match motion.motion_type {
			MotionType::Acceleration => state.accel = values,
			MotionType::Gyroscope => state.gyro = values,
		});
	}

	/// What the client says about the pad's sound.
	pub fn sound_message(&self, message: &PadSoundMessage) {
		if let Some((sound, _)) = &self.sound {
			match message {
				PadSoundMessage::Status { flags, .. } => sound.set_status(*flags),
				PadSoundMessage::Microphone { samples, .. } => sound.record(samples),
			}
		}
	}

	pub fn set_battery(&self, gamepad_battery: &GamepadBattery) {
		let battery_state = match gamepad_battery.battery_state {
			BatteryState::Discharging => virtual_pad::BatteryState::Discharging,
			BatteryState::Charging => virtual_pad::BatteryState::Charging,
			BatteryState::Full => virtual_pad::BatteryState::Full,
			BatteryState::NotPresent | BatteryState::NotCharging | BatteryState::Unknown => return,
			BatteryState::PercentageUnknown => {
				tracing::warn!("Unknown battery state: {:?}", gamepad_battery.battery_state);
				return;
			},
		};
		let percentage = gamepad_battery.battery_percentage;
		self.pad.update(|state| {
			state.battery_state = battery_state;
			if percentage != 0xFF {
				state.battery_percent = percentage.min(100);
			}
		});
	}
}

/// The message to the client for a pad's feedback.
fn feedback_command(id: u16, feedback: Feedback) -> FeedbackCommand {
	match feedback {
		Feedback::Rumble {
			low_frequency,
			high_frequency,
		} => FeedbackCommand::Rumble(RumbleCommand {
			id,
			low_frequency,
			high_frequency,
		}),
		Feedback::TriggerRumble { left, right } => {
			FeedbackCommand::RumbleTriggers(RumbleTriggersCommand { id, left, right })
		},
		Feedback::Led { red, green, blue } => FeedbackCommand::SetLed(SetLedCommand {
			id,
			rgb: (red, green, blue),
		}),
		Feedback::TriggerEffect {
			flags,
			type_left,
			type_right,
			left,
			right,
		} => FeedbackCommand::TriggerEffect(TriggerEffectCommand {
			id,
			trigger_event_flags: flags,
			type_left,
			type_right,
			left,
			right,
		}),
		Feedback::Sound { .. } | Feedback::SoundControl(_) => unreachable!("a pad's sound has its own way"),
		// Controller u16, length u8, the report padded to 12 bytes.
		Feedback::SteamHaptic(report) => {
			let mut body = Vec::with_capacity(15);
			body.extend(id.to_le_bytes());
			body.push(report.len() as u8);
			body.extend(&report);
			body.resize(15, 0);
			FeedbackCommand::Extension {
				kind: STEAM_HAPTIC_MESSAGE,
				body,
			}
		},
		// Controller u16, command u8, count u8, the triples padded to 27 bytes.
		Feedback::SteamSettings { command, triples } => {
			let mut body = Vec::with_capacity(31);
			body.extend(id.to_le_bytes());
			body.push(command);
			body.push(triples.len() as u8);
			body.extend(triples.iter().flatten());
			body.resize(31, 0);
			FeedbackCommand::Extension {
				kind: STEAM_SETTINGS_MESSAGE,
				body,
			}
		},
	}
}

/// Control message type of a Steam Controller haptic report for the client's pad.
const STEAM_HAPTIC_MESSAGE: u16 = 0x5504;

/// Control message type of a Steam Controller settings write for the client's pad.
const STEAM_SETTINGS_MESSAGE: u16 = 0x5505;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_identity_picks_the_closest_pad() {
		let identity = ControllerIdentity::from_bytes(&[2, 0, 0x4C, 0x05, 0xCC, 0x09, 0, 0]).unwrap();
		assert_eq!(
			identity,
			ControllerIdentity {
				index: 2,
				vendor: 0x054C,
				product: 0x09CC
			}
		);
		// A PlayStation family pad that is a DualShock 4 gets a DualShock 4.
		let mut pad = info(0x02, 0);
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualSense);
		pad.identity = Some(identity);
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualShock4);
		// An unknown controller keeps its family's pad.
		pad.identity = Some(ControllerIdentity {
			index: 2,
			vendor: 0x1234,
			product: 0x5678,
		});
		assert_eq!(pad.profile(MotionProfile::Dualsense), ProfileKind::DualSense);
		assert!(ControllerIdentity::from_bytes(&[16, 0, 0, 0, 0, 0]).is_err());
	}

	#[test]
	fn the_dualsense_is_a_wired_pad_by_default() {
		let config: GamepadConfig = toml::from_str("").unwrap();
		assert_eq!(config.dualsense, DualSenseConnection::Usb);
		let config: GamepadConfig = toml::from_str("dualsense = \"bluetooth\"").unwrap();
		assert_eq!(config.dualsense, DualSenseConnection::Bluetooth);
	}

	fn info(kind: u8, capabilities: u16) -> GamepadInfo {
		let mut bytes = vec![0, kind];
		bytes.extend_from_slice(&capabilities.to_le_bytes());
		bytes.extend_from_slice(&0u32.to_le_bytes());
		GamepadInfo::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn profile_follows_kind_and_motion() {
		const GYRO: u16 = GamepadCapability::Gyro as u16;
		const ACCEL: u16 = GamepadCapability::Acceleration as u16;
		let off = MotionProfile::Off;
		assert_eq!(info(0x01, GYRO).profile(off), ProfileKind::XboxOne);
		assert_eq!(info(0x02, 0).profile(off), ProfileKind::DualSense);
		assert_eq!(info(0x03, 0).profile(off), ProfileKind::SwitchPro);
		assert_eq!(info(0x04, GYRO | ACCEL).profile(off), ProfileKind::SteamController);
		assert_eq!(info(0x04, 0).profile(off), ProfileKind::SteamController);
		assert_eq!(info(0x00, GYRO | ACCEL).profile(off), ProfileKind::XboxOne);

		// Xbox pads stay Xbox pads, even with a gyroscope.
		assert_eq!(info(0x01, GYRO).profile(MotionProfile::Dualsense), ProfileKind::XboxOne);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::Dualshock4),
			ProfileKind::DualShock4
		);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::SteamController),
			ProfileKind::SteamController
		);
		assert_eq!(
			info(0x00, ACCEL).profile(MotionProfile::Dualsense),
			ProfileKind::DualSense
		);
		assert_eq!(
			info(0x00, GYRO).profile(MotionProfile::SwitchPro),
			ProfileKind::SwitchPro
		);
		// Without sensors, the kind decides; PlayStation, Nintendo and Steam pads keep their own.
		assert_eq!(info(0x01, 0).profile(MotionProfile::Dualsense), ProfileKind::XboxOne);
		assert_eq!(
			info(0x03, GYRO).profile(MotionProfile::Dualsense),
			ProfileKind::SwitchPro
		);
	}

	/// The pad for a PlayStation controller, with and without the haptics.
	fn playstation_pads(config: &str) -> [(ProfileKind, DualSenseConnection); 2] {
		let config: GamepadConfig = toml::from_str(config).unwrap();
		[0x80FB, 0x00FB].map(|capabilities| {
			let info = info(0x02, capabilities);
			(config.profile_for(&info), config.connection_for(&info))
		})
	}

	#[test]
	fn a_client_without_haptics_gets_a_bluetooth_dualsense() {
		assert_eq!(
			playstation_pads(""),
			[
				(ProfileKind::DualSense, DualSenseConnection::Usb),
				(ProfileKind::DualSense, DualSenseConnection::Bluetooth),
			]
		);
	}

	#[test]
	fn a_bluetooth_dualsense_does_not_depend_on_the_haptics() {
		assert_eq!(
			playstation_pads("dualsense = \"bluetooth\""),
			[(ProfileKind::DualSense, DualSenseConnection::Bluetooth); 2]
		);
	}

	#[test]
	fn a_dualsense_the_client_picked_stays_one_without_haptics() {
		let config = GamepadConfig {
			profile_override: Some(ProfileKind::DualSense),
			..Default::default()
		};
		assert_eq!(config.profile_for(&info(0x02, 0x00FB)), ProfileKind::DualSense);
		assert_eq!(
			config.connection_for(&info(0x02, 0x00FB)),
			DualSenseConnection::Bluetooth
		);
	}

	fn touch(touchpad: u8, pointer_id: u32, x: f32) -> GamepadTouch {
		let mut bytes = vec![0, 0x01, 0, touchpad];
		bytes.extend(pointer_id.to_le_bytes());
		for value in [x, 0.5, 1.0f32] {
			bytes.extend(value.to_le_bytes());
		}
		GamepadTouch::from_bytes(&bytes).unwrap()
	}

	#[test]
	fn touch_layouts() {
		// One touchpad: each finger has its own point.
		let fingers = TouchLayout::new(ProfileKind::DualSense, false);
		assert_eq!(fingers.place(&touch(0, 1, 0.25)), Some((1, 0.25)));
		assert_eq!(fingers.place(&touch(0, 2, 0.25)), None);
		// Two touchpads on a DualSense: the halves of its touchpad.
		let halves = TouchLayout::new(ProfileKind::DualSense, true);
		assert_eq!(halves.place(&touch(0, 0, 0.5)), Some((0, 0.25)));
		assert_eq!(halves.place(&touch(1, 0, 0.5)), Some((1, 0.75)));
		// A Steam Controller: the left touchpad is point 1, the right one point 0.
		let trackpads = TouchLayout::new(ProfileKind::SteamController, true);
		assert_eq!(trackpads.place(&touch(0, 0, 0.5)), Some((1, 0.5)));
		assert_eq!(trackpads.place(&touch(1, 0, 0.5)), Some((0, 0.5)));
		// With one touchpad, it is the right trackpad.
		let right = TouchLayout::new(ProfileKind::SteamController, false);
		assert_eq!(right.place(&touch(0, 0, 0.5)), Some((0, 0.5)));
		assert_eq!(right.place(&touch(0, 1, 0.5)), None);
	}

	#[tokio::test]
	async fn motion_enable_and_rumble_stop_survive_transient_channel_saturation() {
		let (feedback_tx, mut feedback_rx) = mpsc::channel(4);

		// Fill the channel to capacity before the motion-capable pad connects.
		for i in 0..4u8 {
			feedback_tx
				.try_send(FeedbackCommand::Extension {
					kind: STEAM_HAPTIC_MESSAGE,
					body: vec![i],
				})
				.unwrap();
		}

		// Connect a motion-capable pad (DualSense) while the channel is completely full.
		let pad_id = 1u16;
		let dispatcher = FeedbackDispatcher::new(feedback_tx, pad_id);
		request_motion_events(ProfileKind::DualSense, pad_id, &dispatcher);

		// Queue a rumble start followed by a rumble stop while still saturated, plus a
		// burst of extension messages to prove saturation cannot evict rumble stop or motion enable.
		dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 45_000,
			high_frequency: 30_000,
		}));
		dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 0,
			high_frequency: 0,
		}));
		for i in 0..(MAX_PENDING_EXTENSION_FEEDBACK + 16) {
			dispatcher.send(FeedbackCommand::Extension {
				kind: STEAM_SETTINGS_MESSAGE,
				body: vec![i as u8],
			});
		}

		// Drain while the pad/dispatcher stays connected (no drop and no second connect).
		let expected_total = 4 + 2 + 1 + MAX_PENDING_EXTENSION_FEEDBACK;
		let mut enabled_motion_axes = Vec::new();
		let mut rumble_commands = Vec::new();
		let mut settings_extensions = Vec::new();
		for _ in 0..expected_total {
			let command = tokio::time::timeout(std::time::Duration::from_secs(1), feedback_rx.recv())
				.await
				.expect("feedback flush should not stall while pad remains connected")
				.expect("feedback channel should remain open while dispatcher is alive");
			match command {
				FeedbackCommand::EnableMotionEvent(cmd) if cmd.id == pad_id => {
					enabled_motion_axes.push((cmd.motion_type, cmd.report_rate));
				},
				FeedbackCommand::Rumble(cmd) if cmd.id == pad_id => {
					rumble_commands.push((cmd.low_frequency, cmd.high_frequency));
				},
				FeedbackCommand::Extension {
					kind: STEAM_SETTINGS_MESSAGE,
					body,
				} => {
					settings_extensions.push(body);
				},
				_ => {},
			}
		}

		assert_eq!(
			enabled_motion_axes,
			vec![
				(MotionType::Acceleration as u8, 100),
				(MotionType::Gyroscope as u8, 100),
			],
			"both Acceleration and Gyroscope must be enabled once the channel drains without another connect"
		);
		assert_eq!(
			rumble_commands,
			vec![(0, 0)],
			"replaceable rumble state should coalesce to the final rumble stop and survive saturation"
		);
		assert_eq!(
			settings_extensions.len(),
			MAX_PENDING_EXTENSION_FEEDBACK,
			"non-replaceable Extension commands must not be coalesced (only FIFO-bounded)"
		);
		assert_eq!(settings_extensions.first().unwrap(), &vec![16u8]);
		assert_eq!(
			settings_extensions.last().unwrap(),
			&vec![(MAX_PENDING_EXTENSION_FEEDBACK + 15) as u8]
		);

		// Dropping the dispatcher cleanly closes the channel once drained.
		drop(dispatcher);
		assert!(
			tokio::time::timeout(std::time::Duration::from_secs(1), feedback_rx.recv())
				.await
				.expect("channel closure should not stall")
				.is_none()
		);
	}

	#[tokio::test]
	async fn non_replaceable_extensions_are_not_coalesced_while_replaceable_state_is() {
		let (feedback_tx, mut feedback_rx) = mpsc::channel(1);
		// Occupy the single channel slot.
		feedback_tx
			.try_send(FeedbackCommand::Extension {
				kind: 0x1234,
				body: vec![0xFF],
			})
			.unwrap();

		let dispatcher = FeedbackDispatcher::new(feedback_tx, 0);
		// Queue two distinct Extension messages with the exact same kind.
		dispatcher.send(FeedbackCommand::Extension {
			kind: STEAM_SETTINGS_MESSAGE,
			body: vec![1, 2, 3],
		});
		dispatcher.send(FeedbackCommand::Extension {
			kind: STEAM_SETTINGS_MESSAGE,
			body: vec![4, 5, 6],
		});
		// Queue two SetLed updates for the same pad (replaceable state).
		dispatcher.send(FeedbackCommand::SetLed(SetLedCommand {
			id: 0,
			rgb: (10, 20, 30),
		}));
		dispatcher.send(FeedbackCommand::SetLed(SetLedCommand {
			id: 0,
			rgb: (40, 50, 60),
		}));
		// Queue a rumble stop after a non-zero rumble.
		dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: 0,
			low_frequency: 1000,
			high_frequency: 2000,
		}));
		dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: 0,
			low_frequency: 0,
			high_frequency: 0,
		}));
		drop(dispatcher);

		let mut extensions = Vec::new();
		let mut leds = Vec::new();
		let mut rumbles = Vec::new();
		while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), feedback_rx.recv())
			.await
			.expect("feedback flush should not stall")
		{
			match command {
				FeedbackCommand::Extension {
					kind: STEAM_SETTINGS_MESSAGE,
					body,
				} => extensions.push(body),
				FeedbackCommand::SetLed(cmd) => leds.push(cmd.rgb),
				FeedbackCommand::Rumble(cmd) => rumbles.push((cmd.low_frequency, cmd.high_frequency)),
				_ => {},
			}
		}

		assert_eq!(extensions, vec![vec![1, 2, 3], vec![4, 5, 6]]);
		assert_eq!(leds, vec![(40, 50, 60)]);
		assert_eq!(rumbles, vec![(0, 0)]);
	}

	#[tokio::test(flavor = "current_thread")]
	async fn pad_replacement_prevents_retired_rumble_from_overtaking_newer_state() {
		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let (feedback_tx, mut feedback_rx) = mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
		let pad_id = 1u16;
		let other_pad_id = 2u16;

		// Fill all 64 slots of the client feedback channel.
		for i in 0..PRODUCTION_FEEDBACK_CAPACITY {
			feedback_tx
				.try_send(FeedbackCommand::Extension {
					kind: STEAM_HAPTIC_MESSAGE,
					body: vec![i as u8],
				})
				.unwrap();
		}

		// Queue pending feedback for pad 1 and an unrelated pad 2 on the same client channel,
		// then retire pad 1's dispatcher (as happens when `gains_haptics` replaces a pad).
		let old_dispatcher = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		let other_dispatcher = FeedbackDispatcher::new(feedback_tx.clone(), other_pad_id);
		old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 45_000,
			high_frequency: 45_000,
		}));
		other_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: other_pad_id,
			low_frequency: 12_000,
			high_frequency: 12_000,
		}));
		drop(old_dispatcher);

		// Before yielding, free three slots and replace pad 1 with a fresh dispatcher on
		// the same client sender, requesting both DualSense motion axes and rumble 0.
		for _ in 0..3 {
			feedback_rx.try_recv().unwrap();
		}
		let replacement = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		request_motion_events(ProfileKind::DualSense, pad_id, &replacement);
		replacement.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 0,
			high_frequency: 0,
		}));

		// Drop all senders and drain the channel.
		drop(replacement);
		drop(other_dispatcher);
		drop(feedback_tx);

		let mut enabled_motion_axes = Vec::new();
		let mut pad_rumbles = Vec::new();
		let mut other_pad_rumbles = Vec::new();
		while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), feedback_rx.recv())
			.await
			.expect("feedback drain should not stall")
		{
			match command {
				FeedbackCommand::EnableMotionEvent(cmd) if cmd.id == pad_id => {
					enabled_motion_axes.push((cmd.motion_type, cmd.report_rate));
				},
				FeedbackCommand::Rumble(cmd) if cmd.id == pad_id => {
					pad_rumbles.push((cmd.low_frequency, cmd.high_frequency));
				},
				FeedbackCommand::Rumble(cmd) if cmd.id == other_pad_id => {
					other_pad_rumbles.push((cmd.low_frequency, cmd.high_frequency));
				},
				_ => {},
			}
		}

		assert_eq!(
			enabled_motion_axes,
			vec![
				(MotionType::Acceleration as u8, 100),
				(MotionType::Gyroscope as u8, 100),
			],
			"both DualSense motion axes must arrive for the replacement pad"
		);
		assert_eq!(
			pad_rumbles.last().copied(),
			Some((0, 0)),
			"retired rumble must not overtake the replacement pad's zero rumble"
		);
		assert_eq!(
			pad_rumbles,
			vec![(0, 0)],
			"stale queued rumble from the retired pad should be superseded"
		);
		assert_eq!(
			other_pad_rumbles,
			vec![(12_000, 12_000), (0, 0)],
			"replacing pad 1 must not discard pending feedback for other slots, and dropping the last dispatcher must send its terminal stop"
		);
	}

	#[tokio::test(flavor = "current_thread")]
	async fn pad_replacement_preserves_queued_stop_when_start_already_got_through() {
		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let (feedback_tx, mut feedback_rx) = mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
		let pad_id = 1u16;

		// Send rumble 45000 (gets through into the channel), fill the remaining 63 slots,
		// then queue rumble 0 and drop the old dispatcher.
		let old_dispatcher = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 45_000,
			high_frequency: 45_000,
		}));
		for i in 0..(PRODUCTION_FEEDBACK_CAPACITY - 1) {
			feedback_tx
				.try_send(FeedbackCommand::Extension {
					kind: STEAM_HAPTIC_MESSAGE,
					body: vec![i as u8],
				})
				.unwrap();
		}
		old_dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 0,
			high_frequency: 0,
		}));
		drop(old_dispatcher);

		// Before yielding, replace the same slot and only request motion events (as Gamepad::new does),
		// without sending any new rumble.
		let replacement = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		request_motion_events(ProfileKind::DualSense, pad_id, &replacement);
		drop(replacement);
		drop(feedback_tx);

		let mut enabled_motion_axes = Vec::new();
		let mut pad_rumbles = Vec::new();
		while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), feedback_rx.recv())
			.await
			.expect("feedback drain should not stall")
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
			vec![(45_000, 45_000), (0, 0)],
			"queued stop must be preserved on replacement when the start already reached the client channel"
		);
		assert_eq!(
			enabled_motion_axes,
			vec![
				(MotionType::Acceleration as u8, 100),
				(MotionType::Gyroscope as u8, 100),
			],
			"both DualSense motion axes must still arrive for the replacement pad"
		);
	}

	#[tokio::test(flavor = "current_thread")]
	async fn dropping_last_dispatcher_sends_terminal_zeros_before_discarding_channel_state() {
		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let (feedback_tx, mut feedback_rx) = mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
		let pad_id = 1u16;

		// Send nonzero rumble and trigger rumble while keeping the client sender alive,
		// then drop the last dispatcher and wait for its flush task to exit.
		let dispatcher = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		let weak_state = Arc::downgrade(&dispatcher.shared);
		dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
			id: pad_id,
			low_frequency: 45_000,
			high_frequency: 30_000,
		}));
		dispatcher.send(FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
			id: pad_id,
			left: 20_000,
			right: 15_000,
		}));
		drop(dispatcher);

		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			while weak_state.strong_count() > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("flush task should exit after sending terminal zeros");

		// A new dispatcher on the same slot starts fresh and does not duplicate zeros.
		let fresh = FeedbackDispatcher::new(feedback_tx.clone(), pad_id);
		let fresh_weak = Arc::downgrade(&fresh.shared);
		drop(fresh);
		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			while fresh_weak.strong_count() > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("fresh dispatcher flush task should exit cleanly");

		drop(feedback_tx);

		let mut rumbles = Vec::new();
		let mut trigger_rumbles = Vec::new();
		while let Some(command) = feedback_rx.recv().await {
			match command {
				FeedbackCommand::Rumble(cmd) if cmd.id == pad_id => {
					rumbles.push((cmd.low_frequency, cmd.high_frequency));
				},
				FeedbackCommand::RumbleTriggers(cmd) if cmd.id == pad_id => {
					trigger_rumbles.push((cmd.left, cmd.right));
				},
				_ => {},
			}
		}

		assert_eq!(
			rumbles,
			vec![(45_000, 30_000), (0, 0)],
			"terminal rumble zero must be sent before discarding the last channel state"
		);
		assert_eq!(
			trigger_rumbles,
			vec![(20_000, 15_000), (0, 0)],
			"terminal trigger rumble zero must be sent before discarding the last channel state"
		);
	}

	#[tokio::test(flavor = "current_thread")]
	async fn still_live_peer_keeps_rumble_and_explicit_stop_is_not_duplicated() {
		const PRODUCTION_FEEDBACK_CAPACITY: usize = 64;
		let (feedback_tx, mut feedback_rx) = mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);

		// 1. A still-live peer keeps its rumble when another dispatcher on the same channel drops.
		let pad1 = FeedbackDispatcher::new(feedback_tx.clone(), 1);
		let peer = FeedbackDispatcher::new(feedback_tx.clone(), 2);
		let weak_state = Arc::downgrade(&peer.shared);
		pad1.send(FeedbackCommand::Rumble(RumbleCommand {
			id: 1,
			low_frequency: 45_000,
			high_frequency: 45_000,
		}));
		peer.send(FeedbackCommand::Rumble(RumbleCommand {
			id: 2,
			low_frequency: 12_000,
			high_frequency: 12_000,
		}));
		drop(pad1);

		for _ in 0..5 {
			tokio::task::yield_now().await;
		}
		assert!(
			weak_state.strong_count() > 0,
			"channel state must stay alive while peer dispatcher is live"
		);

		let mut peer_rumbles_while_live = Vec::new();
		while let Ok(command) = feedback_rx.try_recv() {
			if let FeedbackCommand::Rumble(cmd) = command
				&& cmd.id == 2
			{
				peer_rumbles_while_live.push((cmd.low_frequency, cmd.high_frequency));
			}
		}
		assert_eq!(
			peer_rumbles_while_live,
			vec![(12_000, 12_000)],
			"still-live peer must keep its rumble without receiving a terminal zero"
		);

		// Dropping the last dispatcher sends terminal zeros and exits.
		drop(peer);
		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			while weak_state.strong_count() > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("flush task should exit after last peer drops");

		let mut peer_rumbles_after_drop = Vec::new();
		while let Ok(command) = feedback_rx.try_recv() {
			if let FeedbackCommand::Rumble(cmd) = command
				&& cmd.id == 2
			{
				peer_rumbles_after_drop.push((cmd.low_frequency, cmd.high_frequency));
			}
		}
		assert_eq!(
			peer_rumbles_after_drop,
			vec![(0, 0)],
			"peer must receive its terminal zero once the last dispatcher drops"
		);

		// 2. An explicit stop (both fast-path and queued under saturation) is not duplicated on drop.
		for saturated in [false, true] {
			let (tx, mut rx) = mpsc::channel(PRODUCTION_FEEDBACK_CAPACITY);
			let dispatcher = FeedbackDispatcher::new(tx.clone(), 1);
			let weak = Arc::downgrade(&dispatcher.shared);
			dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
				id: 1,
				low_frequency: 45_000,
				high_frequency: 45_000,
			}));
			dispatcher.send(FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
				id: 1,
				left: 20_000,
				right: 20_000,
			}));
			if saturated {
				for i in 0..(PRODUCTION_FEEDBACK_CAPACITY - 2) {
					tx.try_send(FeedbackCommand::Extension {
						kind: STEAM_HAPTIC_MESSAGE,
						body: vec![i as u8],
					})
					.unwrap();
				}
			}
			dispatcher.send(FeedbackCommand::Rumble(RumbleCommand {
				id: 1,
				low_frequency: 0,
				high_frequency: 0,
			}));
			dispatcher.send(FeedbackCommand::RumbleTriggers(RumbleTriggersCommand {
				id: 1,
				left: 0,
				right: 0,
			}));
			drop(dispatcher);
			drop(tx);

			let mut rumbles = Vec::new();
			let mut trigger_rumbles = Vec::new();
			while let Some(command) = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
				.await
				.expect("explicit stop drain should not stall")
			{
				match command {
					FeedbackCommand::Rumble(cmd) if cmd.id == 1 => {
						rumbles.push((cmd.low_frequency, cmd.high_frequency));
					},
					FeedbackCommand::RumbleTriggers(cmd) if cmd.id == 1 => {
						trigger_rumbles.push((cmd.left, cmd.right));
					},
					_ => {},
				}
			}

			tokio::time::timeout(std::time::Duration::from_secs(1), async {
				while weak.strong_count() > 0 {
					tokio::task::yield_now().await;
				}
			})
			.await
			.expect("flush task should exit cleanly");

			assert_eq!(
				rumbles,
				vec![(45_000, 45_000), (0, 0)],
				"saturated={saturated}: explicit rumble stop must not be duplicated"
			);
			assert_eq!(
				trigger_rumbles,
				vec![(20_000, 20_000), (0, 0)],
				"saturated={saturated}: explicit trigger rumble stop must not be duplicated"
			);
		}
	}
}
