use std::ffi::CStr;
use std::fmt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_shutdown::ShutdownManager;
use pulseaudio::protocol as pulse;
use serde::{Deserialize, Serialize};
use strum_macros::Display;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::{StartSignal, StartWaiter};

use self::encoder::AudioEncoder;
use self::microphone::Microphone;
pub(crate) use self::microphone::{MicrophoneHandle, MicrophonePacket};
use self::pulse_server::PulseServer;

/// Where the audio stream sends its packets.
#[derive(Clone, Debug, Default)]
pub(crate) enum AudioSink {
	/// The GameStream client, at the address its PINGs come from: RTP packets with FEC.
	#[default]
	GameStream,
	/// A browser: the Opus packets alone. When this channel is full, packets are dropped; the
	/// encoder never waits for a browser.
	Browser(mpsc::Sender<Vec<u8>>),
}

/// Changes where a running audio stream sends its packets.
#[derive(Clone)]
pub(crate) struct AudioHandle {
	sink: Arc<watch::Sender<AudioSink>>,
	/// Set while the sink is a browser: the encoder then does not encrypt.
	plain: Arc<AtomicBool>,
	/// The microphone source, when it is on.
	microphone: Option<MicrophoneHandle>,
}

impl AudioHandle {
	pub fn microphone(&self) -> Option<&MicrophoneHandle> {
		self.microphone.as_ref()
	}

	pub fn set_sink(&self, sink: AudioSink) {
		self.plain
			.store(matches!(sink, AudioSink::Browser(_)), Ordering::Relaxed);
		self.sink.send_replace(sink);
	}
}

/// Size of the RTP header in front of each audio packet.
const RTP_HEADER_SIZE: usize = 12;

/// The RTP payload type of Opus data packets; FEC packets have another type.
const OPUS_PAYLOAD_TYPE: u8 = 97;

mod buffer;
mod encoder;
mod log;
mod microphone;
mod pulse_server;
mod record;

/// Configuration for the audio stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioStreamConfig {
	/// Port to use for streaming audio data.
	pub port: u16,

	/// Give the applications a microphone source. A browser stream sends the browser's microphone
	/// to it while an application records; the browser asks for permission first.
	pub microphone: bool,
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			microphone: true,
		}
	}
}

/// Number of audio channels requested by the client.
#[derive(Clone, Copy, Debug, Default, Display, PartialEq, Eq, PartialOrd)]
pub enum AudioChannels {
	#[default]
	Stereo = 2,
	Surround51 = 6,
	Surround71 = 8,
}

/// The client asked for a channel count the sink does not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChannelError(pub u8);

impl fmt::Display for AudioChannelError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Unsupported number of channels: {}", self.0)
	}
}

impl std::error::Error for AudioChannelError {}

impl TryFrom<u8> for AudioChannels {
	type Error = AudioChannelError;

	fn try_from(val: u8) -> Result<Self, Self::Error> {
		match val {
			2 => Ok(Self::Stereo),
			6 => Ok(Self::Surround51),
			8 => Ok(Self::Surround71),
			_ => Err(AudioChannelError(val)),
		}
	}
}

impl AudioChannels {
	/// Parse the channel count a client asked for, warning and falling back to stereo when the
	/// sink does not support it.
	pub fn from_wire_or_stereo(count: u8) -> Self {
		Self::try_from(count).unwrap_or_else(|err| {
			tracing::warn!("{err}, falling back to stereo");
			Self::Stereo
		})
	}

	pub fn map(&self) -> pulse::ChannelMap {
		match self {
			AudioChannels::Surround51 => pulse::ChannelMap::new([
				pulse::ChannelPosition::FrontLeft,
				pulse::ChannelPosition::FrontRight,
				pulse::ChannelPosition::FrontCenter,
				pulse::ChannelPosition::Lfe,
				pulse::ChannelPosition::RearLeft,
				pulse::ChannelPosition::RearRight,
			]),
			AudioChannels::Surround71 => pulse::ChannelMap::new([
				pulse::ChannelPosition::FrontLeft,
				pulse::ChannelPosition::FrontRight,
				pulse::ChannelPosition::FrontCenter,
				pulse::ChannelPosition::Lfe,
				pulse::ChannelPosition::RearLeft,
				pulse::ChannelPosition::RearRight,
				pulse::ChannelPosition::SideLeft,
				pulse::ChannelPosition::SideRight,
			]),
			AudioChannels::Stereo => pulse::ChannelMap::stereo(),
		}
	}

	pub fn map_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"front-left,front-right,front-center,lfe,rear-left,rear-right",
			AudioChannels::Surround71 => {
				c"front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right"
			},
			AudioChannels::Stereo => c"front-left,front-right",
		}
	}

	pub fn port_as_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"Surround 5.1 Output",
			AudioChannels::Surround71 => c"Surround 7.1 Output",
			AudioChannels::Stereo => c"Stereo Output",
		}
	}

	pub fn count_as_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"6",
			AudioChannels::Surround71 => c"8",
			AudioChannels::Stereo => c"2",
		}
	}
}

/// The rate the sink runs at, and the one the encoder expects. Streams at any other rate are
/// resampled to it.
pub(crate) const SINK_SAMPLE_RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkSpec {
	/// Format / Encoding of individual samples.
	pub format: pulse::SampleFormat,
	/// Number of independent channels.
	pub channels: AudioChannels,
	/// Number of samples per second (and per channel).
	pub sample_rate: u32,
}

impl SinkSpec {
	pub fn new(channels: AudioChannels) -> Self {
		Self {
			format: pulse::SampleFormat::Float32Le,
			channels,
			sample_rate: SINK_SAMPLE_RATE,
		}
	}

	pub fn as_pulse_spec(&self) -> pulse::SampleSpec {
		pulse::SampleSpec {
			format: self.format,
			channels: self.channels as u8,
			sample_rate: self.sample_rate,
		}
	}
}

/// Opus multistream configuration for a specific channel layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusStreamConfig {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 8],
	pub bitrate: u32,
}

/// Error returned when parsing a client `surroundParams` query string fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurroundParamsError {
	/// Input was not composed exclusively of ASCII digits or had an invalid length.
	InvalidFormat,
	/// Requested channel count is not supported by Moonshine.
	UnsupportedChannels(AudioChannelError),
	/// Stream / coupled stream counts violate Opus multistream constraints.
	InvalidStreamLayout {
		channels: u8,
		streams: u8,
		coupled_streams: u8,
	},
	/// A channel mapping digit was out of bounds or left a coded channel unmapped.
	InvalidMapping,
}

impl fmt::Display for SurroundParamsError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidFormat => write!(f, "invalid surroundParams format"),
			Self::UnsupportedChannels(err) => write!(f, "{err}"),
			Self::InvalidStreamLayout {
				channels,
				streams,
				coupled_streams,
			} => write!(
				f,
				"invalid Opus stream layout: channels={channels}, streams={streams}, coupled_streams={coupled_streams}"
			),
			Self::InvalidMapping => write!(f, "invalid channel mapping in surroundParams"),
		}
	}
}

impl std::error::Error for SurroundParamsError {}

/// Client-requested Opus multistream layout from the `surroundParams` HTTP query parameter.
///
/// Format: `<channels><streams><coupled_streams><mapping[0..channels]>`, packed as single ASCII
/// digits (e.g. `"642014523"` for 5.1 surround with 4 streams, 2 coupled streams, mapping
/// `[0, 1, 4, 5, 2, 3]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurroundParams {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 8],
}

impl SurroundParams {
	/// Parse and strictly validate a `surroundParams` query string.
	pub fn parse(raw: &str) -> Result<Self, SurroundParamsError> {
		let bytes = raw.as_bytes();
		if bytes.len() < 3 || !bytes.iter().all(u8::is_ascii_digit) {
			return Err(SurroundParamsError::InvalidFormat);
		}

		let channels_raw = bytes[0] - b'0';
		let channels = AudioChannels::try_from(channels_raw).map_err(SurroundParamsError::UnsupportedChannels)?;
		let channel_count = channels as usize;
		if bytes.len() != 3 + channel_count {
			return Err(SurroundParamsError::InvalidFormat);
		}

		let streams = bytes[1] - b'0';
		let coupled_streams = bytes[2] - b'0';
		let total_coded_channels = streams + coupled_streams;
		if streams == 0 || coupled_streams > streams || total_coded_channels > channels_raw {
			return Err(SurroundParamsError::InvalidStreamLayout {
				channels: channels_raw,
				streams,
				coupled_streams,
			});
		}

		let mut mapping = [0u8; 8];
		let mut seen_mask: u16 = 0;
		for (dst, &byte) in mapping.iter_mut().zip(&bytes[3..]) {
			let idx = byte - b'0';
			if idx >= total_coded_channels {
				return Err(SurroundParamsError::InvalidMapping);
			}
			*dst = idx;
			seen_mask |= 1u16 << idx;
		}

		let expected_mask = (1u16 << total_coded_channels) - 1;
		if seen_mask != expected_mask {
			return Err(SurroundParamsError::InvalidMapping);
		}

		Ok(Self {
			channels,
			streams,
			coupled_streams,
			mapping,
		})
	}

	/// Parse an optional `surroundParams` query parameter, logging a warning and returning `None`
	/// if the value is malformed.
	pub fn parse_optional(raw: Option<&str>) -> Option<Self> {
		let raw = raw?;
		match Self::parse(raw) {
			Ok(params) => Some(params),
			Err(err) => {
				tracing::warn!("Ignoring malformed surroundParams '{raw}': {err}");
				None
			},
		}
	}
}

/// Pre-defined Opus stream configurations matching Sunshine's behavior.
pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7],
	bitrate: 2_048_000,
};

/// All standard configurations, ordered for RTSP DESCRIBE emission.
pub(crate) const ALL_AUDIO_CONFIGS: [&OpusStreamConfig; 6] = [
	&OPUS_STEREO,
	&OPUS_HIGH_STEREO,
	&OPUS_SURROUND51,
	&OPUS_HIGH_SURROUND51,
	&OPUS_SURROUND71,
	&OPUS_HIGH_SURROUND71,
];

/// Audio configuration negotiated between client and server.
#[derive(Clone, Debug)]
pub struct AudioConfig {
	pub channels: AudioChannels,
	pub channel_mask: u32,
	pub high_quality: bool,
	pub stream_config: OpusStreamConfig,
}

impl Default for AudioConfig {
	fn default() -> Self {
		Self {
			channels: AudioChannels::default(),
			channel_mask: 0x3,
			high_quality: true,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

impl AudioConfig {
	/// Select the appropriate OpusStreamConfig based on channel count and quality.
	pub fn from_channels(channels: AudioChannels, channel_mask: u32, high_quality: bool) -> Self {
		let stream_config = match (channels, high_quality) {
			(AudioChannels::Surround51, false) => OPUS_SURROUND51,
			(AudioChannels::Surround51, true) => OPUS_HIGH_SURROUND51,
			(AudioChannels::Surround71, false) => OPUS_SURROUND71,
			(AudioChannels::Surround71, true) => OPUS_HIGH_SURROUND71,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			stream_config,
		}
	}

	/// Select the appropriate OpusStreamConfig based on channel count and quality,
	/// honoring a client-supplied `surroundParams` layout for surround configurations
	/// when its channel count matches.
	///
	/// Stereo overrides are ignored because `moonlight-common-c` never parses stereo
	/// `surround-params` from SDP and always configures stereo as 1 coupled stream `[0, 1]`.
	pub fn from_channels_with_surround_params(
		channels: AudioChannels,
		channel_mask: u32,
		high_quality: bool,
		surround_params: Option<SurroundParams>,
	) -> Self {
		let mut config = Self::from_channels(channels, channel_mask, high_quality);
		if let Some(sp) = surround_params
			&& channels != AudioChannels::Stereo
			&& sp.channels == channels
		{
			config.stream_config.streams = sp.streams;
			config.stream_config.coupled_streams = sp.coupled_streams;
			config.stream_config.mapping = sp.mapping;
		}
		config
	}
}

#[derive(Clone, Default)]
pub struct AudioStreamContext {
	/// Duration of each audio packet in milliseconds, typically 20ms for Opus.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
}

pub(crate) struct AudioStream {
	pulse_socket: UnixListener,
	pub pulse_socket_path: PathBuf,
	udp_socket: tokio::net::UdpSocket,
	microphone: bool,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl AudioStream {
	/// `session_name` names the PulseAudio socket directory
	/// (`$XDG_RUNTIME_DIR/<session_name>/pulse`), so two session managers in
	/// one user session (Moonshine and `moonshine-bench`) do not share it.
	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		session_name: &str,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing audio stream.");

		let udp_socket = UdpSocket::bind((address, config.port))
			.await
			.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;

		// Create the socket directory for the PulseAudio server.
		let pulse_socket_dir = dirs::runtime_dir()
			.ok_or_else(|| tracing::error!("Failed to get runtime directory for PulseAudio socket"))?
			.join(session_name)
			.join("pulse");
		std::fs::create_dir_all(&pulse_socket_dir)
			.map_err(|e| tracing::error!("Failed to create pulse socket directory: {e}"))?;
		let pulse_socket_path = pulse_socket_dir.join("native");

		// Remove any stale socket file from a previous session.
		let _ = std::fs::remove_file(&pulse_socket_path);

		// Bind the PulseAudio socket before launching the application so that
		// the app can connect as soon as it starts.
		let pulse_socket = UnixListener::bind(&pulse_socket_path)
			.map_err(|e| tracing::error!("Failed to bind PulseAudio socket: {e}"))?;

		tracing::debug!("Listening for audio messages on {}", pulse_socket_path.display());

		Ok(AudioStream {
			pulse_socket,
			pulse_socket_path,
			udp_socket,
			microphone: config.microphone,
			stop,
		})
	}

	pub fn start(
		self,
		context: AudioStreamContext,
		keys_rx: SessionKeysReceiver,
	) -> Result<(StartSignal, AudioHandle), ()> {
		log::stream_start(&context);

		// Apply QoS to UDP socket.
		if context.qos {
			let _ = self.udp_socket.set_tos_v4(224);
		}

		// Gate for encoder and packet handler.
		let start = StartSignal::new();

		// Create packet channel and spawn handler — gated behind start.
		let (packet_tx, packet_rx) = mpsc::channel::<Vec<u8>>(10);
		let (sink_tx, sink_rx) = watch::channel(AudioSink::GameStream);
		let (microphone, microphone_handle) = if self.microphone {
			let (microphone, handle) = Microphone::new();
			(Some(microphone), Some(handle))
		} else {
			(None, None)
		};
		let handle = AudioHandle {
			sink: Arc::new(sink_tx),
			plain: Arc::new(AtomicBool::new(false)),
			microphone: microphone_handle,
		};
		spawn_handle_audio_packets(packet_rx, self.udp_socket, start.waiter(), self.stop.clone(), sink_rx);

		// Create frame channels for PulseServer and encoder communication.
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(3);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);

		// Spawn PulseServer immediately (no gating — it just mixes audio, no network impact).
		PulseServer::spawn(
			self.pulse_socket,
			context.audio_config.channels,
			context.packet_duration_ms,
			frame_tx,
			frame_recycle_rx,
			microphone,
			self.stop.clone(),
		)
		.map_err(|e| tracing::error!("Failed to create PulseServer: {e}"))?;

		// Spawn audio encoder — gated behind start.
		AudioEncoder::spawn(
			SINK_SAMPLE_RATE,
			context.packet_duration_ms,
			&context.audio_config.stream_config,
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			context.encrypt_audio,
			handle.plain.clone(),
			packet_tx,
			self.stop.clone(),
			start.waiter(),
		)?;

		Ok((start, handle))
	}
}

fn spawn_handle_audio_packets(
	mut packet_rx: mpsc::Receiver<Vec<u8>>,
	socket: UdpSocket,
	mut start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	sink: watch::Receiver<AudioSink>,
) {
	tokio::spawn(async move {
		if !start.wait(&stop).await {
			return;
		}

		let mut buf = [0; 1024];
		let mut client_address = None;

		// Trigger session shutdown when the audio packet stream stops.
		let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::AudioPacketHandlerStopped);
		let _delay_stop = stop.delay_shutdown_token();

		while !stop.is_shutdown_triggered() {
			tokio::select! {
				packet = stop.wrap_cancel(packet_rx.recv()) => {
					match packet {
						Ok(Some(packet)) => {
							let browser = match &*sink.borrow() {
								AudioSink::Browser(browser) => Some(browser.clone()),
								AudioSink::GameStream => None,
							};
							if let Some(browser) = browser {
								// The browser gets the Opus data: no RTP header, no FEC packets.
								if packet.len() > RTP_HEADER_SIZE && packet[1] & 0x7f == OPUS_PAYLOAD_TYPE {
									let _ = browser.try_send(packet[RTP_HEADER_SIZE..].to_vec());
								}
							} else if let Some(client_address) = client_address
								&& let Err(e) = socket.send_to(packet.as_slice(), client_address).await {
									tracing::warn!("Failed to send packet to client: {e}");
								}
						},
						_ => {
							tracing::debug!("Audio packet channel closed.");
							break;
						},
					}
				},

				message = stop.wrap_cancel(socket.recv_from(&mut buf)) => {
					let (len, address) = match message {
						Ok(Ok((len, address))) => (len, address),
						Ok(Err(e)) => {
							tracing::warn!("Failed to receive message: {e}");
							break;
						},
						Err(_) => break,
					};

					if &buf[..len] == b"PING" {
						tracing::trace!("Received audio stream PING message from {address}.");
						client_address = Some(address);
					} else {
						tracing::warn!("Received unknown message on audio stream of length {len}.");
					}
				},
			}
		}

		tracing::debug!("Audio packet stream stopped.");
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Writes surround test packets for a browser channel-order check: for each surround
	/// configuration and each input channel (in the sink's order), Opus packets with a tone in that
	/// channel only. `SURROUND_VECTORS=<file> cargo test --lib surround_vectors`.
	#[test]
	fn surround_vectors() {
		let Ok(path) = std::env::var("SURROUND_VECTORS") else {
			return;
		};
		let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
		let mut out = Vec::new();
		for config in [
			OPUS_SURROUND51,
			OPUS_HIGH_SURROUND51,
			OPUS_SURROUND71,
			OPUS_HIGH_SURROUND71,
		] {
			let channels = config.channels as usize;
			for loud in 0..channels {
				let mut encoder = opus::MSEncoder::new(
					48_000,
					config.streams,
					config.coupled_streams,
					&config.mapping[..channels],
					opus::Application::LowDelay,
				)
				.unwrap();
				encoder.set_bitrate(opus::Bitrate::Bits(config.bitrate as i32)).unwrap();
				let packets: Vec<String> = (0..30)
					.map(|packet| {
						let mut pcm = vec![0f32; 480 * channels];
						for i in 0..480 {
							let t = (packet * 480 + i) as f32 / 48_000.0;
							pcm[i * channels + loud] = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
						}
						hex(&encoder.encode_vec_float(&pcm, 4000).unwrap())
					})
					.collect();
				out.push(serde_json::json!({
					"channels": channels,
					"streams": config.streams,
					"coupled": config.coupled_streams,
					"mapping": &config.mapping[..channels],
					"loud": loud,
					"packets": packets,
				}));
			}
		}
		std::fs::write(path, serde_json::to_vec(&out).unwrap()).unwrap();
	}

	#[tokio::test]
	async fn shutdown_before_start_releases_packet_handler() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		spawn_handle_audio_packets(
			packet_rx,
			socket,
			start.waiter(),
			stop.clone(),
			watch::channel(AudioSink::GameStream).1,
		);

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(1), packet_tx.closed())
			.await
			.expect("packet handler kept its socket after shutdown");
	}

	#[test]
	fn parse_valid_surround_params_51_passthrough() {
		let parsed = SurroundParams::parse("642014523").expect("should parse webOS 5.1 surroundParams");
		assert_eq!(parsed.channels, AudioChannels::Surround51);
		assert_eq!(parsed.streams, 4);
		assert_eq!(parsed.coupled_streams, 2);
		assert_eq!(parsed.mapping, [0, 1, 4, 5, 2, 3, 0, 0]);
	}

	#[test]
	fn parse_valid_surround_params_stereo_and_71() {
		let stereo = SurroundParams::parse("21101").expect("should parse stereo surroundParams");
		assert_eq!(stereo.channels, AudioChannels::Stereo);
		assert_eq!(stereo.streams, 1);
		assert_eq!(stereo.coupled_streams, 1);
		assert_eq!(&stereo.mapping[..2], &[0, 1]);

		let surround71 = SurroundParams::parse("85301456723").expect("should parse 7.1 surroundParams");
		assert_eq!(surround71.channels, AudioChannels::Surround71);
		assert_eq!(surround71.streams, 5);
		assert_eq!(surround71.coupled_streams, 3);
		assert_eq!(surround71.mapping, [0, 1, 4, 5, 6, 7, 2, 3]);
	}

	#[test]
	fn parse_rejects_malformed_surround_params() {
		// Empty or too short
		assert!(SurroundParams::parse("").is_err());
		assert!(SurroundParams::parse("64").is_err());
		assert!(SurroundParams::parse("64201452").is_err());
		// Too long
		assert!(SurroundParams::parse("6420145230").is_err());
		// Non-digit characters
		assert!(SurroundParams::parse("64201452x").is_err());
		assert!(SurroundParams::parse("642-14523").is_err());
		// Unsupported channel count
		assert!(SurroundParams::parse("4220123").is_err());
		// Invalid stream / coupled stream counts
		assert!(SurroundParams::parse("600000000").is_err());
		assert!(SurroundParams::parse("623012345").is_err()); // coupled > streams
		assert!(SurroundParams::parse("654012345").is_err()); // streams + coupled > channels
		// Mapping index out of bounds (>= streams + coupled_streams)
		assert!(SurroundParams::parse("642014526").is_err());
		// Unmapped coded channel (duplicate index leaves channel 5 unmapped)
		assert!(SurroundParams::parse("642014423").is_err());
		// parse_optional falls back safely to None
		assert_eq!(SurroundParams::parse_optional(Some("bad")), None);
		assert_eq!(SurroundParams::parse_optional(None), None);
	}

	#[test]
	fn audio_config_honors_surround_params_even_when_high_quality() {
		let sp = SurroundParams::parse("642014523").unwrap();
		let config = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, true, Some(sp));
		assert_eq!(config.channels, AudioChannels::Surround51);
		assert!(config.high_quality);
		assert_eq!(config.stream_config.streams, 4);
		assert_eq!(config.stream_config.coupled_streams, 2);
		assert_eq!(config.stream_config.mapping, [0, 1, 4, 5, 2, 3, 0, 0]);

		// Verify libopus accepts the resulting configuration with CBR and high-quality bitrate.
		let mut encoder = opus::MSEncoder::new(
			SINK_SAMPLE_RATE,
			config.stream_config.streams,
			config.stream_config.coupled_streams,
			&config.stream_config.mapping[..config.stream_config.channels as usize],
			opus::Application::LowDelay,
		)
		.expect("libopus should accept 4-stream 2-coupled 5.1 layout");
		encoder.set_vbr(false).expect("set_vbr(false) should succeed");
		encoder
			.set_bitrate(opus::Bitrate::Bits(config.stream_config.bitrate as i32))
			.expect("set_bitrate should succeed");
	}

	#[test]
	fn audio_config_without_surround_params_preserves_default_behavior() {
		let high_51 = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, true, None);
		assert_eq!(high_51.stream_config, OPUS_HIGH_SURROUND51);

		let normal_51 = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, false, None);
		assert_eq!(normal_51.stream_config, OPUS_SURROUND51);

		// Mismatched channel count in surround_params is ignored.
		let sp = SurroundParams::parse("642014523").unwrap();
		let stereo = AudioConfig::from_channels_with_surround_params(AudioChannels::Stereo, 0x3, true, Some(sp));
		assert_eq!(stereo.stream_config, OPUS_HIGH_STEREO);
	}

	#[test]
	fn stereo_override_22001_is_ignored_in_audio_config() {
		let sp = SurroundParams::parse("22001").expect("22001 should parse as valid stereo surroundParams");
		assert_eq!(sp.channels, AudioChannels::Stereo);
		assert_eq!(sp.streams, 2);
		assert_eq!(sp.coupled_streams, 0);

		let normal = AudioConfig::from_channels_with_surround_params(AudioChannels::Stereo, 0x3, false, Some(sp));
		assert_eq!(normal.stream_config, OPUS_STEREO);
		assert_eq!(normal.stream_config.streams, 1);
		assert_eq!(normal.stream_config.coupled_streams, 1);
		assert_eq!(&normal.stream_config.mapping[..2], &[0, 1]);

		let high = AudioConfig::from_channels_with_surround_params(AudioChannels::Stereo, 0x3, true, Some(sp));
		assert_eq!(high.stream_config, OPUS_HIGH_STEREO);
		assert_eq!(high.stream_config.streams, 1);
		assert_eq!(high.stream_config.coupled_streams, 1);
		assert_eq!(&high.stream_config.mapping[..2], &[0, 1]);
	}

	#[tokio::test]
	async fn surround51_642014523_six_tone_encode_decode_and_resume() {
		use aes::cipher::{Array, BlockModeDecrypt, KeyIvInit};
		use inout::block_padding::Pkcs7;

		use crate::rtsp::format_sdp_description;
		use crate::session::SessionKeyData;
		use crate::session::stream::audio::pulse_server::AudioFrame;

		const CHANNELS: usize = 6;
		const PACKET_DURATION_MS: u32 = 5;
		const SAMPLES_PER_FRAME: usize = (SINK_SAMPLE_RATE as usize * PACKET_DURATION_MS as usize) / 1000;
		const WARMUP_FRAMES: usize = 20;
		const MEASURE_FRAMES: usize = 40; // 40 * 240 = 9600 samples = 0.2 s (integer cycles for all 6 tones)
		const PHASE_FRAMES: usize = WARMUP_FRAMES + MEASURE_FRAMES;
		// FL, FR, FC, LFE, RL, RR
		const TONE_FREQS_HZ: [f64; CHANNELS] = [200.0, 400.0, 600.0, 100.0, 800.0, 1000.0];
		const TONE_AMPLITUDE: f32 = 0.4;

		fn decoder_from_sdp(sdp: &str) -> opus::MSDecoder {
			let hq_51 = sdp
				.lines()
				.filter_map(|line| line.strip_prefix("a=fmtp:97 surround-params="))
				.filter(|val| val.starts_with('6'))
				.nth(1)
				.expect("SDP should contain high-quality 5.1 surround-params");
			assert_eq!(hq_51, "642014523");

			let bytes = hq_51.as_bytes();
			let channels = (bytes[0] - b'0') as usize;
			let streams = bytes[1] - b'0';
			let coupled_streams = bytes[2] - b'0';
			let mapping: Vec<u8> = bytes[3..3 + channels].iter().map(|b| b - b'0').collect();
			assert_eq!(channels, CHANNELS);
			assert_eq!(streams, 4);
			assert_eq!(coupled_streams, 2);
			assert_eq!(mapping, vec![0, 1, 4, 5, 2, 3]);

			opus::MSDecoder::new(SINK_SAMPLE_RATE, streams, coupled_streams, &mapping)
				.expect("MSDecoder should accept SDP 642014523 layout")
		}

		fn decrypt_audio_rtp(packet: &[u8], keys: &SessionKeyData) -> Vec<u8> {
			assert!(packet.len() > RTP_HEADER_SIZE);
			assert_eq!(packet[1] & 0x7f, OPUS_PAYLOAD_TYPE);
			let seq = u16::from_be_bytes([packet[2], packet[3]]);
			let iv_val = (keys.remote_input_key_id as u32).wrapping_add(seq as u32);
			let mut iv_bytes = [0u8; 16];
			iv_bytes[..4].copy_from_slice(&iv_val.to_be_bytes());

			let key: &Array<u8, _> = keys.remote_input_key.as_slice().try_into().unwrap();
			let iv: &Array<u8, _> = iv_bytes.as_slice().try_into().unwrap();
			let cipher = cbc::Decryptor::<aes::Aes128>::new(key, iv);
			let mut buf = packet[RTP_HEADER_SIZE..].to_vec();
			let pt = cipher
				.decrypt_padded::<Pkcs7>(&mut buf)
				.expect("AES-128-CBC audio payload decryption should succeed");
			pt.to_vec()
		}

		fn dft_magnitude(samples: &[f32], freq_hz: f64) -> f64 {
			let n = samples.len() as f64;
			let mut re = 0.0f64;
			let mut im = 0.0f64;
			let step = 2.0 * std::f64::consts::PI * freq_hz / SINK_SAMPLE_RATE as f64;
			for (i, &s) in samples.iter().enumerate() {
				let angle = step * i as f64;
				re += (s as f64) * angle.cos();
				im -= (s as f64) * angle.sin();
			}
			2.0 * (re * re + im * im).sqrt() / n
		}

		fn assert_six_tone_isolation(decoded_by_channel: &[Vec<f32>; CHANNELS], phase_label: &str) {
			for (ch, samples) in decoded_by_channel.iter().enumerate() {
				assert_eq!(samples.len(), MEASURE_FRAMES * SAMPLES_PER_FRAME);
				let target_mag = dft_magnitude(samples, TONE_FREQS_HZ[ch]);
				assert!(
					target_mag > 0.15,
					"{phase_label}: channel {ch} ({} Hz) target magnitude too weak: {target_mag:.4}",
					TONE_FREQS_HZ[ch]
				);
				for (other_ch, &other_freq) in TONE_FREQS_HZ.iter().enumerate() {
					if other_ch == ch {
						continue;
					}
					let leakage = dft_magnitude(samples, other_freq);
					assert!(
						target_mag > leakage * 10.0,
						"{phase_label}: channel {ch} ({} Hz, mag={target_mag:.4}) leaked {} Hz (mag={leakage:.4})",
						TONE_FREQS_HZ[ch],
						other_freq
					);
				}
			}
		}

		let sp = SurroundParams::parse("642014523").unwrap();
		let audio_config =
			AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, true, Some(sp));
		assert_eq!(audio_config.stream_config.streams, 4);
		assert_eq!(audio_config.stream_config.coupled_streams, 2);
		assert_eq!(&audio_config.stream_config.mapping[..CHANNELS], &[0, 1, 4, 5, 2, 3]);

		let initial_keys = SessionKeyData {
			remote_input_key: vec![0x11; 16],
			remote_input_key_id: 0x0102_0304,
		};
		let (keys_tx, keys_rx) = watch::channel(initial_keys.clone());
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(8);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(8);
		let (packet_tx, mut packet_rx) = mpsc::channel(32);
		let stop = ShutdownManager::new();
		let start = StartSignal::new();

		AudioEncoder::spawn(
			SINK_SAMPLE_RATE,
			PACKET_DURATION_MS,
			&audio_config.stream_config,
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			true,
			Arc::new(AtomicBool::new(false)),
			packet_tx,
			stop.clone(),
			start.waiter(),
		)
		.expect("AudioEncoder::spawn should succeed for 642014523");
		start.trigger();

		let mut sample_cursor = 0usize;

		let run_phase = async |decoder: &mut opus::MSDecoder,
		                       keys: &SessionKeyData,
		                       sample_cursor: &mut usize,
		                       packet_rx: &mut mpsc::Receiver<Vec<u8>>,
		                       phase_label: &str| {
			let mut decoded_by_channel: [Vec<f32>; CHANNELS] = std::array::from_fn(|_| Vec::new());
			let mut decode_buf = vec![0.0f32; SAMPLES_PER_FRAME * CHANNELS];

			for frame_idx in 0..PHASE_FRAMES {
				// Drain recycled frames so the recycle channel never fills.
				while frame_recycle_rx.try_recv().is_ok() {}

				let mut pcm = vec![0.0f32; SAMPLES_PER_FRAME * CHANNELS];
				for i in 0..SAMPLES_PER_FRAME {
					let t = (*sample_cursor + i) as f64 / SINK_SAMPLE_RATE as f64;
					for (ch, &freq) in TONE_FREQS_HZ.iter().enumerate() {
						pcm[i * CHANNELS + ch] = TONE_AMPLITUDE * (2.0 * std::f64::consts::PI * freq * t).sin() as f32;
					}
				}
				*sample_cursor += SAMPLES_PER_FRAME;

				frame_tx
					.send(AudioFrame {
						buf: pcm,
						capture_ts_ms: 0,
					})
					.expect("encoder should accept audio frame");

				// Receive packets until we get the next Opus RTP data packet (skipping FEC parity packets).
				let rtp_packet = loop {
					let pkt = tokio::time::timeout(std::time::Duration::from_secs(2), packet_rx.recv())
						.await
						.expect("timed out waiting for audio packet")
						.expect("audio packet channel closed unexpectedly");
					if pkt.len() > RTP_HEADER_SIZE && (pkt[1] & 0x7f) == OPUS_PAYLOAD_TYPE {
						break pkt;
					}
				};

				let opus_payload = decrypt_audio_rtp(&rtp_packet, keys);
				let decoded_samples = decoder
					.decode_float(&opus_payload, &mut decode_buf, false)
					.expect("MSDecoder::decode_float should succeed");
				assert_eq!(decoded_samples, SAMPLES_PER_FRAME);

				if frame_idx >= WARMUP_FRAMES {
					for i in 0..decoded_samples {
						for ch in 0..CHANNELS {
							decoded_by_channel[ch].push(decode_buf[i * CHANNELS + ch]);
						}
					}
				}
			}

			assert_six_tone_isolation(&decoded_by_channel, phase_label);
		};

		// Phase 1: initial session with launch SDP and initial keys.
		let initial_sdp = format_sdp_description(3, 5, Some(sp));
		let mut initial_decoder = decoder_from_sdp(&initial_sdp);
		run_phase(
			&mut initial_decoder,
			&initial_keys,
			&mut sample_cursor,
			&mut packet_rx,
			"initial",
		)
		.await;

		// Phase 2: resume with rotated SessionKeyData and a fresh MSDecoder initialized from resumed DESCRIBE SDP.
		let resumed_keys = SessionKeyData {
			remote_input_key: vec![0x22; 16],
			remote_input_key_id: 0x0506_0708,
		};
		keys_tx.send_replace(resumed_keys.clone());

		let resumed_sdp = format_sdp_description(3, 5, Some(sp));
		let mut resumed_decoder = decoder_from_sdp(&resumed_sdp);
		run_phase(
			&mut resumed_decoder,
			&resumed_keys,
			&mut sample_cursor,
			&mut packet_rx,
			"resumed",
		)
		.await;

		let _ = stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
		drop(frame_tx);
	}
}
