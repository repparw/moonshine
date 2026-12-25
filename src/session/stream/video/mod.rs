use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};

use crate::gpu::GpuContext;
use crate::session::SessionKeysReceiver;
use crate::session::compositor::CompositorFrames;
use crate::session::compositor::frame::HdrModeState;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::ping_routes::{ClientAddress, PingRoutes, Port, Routed};
use crate::session::stream::{StartSignal, StartWaiter};
use frame_hub::FrameHub;

pub(crate) mod client_fec;
pub(crate) mod congestion;
pub(crate) mod frame_hub;
mod gf16;
mod gso_socket;
pub(crate) mod host_timing;
pub(crate) mod http_bitrate;
pub(crate) mod keep_awake;
pub(crate) mod link_notice;
mod live;
pub(crate) mod loss_pace;
pub mod pacing;
mod packetizer;
mod pipeline;
pub(crate) mod pipeline_rates;
mod pyrowave_records;
pub(crate) mod rate;
pub(crate) mod rate_control;
mod shard_batch;

pub use crate::session::compositor::frame::FrameColorSpace;
use gso_socket::UdpGsoSocket;
use live::LiveVideo;
pub(crate) use pipeline::KcmpProbe;
use pipeline::{BatchPayload, MAX_FRAMES_IN_FLIGHT, PacketBatch, VideoPipeline};

/// An encoded frame for a sink that does its own framing (the browser).
#[derive(Debug)]
pub struct EncodedFrame {
	/// The bitstream: Annex B for H.264 and HEVC, OBUs for AV1.
	pub data: Vec<u8>,
	pub key_frame: bool,
	/// Whether the frame recovers from a reference frame invalidation.
	pub recovery: bool,
	/// Counts from 1 after each reset of the stream.
	pub frame_number: u32,
	/// When the compositor made the frame.
	pub captured_at: std::time::Instant,
}

/// Where the video stream sends its frames. There is one encoder per session; a takeover only
/// changes the sink.
#[derive(Clone, Debug, Default)]
pub(crate) enum VideoSink {
	/// The GameStream client, at the address its PINGs come from.
	#[default]
	GameStream,
	/// A browser. The sender waits when this channel is full, so the pipeline drops captures
	/// before it encodes them.
	Browser(mpsc::Sender<EncodedFrame>),
}

/// Configuration for the video stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoStreamConfig {
	/// Port to use for streaming video data.
	pub port: u16,

	/// What percentage of data packets should be parity packets.
	pub fec_percentage: u8,

	/// Whether to enable video stream encryption (AES-128-GCM).
	#[serde(default)]
	pub encrypt: bool,

	/// Whether to emit a WARN log when a single frame takes longer to encode and
	/// packetize than the frame budget.
	#[serde(default)]
	pub log_frame_spikes: bool,

	/// Upper bound for the client-requested video packet size, in bytes.
	///
	/// Moonlight's default packet size (1392 bytes) can exceed the path MTU
	/// over VPNs and tunnels, causing fragmented, dropped video. When non-zero,
	/// the client's `x-nv-video[0].packetSize` is clamped to this value; a
	/// smaller client request is honored. `0` disables the cap.
	///
	/// This is the stream's packet size, not a raw interface MTU: the on-wire
	/// UDP payload is `max_packet_size + 16` bytes. For example, to fit a
	/// 1420-byte WireGuard MTU over IPv4, use 1376 (1420 minus the 20-byte IP
	/// and 8-byte UDP headers and the 16-byte stream overhead).
	#[serde(default)]
	pub max_packet_size: usize,

	/// Size of the video socket's send buffer, in bytes.
	///
	/// Data in the send buffer has already left the pipeline, so it isn't
	/// covered by its frame dropping: when the host's own uplink is slower
	/// than the bitrate, up to this much video can queue in the kernel. The
	/// buffer only fills when that uplink is the bottleneck.
	///
	/// `0` sizes it to fit a keyframe burst (about eight average frames at the
	/// stream's bitrate and frame rate), keeping a larger host default. A
	/// non-zero value sets the size exactly, even below the host default: a
	/// smaller buffer lowers the worst-case queueing, at the cost of keyframes
	/// waiting for the socket to drain. The kernel caps it at
	/// `net.core.wmem_max`.
	#[serde(default)]
	pub send_buffer_size: usize,

	/// How the encoder holds the stream to its bitrate.
	#[serde(default)]
	pub rate_control: RateControlMode,

	/// Whether the host lowers the bitrate when a client's reports show that the network cannot
	/// carry it (Nightjar clients), and raises it again after. With `false`, the stream keeps the
	/// client's bitrate; the share of FEC still follows the client's reports.
	#[serde(default = "default_adaptive_bitrate")]
	pub adaptive_bitrate: bool,

	/// Whether the host measures the light of each HDR picture, for screens that adapt to it: the
	/// stream then carries HDR10+ data (HEVC and AV1), and Nightjar clients may pick Dolby Vision.
	#[serde(default)]
	pub dynamic_hdr: bool,
}

fn default_adaptive_bitrate() -> bool {
	true
}

/// How the encoder holds the stream to its bitrate. Either way, no frame goes
/// over the per-frame budget (bitrate / frame rate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateControlMode {
	/// Constant bitrate. Some drivers (RADV) pad frames that need fewer bits
	/// with filler data up to the budget.
	#[default]
	Cbr,
	/// Variable bitrate capped at the bitrate: frames that need fewer bits are
	/// sent at their size, without filler. Needs a driver that supports VBR
	/// encoding.
	Vbr,
}

/// Smallest accepted packet size. Lower values would leave almost no room for
/// payload after the 16-byte NV video header, so a lower cap is ignored and a
/// smaller client request is rejected.
const MIN_PACKET_SIZE: usize = 200;
/// Largest accepted packet size, so one stream packet fits an IPv6 UDP datagram:
/// 65_535 - 40 (IPv6) - 8 (UDP) - 16 (stream overhead). The packetizer sizes its
/// buffers from the client's value, so an unbounded request could exhaust memory.
const MAX_PACKET_SIZE: usize = 65_471;

impl VideoStreamConfig {
	/// Whether a negotiated packet size is safe to packetize with.
	pub(crate) fn valid_packet_size(size: usize) -> bool {
		(MIN_PACKET_SIZE..=MAX_PACKET_SIZE).contains(&size)
	}

	/// Clamp a client-requested video packet size to `max_packet_size`.
	///
	/// A client only asks for what it believes it can receive, so a request
	/// smaller than the cap is honored; the cap only lowers oversized requests.
	/// A cap of `0` disables the limit.
	pub(crate) fn clamp_packet_size(&self, requested: usize) -> usize {
		if self.max_packet_size == 0 {
			return requested;
		}
		if self.max_packet_size < MIN_PACKET_SIZE {
			tracing::warn!(
				"max_packet_size {} is below the minimum of {MIN_PACKET_SIZE}, ignoring the cap.",
				self.max_packet_size
			);
			return requested;
		}
		requested.min(self.max_packet_size)
	}
}

impl Default for VideoStreamConfig {
	fn default() -> Self {
		Self {
			port: 47998,
			fec_percentage: 20,
			encrypt: false,
			log_frame_spikes: false,
			max_packet_size: 0,
			send_buffer_size: 0,
			rate_control: RateControlMode::default(),
			adaptive_bitrate: true,
			dynamic_hdr: false,
		}
	}
}

/// The video bitrate that keeps a stream within `configured` bits per second,
/// as Sunshine computes it from `x-ml-video.configuredBitrateKbps` in
/// `cmd_announce()` (src/rtsp.cpp): take off the FEC parity (unless over 80%),
/// then the audio bitrate (at most a fifth of what's left), then 500 kb/s for
/// packet headers and control traffic (at most a tenth). The caps stop a low
/// bitrate from leaving almost nothing for video.
pub fn video_bitrate_within(configured: usize, fec_percentage: u8, audio_bitrate: usize) -> usize {
	let mut bitrate = configured as u64;
	if fec_percentage <= 80 {
		bitrate = bitrate * (100 - u64::from(fec_percentage)) / 100;
	}
	bitrate -= (audio_bitrate as u64).min(bitrate / 5);
	bitrate -= 500_000.min(bitrate / 10);
	bitrate as usize
}

/// Average frames a keyframe burst spans, FEC included, for sizing the
/// socket's send buffer when `send_buffer_size` is automatic.
const KEYFRAME_BURST_FRAMES: usize = 8;

/// Send buffer size that fits a keyframe burst at `bitrate` (bits per second)
/// and `fps`.
fn keyframe_burst_bytes(bitrate: usize, fps: u32) -> usize {
	let fps = usize::try_from(fps.max(1)).unwrap_or(usize::MAX);
	bitrate / 8 / fps * KEYFRAME_BURST_FRAMES
}

/// Statistics line format a `frame` line follows. Version 1 is [`FrameStats`]'s fields in
/// declaration order with their own names, every duration as whole microseconds, absent durations
/// omitted.
pub const STATS_VERSION: u8 = 1;

/// Writes a duration as whole microseconds, the unit every duration in this format uses.
fn serialize_micros<S: serde::Serializer>(duration: &std::time::Duration, serializer: S) -> Result<S::Ok, S::Error> {
	serializer.serialize_u64(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX))
}

/// Writes an optional duration as whole microseconds. Pair with `skip_serializing_if` so absent
/// durations leave the record entirely.
fn serialize_micros_opt<S: serde::Serializer>(
	duration: &Option<std::time::Duration>,
	serializer: S,
) -> Result<S::Ok, S::Error> {
	match duration {
		Some(duration) => serialize_micros(duration, serializer),
		None => serializer.serialize_none(),
	}
}

/// Writes a point in time as microseconds since the Unix epoch.
fn serialize_unix_micros<S: serde::Serializer>(time: &std::time::SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
	let since_epoch = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
	serialize_micros(&since_epoch, serializer)
}

/// Per-frame encoding statistics emitted by the video pipeline.
///
/// Sent in `StreamEvent::Frame`.
///
/// This struct's serde representation is the statistics socket's wire format: fields are written
/// with their own names in declaration order, durations as whole microseconds, and an absent duration is
/// omitted. A field added here is published on the socket by the same commit, so a field that must
/// stay internal needs `#[serde(skip)]`. `src/stats_socket.rs` locks the resulting format.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FrameStats {
	/// The frame's number on the wire (its frame index), which the client sees too, so the two
	/// sides' records of a frame can be matched.
	pub frame_number: u32,
	/// When the frame was captured, by the wall clock.
	#[serde(serialize_with = "serialize_unix_micros")]
	pub captured_at: std::time::SystemTime,
	/// The color space of the captured content; `None` for a keyframe re-encoded without a new
	/// capture.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub content: Option<FrameColorSpace>,
	/// Time the frame spent waiting in the compositor's output channel.
	#[serde(serialize_with = "serialize_micros")]
	pub channel_wait: std::time::Duration,
	/// Time spent importing the DMA-BUF into Vulkan.
	#[serde(serialize_with = "serialize_micros")]
	pub import: std::time::Duration,
	/// Time spent on GPU color conversion.
	#[serde(serialize_with = "serialize_micros")]
	pub convert: std::time::Duration,
	/// Time spent submitting the frame to the asynchronous encoder.
	#[serde(serialize_with = "serialize_micros")]
	pub submit: std::time::Duration,
	/// Time between submit completion and the packet consumer awaiting the encode future.
	#[serde(serialize_with = "serialize_micros")]
	pub consumer_queue: std::time::Duration,
	/// Elapsed wall time from submit completion until the consumer obtains the encoded packet.
	/// Includes time queued before the consumer polls the encode future.
	#[serde(serialize_with = "serialize_micros")]
	pub encode_wait: std::time::Duration,
	/// GPU video encode command duration, when the video queue supports timestamps.
	/// This excludes conversion, queueing, and bitstream readback, and is part of `encode_wait`.
	#[serde(serialize_with = "serialize_micros_opt", skip_serializing_if = "Option::is_none")]
	pub gpu_encode: Option<std::time::Duration>,
	/// Pixelforge's wall time from encode submission until bitstream readback finishes.
	/// Available when the video queue supports timestamps. This includes GPU
	/// scheduling and readback, but not the consumer's post-completion scheduling, and is part of
	/// `encode_wait`.
	#[serde(serialize_with = "serialize_micros_opt", skip_serializing_if = "Option::is_none")]
	pub bitstream_ready: Option<std::time::Duration>,
	/// Time spent packetizing the encoded data.
	#[serde(serialize_with = "serialize_micros")]
	pub packetize: std::time::Duration,
	/// Time spent sending the packets over the channel.
	#[serde(serialize_with = "serialize_micros")]
	pub send: std::time::Duration,
	/// Total end-to-end latency for this frame.
	#[serde(serialize_with = "serialize_micros")]
	pub total: std::time::Duration,
	/// Number of bytes encoded for this frame.
	pub encoded_bytes: usize,
	/// Whether this frame is a key (IDR) frame.
	pub is_key_frame: bool,
}

/// A video stream's start, frames and end, in that order.
///
/// Receivable through `SessionManager::bench_stats_receiver()`.
#[derive(Clone, Debug)]
pub enum StreamEvent {
	/// The encoder for a new stream is ready.
	Started(StreamInfo),
	/// A frame was encoded and sent.
	Frame(FrameStats),
	/// The stream ended, after its last frame.
	Stopped,
}

/// Where the video pipeline sends its [`StreamEvent`]s. It also keeps the stream in progress, so
/// a reader that joins partway through can be told what it missed.
#[derive(Clone)]
pub struct StatsSender {
	events: broadcast::Sender<StreamEvent>,
	/// The stream in progress. Locked while a stream's start or end is broadcast, and while a
	/// reader reads it and subscribes, so a reader sees each start and end exactly once: in this,
	/// or as an event.
	current: Arc<std::sync::Mutex<Option<StreamInfo>>>,
}

impl StatsSender {
	pub(crate) fn new(capacity: usize) -> Self {
		Self {
			events: broadcast::channel(capacity).0,
			current: Default::default(),
		}
	}

	/// Every event from now on.
	pub(crate) fn subscribe(&self) -> broadcast::Receiver<StreamEvent> {
		self.events.subscribe()
	}

	/// The stream in progress, if any, and every event after it.
	pub(crate) fn join(&self) -> (Option<StreamInfo>, broadcast::Receiver<StreamEvent>) {
		let current = self.lock_current();
		(*current, self.events.subscribe())
	}

	pub(crate) fn started(&self, info: StreamInfo) {
		let mut current = self.lock_current();
		*current = Some(info);
		let _ = self.events.send(StreamEvent::Started(info));
	}

	pub(crate) fn frame(&self, stats: FrameStats) {
		let _ = self.events.send(StreamEvent::Frame(stats));
	}

	pub(crate) fn stopped(&self) {
		let mut current = self.lock_current();
		*current = None;
		let _ = self.events.send(StreamEvent::Stopped);
	}

	fn lock_current(&self) -> std::sync::MutexGuard<'_, Option<StreamInfo>> {
		self.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}
}

/// The video stream as negotiated with the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StreamInfo {
	/// Width in pixels.
	pub width: u32,
	/// Height in pixels.
	pub height: u32,
	/// Frames per second.
	pub fps: u32,
	/// Target bitrate in bits per second.
	pub bitrate: usize,
	#[serde(rename = "codec")]
	pub video_format: VideoFormat,
	pub dynamic_range: VideoDynamicRange,
	#[serde(rename = "chroma")]
	pub chroma_sampling_type: VideoChromaSampling,
}

impl From<&VideoStreamContext> for StreamInfo {
	fn from(context: &VideoStreamContext) -> Self {
		Self {
			width: context.width,
			height: context.height,
			fps: context.fps,
			bitrate: context.bitrate,
			video_format: context.video_format,
			dynamic_range: context.dynamic_range,
			chroma_sampling_type: context.chroma_sampling_type,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoFormat {
	#[default]
	H264,
	Hevc,
	Av1,
	/// PyroWave, an intra-only wavelet codec on compute shaders (pixelforge's `pyrowave`), for the
	/// browser and for native clients that decode it (Nightjar: `bitStreamFormat` 3).
	PyroWave,
}

impl TryFrom<u32> for VideoFormat {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::H264),
			1 => Ok(Self::Hevc),
			2 => Ok(Self::Av1),
			3 => Ok(Self::PyroWave),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoDynamicRange {
	#[default]
	Sdr,
	Hdr,
}

impl TryFrom<u32> for VideoDynamicRange {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Sdr),
			1 => Ok(Self::Hdr),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoChromaSampling {
	#[default]
	Yuv420,
	Yuv444,
}

impl TryFrom<u32> for VideoChromaSampling {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Yuv420),
			1 => Ok(Self::Yuv444),
			_ => Err(()),
		}
	}
}

#[derive(Clone, Debug, Default)]
pub struct VideoStreamContext {
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// The exact frame rate, in thousandths of a frame per second: `fps` rounded is this, but
	/// a client may ask for 59.94.
	pub fps_millihz: u32,

	/// Size of each encoded packet in bytes.
	pub packet_size: usize,

	/// Target bitrate for the video stream in bits per second.
	pub bitrate: usize,

	/// Minimum number of FEC packets to include for each frame.
	pub minimum_fec_packets: u32,

	/// Whether to apply QoS markings to video stream packets.
	pub qos: bool,

	/// Video format to use for encoding the stream.
	pub video_format: VideoFormat,

	/// Dynamic range of the video stream.
	pub dynamic_range: VideoDynamicRange,

	/// What an HDR stream is (Nightjar's `x-rl-video[0].hdrFormat`).
	pub hdr_format: crate::extensions::HdrFormat,

	/// Whether an HDR10 stream tells the screen about each picture, as HDR10+ does.
	pub hdr10_plus: bool,

	/// Whether the 4:2:0 stream carries a 4:4:4 picture as its samples (Nightjar's
	/// `x-rl-video[0].chromaPacking`).
	pub packed_444: bool,

	/// How fast the packets of a frame leave, in bits per second; `None`: as fast as they go.
	pub pace: Option<u64>,
	/// The packets are larger than an ordinary network carries, on a link that has room for
	/// them: they go whole or not at all.
	pub jumbo_packets: bool,
	/// Whether a native client takes PyroWave frames with record framing
	/// (`x-ss-video[0].pyrowaveFeatures:1`).
	pub pyrowave_records: bool,

	/// Whether each frame carries its capture time after the frame header
	/// (`x-ml-video.captureTiming:1`).
	pub capture_timing: bool,

	/// Whether the client asked for GF(2^16) video FEC (`x-rl-video[0].fecGf16:1`).
	pub fec_gf16: bool,

	/// The idle gap after which the video socket sends a keep-awake datagram, when the client
	/// asked for it (`x-rl-video[0].wifiKeepAwake`).
	pub wifi_keep_awake: Option<std::time::Duration>,

	/// Chroma sampling type for the video stream.
	pub chroma_sampling_type: VideoChromaSampling,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,

	/// Whether the client asked for full-range (0-255) rather than
	/// limited-range (16-235) luma.
	pub full_range: bool,

	/// Whether the client has enabled video encryption.
	pub encrypt_video: bool,

	/// The bitrate the client launched with, in kb/s: the unit of its bitrate changes.
	pub launch_bitrate_kbps: u32,

	/// The audio bitrate inside the client's bitrate, when that bitrate also holds FEC and audio
	/// (a Moonlight launch). `None` when it is the encoder's own.
	pub audio_bitrate: Option<usize>,

	/// The wire rate of one more copy of each audio packet, when the client takes repeated audio
	/// packets.
	pub audio_repeat_bps: Option<u64>,

	/// The share of video FEC the client asked for at launch.
	pub fec_choice: client_fec::FecChoice,

	/// Whether the client acknowledges LTR frames (`rlLtrAck=1`), so the encoder keeps the newest
	/// one it acknowledged to recover from.
	pub acknowledged_references: bool,

	/// The client's measured display, which HDR apps were told to target; it gives the HDR
	/// metadata of content that declares none.
	pub display_luminance: Option<ferriscope::DisplayLuminance>,

	/// The DVR's tap on the owner's stream, while the DVR is on.
	pub dvr: Option<Arc<crate::dvr::Tap>>,
}

impl VideoStreamContext {
	/// How the client's bitrate maps to the encoder's, with `fec_percent` FEC at launch.
	pub(crate) fn budget(&self, fec_percent: u8) -> rate_control::Budget {
		rate_control::Budget {
			launch_kbps: self.launch_bitrate_kbps,
			launch_encoder_bps: self.bitrate,
			audio_bps: self.audio_bitrate,
			launch_fec_percent: fec_percent,
		}
	}
}

/// What a client says about the reference frames, for the encode loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReferenceRequest {
	/// It could not decode the frames `[first, last]`, client frame indices.
	Invalidate { first: u32, last: u32 },
	/// It decoded the LTR frame with this client frame index (control message 0x0350).
	Acknowledge(u32),
}

/// Handle returned by `VideoStream::start` that gates the pipeline and packet handler.
///
/// The pipeline and packet handler are spawned immediately but wait for the start flag
/// until `trigger()` is called on `StartB`.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle {
	start: StartSignal,
	idr_tx: broadcast::Sender<()>,
	/// Reference frame invalidations and acknowledgements.
	reference_tx: broadcast::Sender<ReferenceRequest>,
	/// Set by a resume; the packet handler fires the reset on the client's next PING.
	resume_pending: Arc<AtomicBool>,
	/// Where the frames go.
	sink: Arc<watch::Sender<VideoSink>>,
	/// Bitrate and frame rate changes for the encode loop.
	rate_tx: mpsc::UnboundedSender<rate::StreamChange>,
	/// When each video datagram was sent, for the client's arrival reports.
	send_log: Arc<congestion::SendLog>,
	/// What changes while the stream runs.
	live: Arc<LiveVideo>,
	/// Fills the video's gaps with keep-awake datagrams.
	keep_awake: watch::Sender<Option<std::time::Duration>>,
	/// What the rate controller starts from.
	rate_config: rate_control::RateConfig,
	/// Whether audio packets go out twice, which the rate controller decides.
	audio_repeats: Arc<AtomicBool>,
	/// The bitrate as `/serverinfo` and `/bitrate` show and set it.
	http_bitrate: http_bitrate::HttpBitrate,
	/// A guest's HDR mode and metadata, as its encoder finds them in the capture. The owner's go
	/// to the session.
	guest_hdr_mode: Option<watch::Receiver<HdrModeState>>,
}

impl VideoStreamHandle {
	/// The bitrate as `/serverinfo` and `/bitrate` show and set it.
	pub fn http_bitrate(&self) -> &http_bitrate::HttpBitrate {
		&self.http_bitrate
	}

	/// Signal the video pipeline and packet handler to begin processing.
	pub fn trigger(&self) {
		self.start.trigger();
	}

	/// Request an IDR (key) frame from the encoder.
	pub fn request_idr_frame(&self) {
		let _ = self.idr_tx.send(());
	}

	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.reference_tx.send(ReferenceRequest::Invalidate { first, last });
	}

	/// The client decoded the LTR frame `frame`, a client frame index. The encoder keeps it to
	/// recover from when a loss covers its whole reference window.
	pub fn acknowledge_reference_frame(&self, frame: u32) {
		let _ = self.reference_tx.send(ReferenceRequest::Acknowledge(frame));
	}

	/// Reset the stream's frame/sequence counters for a resuming client.
	///
	/// Called when a client reconnects to an already-running session. The pipeline
	/// keeps incrementing `frame_number` for the lifetime of the session, but a fresh
	/// Moonlight session expects frame numbers to start at 1; without a reset it counts
	/// the jump as massive frame loss and reports a poor connection. This also forces an
	/// IDR so the resumed client has a decodable starting frame.
	///
	/// The reset waits for the client's next PING: a reconnecting client usually arrives
	/// from a new UDP port, and firing immediately would send the IDR to the old address.
	pub fn request_reset(&self) {
		self.resume_pending.store(true, Ordering::Relaxed);
	}

	/// Ask the encode loop to change the bitrate or frame rate. `bitrate` is the rate
	/// controller's answer to the request's bitrate; `stream_kbps` the bitrate the stream runs
	/// at otherwise, in the client's unit. The answer comes once the loop has applied it, or
	/// never when the stream has stopped.
	pub fn change_rate(
		&self,
		request: rate::RateRequest,
		bitrate: Option<rate_control::ClientBitrate>,
		stream_kbps: u32,
	) -> tokio::sync::oneshot::Receiver<rate::RateResult> {
		let (reply, answer) = tokio::sync::oneshot::channel();
		if let Some(bitrate) = &bitrate {
			self.share_plan(&bitrate.plan);
		}
		let _ = self.rate_tx.send(rate::StreamChange::Rate {
			request,
			bitrate,
			stream_kbps,
			reply,
		});
		answer
	}

	/// What the rate controller starts from.
	pub fn rate_config(&self) -> rate_control::RateConfig {
		self.rate_config
	}

	/// Whether audio packets go out twice, for the audio sender.
	pub fn audio_repeats(&self) -> Arc<AtomicBool> {
		self.audio_repeats.clone()
	}

	/// The rate controller's plan: the FEC share and the audio repeats at once, the encoder's
	/// bitrate from its next frame on.
	pub fn apply_plan(&self, plan: &rate_control::RatePlan) {
		self.share_plan(plan);
		let _ = self.rate_tx.send(rate::StreamChange::Plan {
			encoder_bps: plan.encoder_bps,
		});
	}

	fn share_plan(&self, plan: &rate_control::RatePlan) {
		self.live.set_fec_percentage(plan.fec_percent);
		self.audio_repeats.store(plan.audio_repeats, Ordering::Relaxed);
	}

	/// Set the pace of the packets after lost frames.
	pub fn set_loss_pace(&self, pace: Option<u64>) {
		self.live.set_loss_pace(pace);
	}

	/// When each video datagram was sent.
	pub fn send_log(&self) -> &congestion::SendLog {
		&self.send_log
	}

	/// Frame counts of the pipeline's stages.
	pub fn counters(&self) -> &pipeline_rates::PipelineCounters {
		&self.live.counters
	}

	/// The gap after which keep-awake datagrams fill in, if they do.
	pub fn keep_awake(&self) -> Option<std::time::Duration> {
		*self.keep_awake.borrow()
	}

	/// Fill the video's gaps from now on, or no more (`None`).
	pub fn set_keep_awake(&self, gap: Option<std::time::Duration>) {
		self.keep_awake.send_replace(gap);
	}

	/// The times of the stream's pictures on the host.
	pub fn timing(&self) -> &host_timing::HostTiming {
		&self.live.timing
	}

	/// The client's display changed: HDR content that declares no metadata gets this display's.
	pub fn set_display_luminance(&self, display: Option<ferriscope::DisplayLuminance>) {
		let _ = self.rate_tx.send(rate::StreamChange::DisplayLuminance(display));
	}

	/// Encode frames of a new size and frame rate, from the first frame of that size on.
	pub fn reshape(&self, width: u32, height: u32, fps_millihz: u32) {
		let _ = self.rate_tx.send(rate::StreamChange::Reshape(rate::Shape {
			width,
			height,
			fps_millihz,
		}));
	}

	/// Send the frames somewhere else. A switch to a browser resets the stream (frame counters and
	/// a key frame) at once; a switch to GameStream waits for the client's PING, as a resume does.
	pub fn set_sink(&self, sink: VideoSink) {
		if matches!(sink, VideoSink::GameStream) {
			self.request_reset();
		}
		// Whoever takes the frames now is there.
		self.live.set_away(false);
		self.sink.send_replace(sink);
	}

	/// A guest's HDR mode and metadata, which change with the capture's.
	pub fn guest_hdr_mode(&self) -> Option<watch::Receiver<HdrModeState>> {
		self.guest_hdr_mode.clone()
	}

	/// Let the encoder rest while the client is away, or start it again with a key frame.
	pub fn set_away(&self, away: bool) {
		self.live.set_away(away);
	}
}

pub(crate) struct VideoStream {
	socket: Arc<UdpGsoSocket>,
	frames: FrameHub,
	gpu: GpuContext,
	hdr_metadata_tx: watch::Sender<HdrModeState>,
	stats_tx: StatsSender,
}

impl VideoStream {
	pub async fn new(
		config: VideoStreamConfig,
		address: String,
		frames: CompositorFrames,
		gpu: GpuContext,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		_stop: ShutdownManager<SessionShutdownReason>,
		stats_tx: StatsSender,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video stream.");

		let socket = UdpGsoSocket::new(&address, config.port).await?;

		tracing::debug!(
			"Listening for video messages on {}",
			socket
				.local_addr()
				.map_err(|e| tracing::warn!("Failed to get local address associated with video socket: {e}"))?
		);

		Ok(Self {
			socket: Arc::new(socket),
			frames: FrameHub::new(frames),
			gpu,
			hdr_metadata_tx,
			stats_tx,
		})
	}

	/// Start the owner's video: the port that reads every client's PINGs, and the owner's encoder
	/// and sender. The port starts guests' video later.
	pub fn start(
		self,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<(VideoStreamHandle, VideoPort), ()> {
		let Self {
			socket,
			frames,
			gpu,
			hdr_metadata_tx,
			stats_tx,
		} = self;

		// Apply QoS to UDP socket.
		if context.qos {
			let _ = socket.set_tos_v4(160);
		}

		// The port gives each client's PINGs to its sender.
		let routes = PingRoutes::new(Port::Video);
		spawn_video_port(socket.clone(), routes.clone(), stop.clone());

		let port = VideoPort {
			socket,
			routes,
			frames,
			gpu,
			config,
		};
		let handle = port.start_client(
			context,
			keys_rx,
			stop,
			ClientRole::Owner {
				hdr_metadata_tx,
				stats_tx,
			},
		)?;
		Ok((handle, port))
	}
}

/// What a client's video shares with the session's other clients: the port, the capture and the
/// GPU.
#[derive(Clone)]
pub(crate) struct VideoPort {
	socket: Arc<UdpGsoSocket>,
	routes: PingRoutes,
	frames: FrameHub,
	gpu: GpuContext,
	config: VideoStreamConfig,
}

/// Whose video a client's encoder makes.
pub(crate) enum ClientRole {
	/// The owner's: the HDR mode and the statistics of the session follow its stream.
	Owner {
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		stats_tx: StatsSender,
	},
	/// A guest's, beside the owner's, at the guest's own size: the capture, expected at
	/// `capture`, is scaled to it. `frames` replaces the session's capture: a second screen's.
	Guest {
		capture: (u32, u32),
		frames: Option<FrameHub>,
	},
}

impl VideoPort {
	/// Start a client's encoder and sender, on the session's capture. They wait for the start
	/// signal of the returned handle.
	pub fn start_client(
		&self,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		stop: ShutdownManager<SessionShutdownReason>,
		role: ClientRole,
	) -> Result<VideoStreamHandle, ()> {
		let config = self.config.clone();
		let socket = self.socket.clone();
		let owner = matches!(role, ClientRole::Owner { .. });
		let mut frames = self.frames.clone();
		let (hdr_metadata_tx, stats_tx, scale_from, guest_hdr_mode) = match role {
			ClientRole::Owner {
				hdr_metadata_tx,
				stats_tx,
			} => (hdr_metadata_tx, stats_tx, None, None),
			// A guest's HDR mode goes to the guest; its statistics are its own, and nothing reads
			// them yet.
			ClientRole::Guest { capture, frames: own } => {
				if let Some(own) = own {
					frames = own;
				}
				let (hdr_metadata_tx, hdr_metadata_rx) =
					watch::channel(HdrModeState::new(context.dynamic_range == VideoDynamicRange::Hdr));
				(
					hdr_metadata_tx,
					StatsSender::new(1),
					Some(capture),
					Some(hdr_metadata_rx),
				)
			},
		};

		// Room for a keyframe burst, which is several times the average frame,
		// unless configured otherwise.
		if config.send_buffer_size == 0 {
			socket.grow_send_buffer(keyframe_burst_bytes(context.bitrate, context.fps));
		} else {
			socket.set_send_buffer(config.send_buffer_size);
		}

		if context.jumbo_packets {
			socket.refuse_fragments();
		}
		if let Some(pace) = context.pace {
			tracing::info!(
				"Video packets leave at {} Mb/s, for the client's link.",
				pace / 1_000_000
			);
		}

		// Gate for pipeline + packet handler.
		let start = StartSignal::new();

		// IDR broadcast channel.
		let (idr_tx, _idr_rx) = broadcast::channel(1);

		// Reference frame invalidations and acknowledgements. Sized for a burst of loss reports
		// and the acknowledgements between two frames; the encode loop drains all pending each
		// iteration.
		let (reference_tx, _reference_rx) = broadcast::channel(64);

		// Stream-reset broadcast channel (client reconnect/resume).
		let (reset_tx, _reset_rx) = broadcast::channel(1);
		let resume_pending = Arc::new(AtomicBool::new(false));

		// Packet channel. Each queued batch holds its frame's in-flight slot, so the
		// channel never holds more than the in-flight limit.
		let (packet_tx, packet_rx) = mpsc::channel::<PacketBatch>(MAX_FRAMES_IN_FLIGHT);

		let (sink_tx, sink_rx) = watch::channel(VideoSink::GameStream);

		let (rate_tx, rate_rx) = mpsc::unbounded_channel();
		let send_log = Arc::new(congestion::SendLog::new());
		let (keep_awake, keep_awake_rx) = watch::channel(context.wifi_keep_awake);
		let fec_percent = match context.fec_choice {
			client_fec::FecChoice::Fixed(percent) => percent,
			client_fec::FecChoice::Host | client_fec::FecChoice::Auto => config.fec_percentage,
		};
		let live = Arc::new(LiveVideo::new(fec_percent));
		// PyroWave keeps its own share.
		let fec_auto =
			context.fec_choice == client_fec::FecChoice::Auto && context.video_format != VideoFormat::PyroWave;
		let rate_config = rate_control::RateConfig {
			budget: context.budget(fec_percent),
			fec: if fec_auto {
				rate_control::FecPolicy::Auto(fec_percent)
			} else {
				rate_control::FecPolicy::Fixed(fec_percent)
			},
			adaptive: config.adaptive_bitrate,
			audio_repeat_bps: context.audio_repeat_bps,
		};

		let address = self.routes.add(keys_rx.clone(), owner);

		// Spawn packet handler — gated behind start.
		spawn_handle_video_packets(
			packet_rx,
			socket,
			address,
			start.waiter(),
			reset_tx.clone(),
			resume_pending.clone(),
			stop.clone(),
			sink_rx.clone(),
			send_log.clone(),
			live.clone(),
			context.encrypt_video,
			keep_awake_rx,
			// PyroWave has a pace of its own.
			pacing::Pacer::new(context.pace, context.video_format != VideoFormat::PyroWave),
		);

		// Spawn pipeline thread — gated behind start.
		VideoPipeline::new(
			frames,
			self.gpu.clone(),
			config,
			context,
			live.clone(),
			keys_rx,
			packet_tx,
			idr_tx.clone(),
			idr_tx.subscribe(),
			reference_tx.subscribe(),
			reset_tx.subscribe(),
			stop.clone(),
			hdr_metadata_tx,
			start.waiter(),
			stats_tx,
			sink_rx,
			rate_rx,
			scale_from,
		)
		.map_err(|()| tracing::error!("Failed to create video pipeline"))?;

		Ok(VideoStreamHandle {
			start,
			idr_tx,
			reference_tx,
			resume_pending,
			sink: Arc::new(sink_tx),
			rate_tx,
			send_log,
			live,
			keep_awake,
			rate_config,
			audio_repeats: Default::default(),
			http_bitrate: http_bitrate::HttpBitrate::new(),
			guest_hdr_mode,
		})
	}
}

/// Read the PINGs on the video port and give each to its client's sender.
fn spawn_video_port(socket: Arc<UdpGsoSocket>, routes: PingRoutes, stop: ShutdownManager<SessionShutdownReason>) {
	tokio::spawn(async move {
		let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::VideoPacketHandlerStopped);
		// The session finishes stopping once the port's socket is closed, so the next one can bind it.
		let _delay_stop = stop.delay_shutdown_token();
		let mut buf = [0; 1024];
		while !stop.is_shutdown_triggered() {
			let (len, address) = match stop.wrap_cancel(socket.recv_from(&mut buf)).await {
				Ok(Ok(message)) => message,
				Ok(Err(e)) => {
					tracing::warn!("Failed to receive message: {e}");
					break;
				},
				Err(_) => break,
			};
			match routes.route(&buf[..len], address) {
				Routed::Client => {},
				// A client from an earlier connection, which still pings: its stream ended.
				Routed::Stale => tracing::trace!("Ignoring a video PING for another client from {address}."),
				Routed::Unknown => tracing::warn!("Received unknown message on video stream of length {len}."),
			}
		}
		tracing::debug!("Video port stopped.");
	});
}

/// Result of sending a video frame's shards to the client.
enum SendOutcome {
	/// All shards were sent; carries the number of GSO chunks that fell back to per-shard sends.
	Sent(u32),
	/// A resume PING incremented `reset_epoch` mid-frame; remaining stale shards were aborted.
	Reset,
	/// The client's PING route was closed.
	Closed,
	/// Session shutdown was triggered.
	Shutdown,
}

/// Apply an incoming video PING: update `client_address` and, if a resume is pending,
/// increment `reset_epoch` and broadcast the reset. Returns `true` when a reset fired.
fn apply_ping(
	ping_address: std::net::SocketAddr,
	client_address: &mut Option<std::net::SocketAddr>,
	resume_pending: &AtomicBool,
	reset_epoch: &mut u32,
	reset_tx: &broadcast::Sender<u32>,
) -> bool {
	tracing::trace!("Received video stream PING message from {ping_address}.");
	*client_address = Some(ping_address);

	// Fire a resume's reset now that frames reach the client's current address.
	if resume_pending.swap(false, Ordering::Relaxed) {
		tracing::info!("Resumed client address is {ping_address}, resetting video stream.");
		*reset_epoch += 1;
		let _ = reset_tx.send(*reset_epoch);
		return true;
	}
	false
}

/// Minimal send surface for `send_video_shards`, implemented by `UdpGsoSocket` in production
/// and by a controlled sink in unit tests.
trait ShardSink {
	fn send_batch(
		&self,
		batch: &shard_batch::ShardBatch,
		addr: std::net::SocketAddr,
	) -> impl std::future::Future<Output = u32> + Send {
		self.send_part(batch.as_bytes(), batch.shard_size(), addr)
	}

	fn send_part(
		&self,
		bytes: &[u8],
		shard_size: usize,
		addr: std::net::SocketAddr,
	) -> impl std::future::Future<Output = u32> + Send;
}

impl ShardSink for UdpGsoSocket {
	fn send_batch(
		&self,
		batch: &shard_batch::ShardBatch,
		addr: std::net::SocketAddr,
	) -> impl std::future::Future<Output = u32> + Send {
		UdpGsoSocket::send_batch(self, batch, addr)
	}

	fn send_part(
		&self,
		bytes: &[u8],
		shard_size: usize,
		addr: std::net::SocketAddr,
	) -> impl std::future::Future<Output = u32> + Send {
		UdpGsoSocket::send_part(self, bytes, shard_size, addr)
	}
}

/// Outcome of driving one interruptible step (pacer wait or socket send) to completion.
enum StepOutcome<T> {
	Done(T),
	Reset,
	Closed,
	Shutdown,
}

/// Drive `fut` to completion while servicing shutdown and incoming PINGs.
///
/// Pins `fut` so an ordinary (non-resume) PING updates `client_address` for the next
/// batch without dropping or restarting `fut` (preventing double pacing reservations
/// or replaying a partially sent group). A resume PING drops `fut` immediately so the
/// unsent remainder is abandoned.
async fn await_interruptible<T>(
	fut: impl std::future::Future<Output = T>,
	client_address: &mut Option<std::net::SocketAddr>,
	address: &mut ClientAddress,
	resume_pending: &AtomicBool,
	reset_epoch: &mut u32,
	reset_tx: &broadcast::Sender<u32>,
	stop_session_manager: &ShutdownManager<SessionShutdownReason>,
) -> StepOutcome<T> {
	tokio::pin!(fut);
	loop {
		tokio::select! {
			biased;
			_ = stop_session_manager.wait_shutdown_triggered() => return StepOutcome::Shutdown,
			ping = address.next_ping() => {
				let Some(ping_address) = ping else {
					return StepOutcome::Closed;
				};
				if apply_ping(ping_address, client_address, resume_pending, reset_epoch, reset_tx) {
					return StepOutcome::Reset;
				}
			},
			value = &mut fut => return StepOutcome::Done(value),
		}
	}
}

/// Send `shards` to the current `client_address`, pacing groups when active while staying
/// interruptible by shutdown and incoming PINGs (including resume epoch resets) during both
/// pacing waits and socket sends.
///
/// The destination address and pace choice stay fixed for the current frame: an ordinary
/// (non-resume) PING updates `client_address` for the next batch without splitting the current
/// frame across endpoints or restarting an in-flight send. Only a resume reset aborts the
/// unsent remainder mid-frame.
#[allow(clippy::too_many_arguments)]
async fn send_video_shards<S: ShardSink>(
	shards: &shard_batch::ShardBatch,
	socket: &S,
	client_address: &mut Option<std::net::SocketAddr>,
	address: &mut ClientAddress,
	resume_pending: &AtomicBool,
	reset_epoch: &mut u32,
	reset_tx: &broadcast::Sender<u32>,
	stop_session_manager: &ShutdownManager<SessionShutdownReason>,
	send_log: &congestion::SendLog,
	live: &LiveVideo,
	encrypted: bool,
	pacer: &mut pacing::Pacer,
) -> SendOutcome {
	let Some(addr) = *client_address else {
		return SendOutcome::Sent(0);
	};
	if shards.shard_count() == 0 {
		return SendOutcome::Sent(0);
	}

	let shard_size = shards.shard_size();
	let record = |bytes: &[u8]| {
		let now = std::time::Instant::now();
		for shard in bytes.chunks(shard_size) {
			if let Some(id) = congestion::SendLog::packet_id(shard, encrypted) {
				send_log.record(id, shard.len(), now);
			}
		}
	};

	let bytes = shards.as_bytes();
	let Some(group_shards) = pacer.group(shard_size, live.loss_pace()) else {
		record(bytes);
		return match await_interruptible(
			socket.send_batch(shards, addr),
			client_address,
			address,
			resume_pending,
			reset_epoch,
			reset_tx,
			stop_session_manager,
		)
		.await
		{
			StepOutcome::Done(failed) => SendOutcome::Sent(failed),
			StepOutcome::Reset => {
				pacer.reset();
				SendOutcome::Reset
			},
			StepOutcome::Closed => SendOutcome::Closed,
			StepOutcome::Shutdown => SendOutcome::Shutdown,
		};
	};

	let mut failed_chunks = 0;
	for group in bytes.chunks(group_shards * shard_size) {
		match await_interruptible(
			pacer.wait(group.len() / shard_size, shard_size),
			client_address,
			address,
			resume_pending,
			reset_epoch,
			reset_tx,
			stop_session_manager,
		)
		.await
		{
			StepOutcome::Done(()) => {},
			StepOutcome::Reset => {
				pacer.reset();
				return SendOutcome::Reset;
			},
			StepOutcome::Closed => return SendOutcome::Closed,
			StepOutcome::Shutdown => return SendOutcome::Shutdown,
		}

		record(group);
		match await_interruptible(
			socket.send_part(group, shard_size, addr),
			client_address,
			address,
			resume_pending,
			reset_epoch,
			reset_tx,
			stop_session_manager,
		)
		.await
		{
			StepOutcome::Done(failed) => failed_chunks += failed,
			StepOutcome::Reset => {
				pacer.reset();
				return SendOutcome::Reset;
			},
			StepOutcome::Closed => return SendOutcome::Closed,
			StepOutcome::Shutdown => return SendOutcome::Shutdown,
		}
	}

	SendOutcome::Sent(failed_chunks)
}

#[allow(clippy::too_many_arguments)]
fn spawn_handle_video_packets(
	mut packet_rx: mpsc::Receiver<PacketBatch>,
	socket: Arc<UdpGsoSocket>,
	mut address: ClientAddress,
	mut start: StartWaiter,
	reset_tx: broadcast::Sender<u32>,
	resume_pending: Arc<AtomicBool>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	mut sink: watch::Receiver<VideoSink>,
	send_log: Arc<congestion::SendLog>,
	live: Arc<LiveVideo>,
	encrypted: bool,
	mut keep_awake: watch::Receiver<Option<std::time::Duration>>,
	mut pacer: pacing::Pacer,
) {
	tokio::spawn(async move {
		if !start.wait(&stop_session_manager).await {
			return;
		}

		// A PING may have come before the start.
		let mut client_address = address.current();
		// Epoch of the last reset fired; batches packetized before it carry old counters.
		let mut reset_epoch = 0u32;
		// Rate-limits the GSO-fallback warning.
		let mut last_send_warn: Option<std::time::Instant> = None;

		// Trigger session shutdown if we exit unexpectedly.
		let _stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::VideoPacketHandlerStopped);
		let _delay_stop = stop_session_manager.delay_shutdown_token();

		let mut sink_open = true;
		// When the last datagram went to the client, for the keep-awake datagrams.
		let mut last_send = tokio::time::Instant::now();
		if let Some(gap) = *keep_awake.borrow() {
			tracing::info!(
				"Filling video gaps of {} ms with keep-awake datagrams.",
				gap.as_millis()
			);
		}
		while !stop_session_manager.is_shutdown_triggered() {
			let fill = keep_awake
				.borrow()
				.filter(|_| client_address.is_some() && matches!(*sink.borrow(), VideoSink::GameStream));
			tokio::select! {
				_ = tokio::time::sleep_until(last_send + fill.unwrap_or_default()), if fill.is_some() => {
					if let Some(addr) = client_address {
						socket.try_send_to(&keep_awake::DATAGRAM, addr);
					}
					last_send = tokio::time::Instant::now();
				},
				// A change of the gap: the next turn waits for it.
				Ok(()) = keep_awake.changed() => {},
				changed = sink.changed(), if sink_open => {
					if changed.is_err() {
						sink_open = false;
						continue;
					}
					// A browser has no PING to wait for: reset the stream now, so its first
					// frame is a key frame.
					if matches!(*sink.borrow_and_update(), VideoSink::Browser(_)) {
						reset_epoch += 1;
						pacer.reset();
						let _ = reset_tx.send(reset_epoch);
					}
				},
				batch = stop_session_manager.wrap_cancel(packet_rx.recv()) => {
					match batch {
						Ok(Some(batch)) => {
							// Taking the batch frees its frame's in-flight slot, so a slow
							// send doesn't hold back encoding; a stall still fills the
							// slots with the batches queued behind it.
							let (epoch, payload, encoded) = batch.into_parts();
							// Frames from before a reset would reach the new client with old
							// frame numbers, making it drop the reset frames as stale.
							if epoch < reset_epoch {
								continue;
							}
							let shards = match payload {
								BatchPayload::Shards(shards) => shards,
								BatchPayload::Encoded(frame) => {
									let browser = match &*sink.borrow() {
										VideoSink::Browser(browser) => browser.clone(),
										VideoSink::GameStream => continue,
									};
									// Waiting here is the backpressure: the batches queue behind
									// this one and the pipeline drops new captures.
									match stop_session_manager.wrap_cancel(browser.send(frame)).await {
										Ok(_) => continue,
										Err(_) => break,
									}
								},
							};
							if !matches!(*sink.borrow(), VideoSink::GameStream) {
								continue;
							}
							if client_address.is_some() {
								if shards.shard_count() == 0 {
									continue;
								}

								// The send time of each datagram, for the client's arrival reports.
								// Taken before the send, so a full socket buffer counts as a queue.
								let now = std::time::Instant::now();
								let outcome = send_video_shards(
									&shards,
									socket.as_ref(),
									&mut client_address,
									&mut address,
									&resume_pending,
									&mut reset_epoch,
									&reset_tx,
									&stop_session_manager,
									&send_log,
									&live,
									encrypted,
									&mut pacer,
								)
								.await;
								last_send = tokio::time::Instant::now();
								match outcome {
									SendOutcome::Sent(failed_chunks) => {
										if let Some(encoded) = encoded {
											live.timing.sent(encoded, now, last_send.into_std());
										}
										if failed_chunks > 0
											&& last_send_warn
												.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1))
										{
											tracing::warn!(
												"GSO send failed for {failed_chunks} chunk(s), sent per-shard instead"
											);
											last_send_warn = Some(std::time::Instant::now());
										}
									},
									SendOutcome::Reset => {},
									SendOutcome::Closed | SendOutcome::Shutdown => break,
								}
							}
						},
						Ok(None) => {
							tracing::debug!("Video packet channel closed.");
							break;
						},
						Err(_) => break,
					}
				},

				ping = address.next_ping() => {
					let Some(ping_address) = ping else {
						break;
					};
					if apply_ping(ping_address, &mut client_address, &resume_pending, &mut reset_epoch, &reset_tx) {
						pacer.reset();
					}
				},
			}
		}

		tracing::debug!("Video packet stream stopped.");
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	fn test_keys() -> SessionKeysReceiver {
		watch::channel(crate::session::SessionKeyData::new(vec![0; 16], 1)).1
	}

	#[tokio::test]
	async fn shutdown_before_start_releases_packet_handler() {
		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(1);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		spawn_handle_video_packets(
			packet_rx,
			Arc::new(socket),
			PingRoutes::new(Port::Video).add(test_keys(), true),
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
			Arc::new(congestion::SendLog::new()),
			Default::default(),
			false,
			watch::channel(None).1,
			pacing::Pacer::new(None, true),
		);

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(1), packet_tx.closed())
			.await
			.expect("packet handler kept its socket after shutdown");
	}

	#[tokio::test]
	async fn stalled_sender_fills_in_flight_slots() {
		use std::sync::atomic::AtomicUsize;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		// Until started, the sender doesn't drain the channel, like a stalled socket.
		spawn_handle_video_packets(
			packet_rx,
			Arc::new(socket),
			PingRoutes::new(Port::Video).add(test_keys(), true),
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
			Arc::new(congestion::SendLog::new()),
			Default::default(),
			false,
			watch::channel(None).1,
			pacing::Pacer::new(None, true),
		);

		let in_flight = Arc::new(AtomicUsize::new(0));
		for _ in 0..MAX_FRAMES_IN_FLIGHT {
			packet_tx.try_send(PacketBatch::holding_slot(&in_flight)).unwrap();
		}
		// Queued frames keep their slots, so the encoding thread's gate closes and
		// it drops captures instead of the queue growing.
		assert_eq!(in_flight.load(Ordering::Relaxed), MAX_FRAMES_IN_FLIGHT);
		assert_eq!(packet_tx.capacity(), 0);

		// Once the sender drains the queue, the slots free up.
		start.trigger();
		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			while in_flight.load(Ordering::Relaxed) > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("sender kept in-flight slots after taking their batches");
	}

	#[test]
	fn video_bitrate_leaves_room_for_fec_audio_and_overhead() {
		// Sunshine's numbers for 20 Mb/s, 20% FEC and high-quality stereo.
		assert_eq!(video_bitrate_within(20_000_000, 20, 512_000), 14_988_000);
		// At a low bitrate the caps keep most of it for video.
		assert_eq!(video_bitrate_within(1_000_000, 20, 512_000), 576_000);
		// FEC over 80% isn't taken off.
		assert_eq!(video_bitrate_within(20_000_000, 90, 512_000), 18_988_000);
		// The largest bitrate a client can ask for doesn't overflow.
		let largest = u32::MAX as usize;
		assert!(video_bitrate_within(largest, 0, 0) < largest);
	}

	fn config(max_packet_size: usize) -> VideoStreamConfig {
		VideoStreamConfig {
			max_packet_size,
			..Default::default()
		}
	}

	#[test]
	fn rejects_out_of_range_packet_sizes() {
		assert!(!VideoStreamConfig::valid_packet_size(0));
		assert!(!VideoStreamConfig::valid_packet_size(16));
		assert!(!VideoStreamConfig::valid_packet_size(MIN_PACKET_SIZE - 1));
		assert!(VideoStreamConfig::valid_packet_size(MIN_PACKET_SIZE));
		assert!(VideoStreamConfig::valid_packet_size(1392));
		assert!(VideoStreamConfig::valid_packet_size(MAX_PACKET_SIZE));
		assert!(!VideoStreamConfig::valid_packet_size(MAX_PACKET_SIZE + 1));
		assert!(!VideoStreamConfig::valid_packet_size(usize::MAX));
	}

	#[test]
	fn larger_client_request_is_capped() {
		assert_eq!(config(1200).clamp_packet_size(1392), 1200);
	}

	const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

	fn labelled_shards(frame_id: u32, shard_count: usize, shard_size: usize) -> shard_batch::ShardBatch {
		let mut batch = shard_batch::ShardBatch::new(shard_count, shard_size);
		let mut block = batch.block_mut(0, shard_count, 0);
		for i in 0..shard_count {
			let shard = block.shard_mut(i);
			shard[0..4].copy_from_slice(&frame_id.to_be_bytes());
			shard[4..8].copy_from_slice(&(i as u32).to_be_bytes());
		}
		batch
	}

	fn decode_label(shard: &[u8]) -> (u32, u32) {
		let frame_id = u32::from_be_bytes(shard[0..4].try_into().unwrap());
		let seq = u32::from_be_bytes(shard[4..8].try_into().unwrap());
		(frame_id, seq)
	}

	struct HoldGate {
		call_number: usize,
		prefix_shards: usize,
		entered_tx: Option<tokio::sync::oneshot::Sender<()>>,
		release_rx: Option<tokio::sync::oneshot::Receiver<()>>,
	}

	struct SinkState {
		sent: Vec<(std::net::SocketAddr, u32, u32)>,
		send_calls: usize,
		hold: Option<HoldGate>,
		notify_after: Option<(usize, tokio::sync::oneshot::Sender<()>)>,
	}

	#[derive(Clone)]
	struct ControlledSink {
		state: Arc<std::sync::Mutex<SinkState>>,
	}

	impl ControlledSink {
		fn new() -> Self {
			Self {
				state: Arc::new(std::sync::Mutex::new(SinkState {
					sent: Vec::new(),
					send_calls: 0,
					hold: None,
					notify_after: None,
				})),
			}
		}

		/// Hold the Nth `send_part` call (1-indexed) pending before committing its shards.
		/// Returns `(entered_rx, release_tx)` so the test can deterministically observe entry
		/// and control when writability is released.
		fn hold_on_call(
			&self,
			call_number: usize,
		) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
			self.hold_on_call_after_prefix(call_number, 0)
		}

		/// Hold the Nth `send_part` call (1-indexed) pending after committing `prefix_shards`
		/// shards (modeling GSO chunks already written before hitting socket `WRITABLE` backpressure).
		fn hold_on_call_after_prefix(
			&self,
			call_number: usize,
			prefix_shards: usize,
		) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
			let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
			let (release_tx, release_rx) = tokio::sync::oneshot::channel();
			let mut state = self.state.lock().unwrap();
			state.hold = Some(HoldGate {
				call_number,
				prefix_shards,
				entered_tx: Some(entered_tx),
				release_rx: Some(release_rx),
			});
			(entered_rx, release_tx)
		}

		/// Notify once the Nth `send_part` call (1-indexed) has committed its shards.
		fn notify_after_call(&self, call_number: usize) -> tokio::sync::oneshot::Receiver<()> {
			let (tx, rx) = tokio::sync::oneshot::channel();
			self.state.lock().unwrap().notify_after = Some((call_number, tx));
			rx
		}

		fn send_calls(&self) -> usize {
			self.state.lock().unwrap().send_calls
		}

		fn sent_to(&self, addr: std::net::SocketAddr) -> Vec<(u32, u32)> {
			self.state
				.lock()
				.unwrap()
				.sent
				.iter()
				.filter(|(a, _, _)| *a == addr)
				.map(|(_, frame_id, seq)| (*frame_id, *seq))
				.collect()
		}
	}

	impl ShardSink for ControlledSink {
		fn send_part(
			&self,
			bytes: &[u8],
			shard_size: usize,
			addr: std::net::SocketAddr,
		) -> impl std::future::Future<Output = u32> + Send {
			let mut labels: Vec<(u32, u32)> = bytes.chunks(shard_size).map(decode_label).collect();
			let state = self.state.clone();
			async move {
				let (call_num, release_rx, suffix) = {
					let mut s = state.lock().unwrap();
					s.send_calls += 1;
					let call_num = s.send_calls;
					let held = match s.hold.as_mut() {
						Some(gate) if gate.call_number == call_num => {
							Some((gate.prefix_shards, gate.entered_tx.take(), gate.release_rx.take()))
						},
						_ => None,
					};
					match held {
						Some((prefix_shards, entered_tx, release_rx)) => {
							let prefix_len = prefix_shards.min(labels.len());
							let suffix = labels.split_off(prefix_len);
							for (frame_id, seq) in labels {
								s.sent.push((addr, frame_id, seq));
							}
							if let Some(tx) = entered_tx {
								let _ = tx.send(());
							}
							(call_num, release_rx, suffix)
						},
						None => (call_num, None, labels),
					}
				};

				if let Some(rx) = release_rx {
					let _ = rx.await;
				}

				let mut s = state.lock().unwrap();
				for (frame_id, seq) in suffix {
					s.sent.push((addr, frame_id, seq));
				}
				if let Some((target, _)) = &s.notify_after
					&& *target == call_num
					&& let Some((_, tx)) = s.notify_after.take()
				{
					let _ = tx.send(());
				}
				0
			}
		}
	}

	fn test_addr(port: u16) -> std::net::SocketAddr {
		std::net::SocketAddr::from(([127, 0, 0, 1], port))
	}

	#[tokio::test]
	async fn resume_ping_interrupts_paced_send_and_delivers_new_epoch_frame() {
		let sink = ControlledSink::new();
		let addr_a = test_addr(41001);
		let addr_b = test_addr(41002);

		let routes = PingRoutes::new(Port::Video);
		let mut address = routes.add(test_keys(), true);
		let mut client_address = Some(addr_a);

		let (reset_tx, mut reset_rx) = broadcast::channel(4);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let stop = ShutdownManager::new();
		let send_log = congestion::SendLog::new();
		let live = LiveVideo::default();
		// 10 Mbps loss pace -> group_shards = 1, ~1.18 ms per shard, plenty of time to interrupt.
		live.set_loss_pace(Some(10_000_000));
		let mut pacer = pacing::Pacer::new(None, true);

		let stale_frame = labelled_shards(1, 64, 1408);
		let fresh_frame = labelled_shards(2, 12, 1408);
		let mut reset_epoch = 0u32;

		let after_prefix = sink.notify_after_call(3);
		let routes_bg = routes.clone();
		let resume_bg = resume_pending.clone();
		let inject = tokio::spawn(async move {
			after_prefix.await.unwrap();
			resume_bg.store(true, Ordering::Relaxed);
			assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
		});

		let outcome = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&stale_frame,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("resume PING should interrupt paced send without deadlocking");
		inject.await.unwrap();

		assert!(matches!(outcome, SendOutcome::Reset));
		assert_eq!(reset_epoch, 1);
		assert_eq!(reset_rx.try_recv(), Ok(1));
		assert!(reset_rx.try_recv().is_err(), "expected exactly one reset broadcast");
		assert_eq!(client_address, Some(addr_b));

		let on_a = sink.sent_to(addr_a);
		assert!(
			on_a.len() >= 3 && on_a.len() < stale_frame.shard_count(),
			"expected a strict non-empty prefix on old route, got {}/{}",
			on_a.len(),
			stale_frame.shard_count()
		);
		let expected_prefix: Vec<(u32, u32)> = (0..on_a.len() as u32).map(|seq| (1, seq)).collect();
		assert_eq!(
			on_a, expected_prefix,
			"old route should receive only a contiguous prefix"
		);
		assert!(
			sink.sent_to(addr_b).is_empty(),
			"resumed route must receive zero stale shards"
		);

		// First new-epoch frame should be delivered completely to the resumed route.
		live.set_loss_pace(None);
		let fresh_outcome = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&fresh_frame,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("new-epoch frame should complete without deadlocking");
		assert!(matches!(fresh_outcome, SendOutcome::Sent(0)));
		assert_eq!(
			sink.sent_to(addr_a),
			expected_prefix,
			"old route must receive no new-epoch shards"
		);
		let expected_fresh: Vec<(u32, u32)> = (0..fresh_frame.shard_count() as u32).map(|seq| (2, seq)).collect();
		assert_eq!(sink.sent_to(addr_b), expected_fresh);
	}

	#[tokio::test]
	async fn pending_socket_send_services_ordinary_ping_without_replay_and_aborts_on_resume() {
		let addr_a = test_addr(41011);
		let addr_b = test_addr(41012);

		// Part 1: ordinary PING while send_part is held pending keeps the same send future pinned
		// (no replay) and completes frame 1 to addr_a.
		{
			let sink = ControlledSink::new();
			let routes = PingRoutes::new(Port::Video);
			let mut address = routes.add(test_keys(), true);
			let mut client_address = Some(addr_a);
			let (reset_tx, mut reset_rx) = broadcast::channel(4);
			let resume_pending = Arc::new(AtomicBool::new(false));
			let stop = ShutdownManager::new();
			let send_log = congestion::SendLog::new();
			let live = LiveVideo::default();
			live.set_loss_pace(Some(225_000_000)); // group_shards = 4
			let mut pacer = pacing::Pacer::new(None, true);
			let frame = labelled_shards(1, 8, 1408);
			let mut reset_epoch = 0u32;

			let (entered_rx, release_tx) = sink.hold_on_call(2);
			let sink_bg = sink.clone();
			let routes_bg = routes.clone();
			let driver = tokio::spawn(async move {
				entered_rx.await.unwrap();
				assert_eq!(sink_bg.send_calls(), 2);
				assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
				// Yield so the select! loop processes the ordinary PING while call #2 stays pending.
				for _ in 0..8 {
					tokio::task::yield_now().await;
				}
				assert_eq!(
					sink_bg.send_calls(),
					2,
					"pinned send_part future must not be restarted/replayed on ordinary PING"
				);
				release_tx.send(()).unwrap();
			});

			let outcome = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&frame,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("ordinary PING during pending send should complete once released");
			driver.await.unwrap();

			assert!(matches!(outcome, SendOutcome::Sent(0)));
			assert_eq!(reset_epoch, 0);
			assert!(reset_rx.try_recv().is_err());
			assert_eq!(client_address, Some(addr_b));
			let expected: Vec<(u32, u32)> = (0..8).map(|seq| (1, seq)).collect();
			assert_eq!(sink.sent_to(addr_a), expected);
			assert!(sink.sent_to(addr_b).is_empty());
		}

		// Part 2: resume PING while send_part is held pending observes the reset BEFORE
		// releasing writability and abandons the unsent remainder.
		{
			let sink = ControlledSink::new();
			let routes = PingRoutes::new(Port::Video);
			let mut address = routes.add(test_keys(), true);
			let mut client_address = Some(addr_a);
			let (reset_tx, mut reset_rx) = broadcast::channel(4);
			let resume_pending = Arc::new(AtomicBool::new(false));
			let stop = ShutdownManager::new();
			let send_log = congestion::SendLog::new();
			let live = LiveVideo::default();
			live.set_loss_pace(Some(225_000_000)); // group_shards = 4
			let mut pacer = pacing::Pacer::new(None, true);
			let frame = labelled_shards(1, 16, 1408);
			let mut reset_epoch = 0u32;

			let (entered_rx, release_tx) = sink.hold_on_call(2);
			let routes_bg = routes.clone();
			let resume_bg = resume_pending.clone();
			let inject = tokio::spawn(async move {
				entered_rx.await.unwrap();
				resume_bg.store(true, Ordering::Relaxed);
				assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
			});

			let outcome = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&frame,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("resume PING must interrupt a pending socket send before writability is released");
			inject.await.unwrap();

			assert!(matches!(outcome, SendOutcome::Reset));
			assert_eq!(reset_epoch, 1);
			assert_eq!(reset_rx.try_recv(), Ok(1));
			assert!(reset_rx.try_recv().is_err());
			assert_eq!(client_address, Some(addr_b));

			// Releasing writability now fails because the pending send future was already dropped.
			assert!(
				release_tx.send(()).is_err(),
				"pending send future should have been dropped on resume reset"
			);
			let expected_prefix: Vec<(u32, u32)> = (0..4).map(|seq| (1, seq)).collect();
			assert_eq!(sink.sent_to(addr_a), expected_prefix);
			assert!(sink.sent_to(addr_b).is_empty());
		}
	}

	#[tokio::test]
	async fn ordinary_ping_keeps_current_frame_on_old_route_and_sends_next_frame_to_new_route() {
		let sink = ControlledSink::new();
		let addr_a = test_addr(41021);
		let addr_b = test_addr(41022);

		let routes = PingRoutes::new(Port::Video);
		let mut address = routes.add(test_keys(), true);
		let mut client_address = Some(addr_a);

		let (reset_tx, mut reset_rx) = broadcast::channel(4);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let stop = ShutdownManager::new();
		let send_log = congestion::SendLog::new();
		let live = LiveVideo::default();
		live.set_loss_pace(Some(225_000_000)); // group_shards = 4
		let mut pacer = pacing::Pacer::new(None, true);

		let frame_1 = labelled_shards(1, 16, 1408);
		let frame_2 = labelled_shards(2, 16, 1408);
		let mut reset_epoch = 0u32;

		let (entered_rx, release_tx) = sink.hold_on_call(2);
		let routes_bg = routes.clone();
		let inject = tokio::spawn(async move {
			entered_rx.await.unwrap();
			assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
			release_tx.send(()).unwrap();
		});

		let outcome_1 = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&frame_1,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("frame 1 should complete without deadlocking");
		inject.await.unwrap();

		assert!(matches!(outcome_1, SendOutcome::Sent(0)));
		assert_eq!(reset_epoch, 0);
		assert!(reset_rx.try_recv().is_err());
		assert_eq!(client_address, Some(addr_b));

		let outcome_2 = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&frame_2,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("frame 2 should complete without deadlocking");
		assert!(matches!(outcome_2, SendOutcome::Sent(0)));

		let expected_frame_1: Vec<(u32, u32)> = (0..16).map(|seq| (1, seq)).collect();
		let expected_frame_2: Vec<(u32, u32)> = (0..16).map(|seq| (2, seq)).collect();
		assert_eq!(sink.sent_to(addr_a), expected_frame_1);
		assert_eq!(sink.sent_to(addr_b), expected_frame_2);
	}

	#[tokio::test]
	async fn loss_pace_lift_without_reset_delivers_frame_completely_once() {
		let sink = ControlledSink::new();
		let addr_a = test_addr(41031);

		let routes = PingRoutes::new(Port::Video);
		let mut address = routes.add(test_keys(), true);
		let mut client_address = Some(addr_a);

		let (reset_tx, mut reset_rx) = broadcast::channel(4);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let stop = ShutdownManager::new();
		let send_log = congestion::SendLog::new();
		let live = Arc::new(LiveVideo::default());
		live.set_loss_pace(Some(225_000_000)); // group_shards = 4
		let mut pacer = pacing::Pacer::new(None, true);

		let frame_1 = labelled_shards(1, 16, 1408);
		let frame_2 = labelled_shards(2, 16, 1408);
		let mut reset_epoch = 0u32;

		let (entered_rx, release_tx) = sink.hold_on_call(2);
		let live_bg = live.clone();
		let lift = tokio::spawn(async move {
			entered_rx.await.unwrap();
			live_bg.set_loss_pace(None);
			release_tx.send(()).unwrap();
		});

		let outcome_1 = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&frame_1,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("frame 1 should complete after pace lift without deadlocking");
		lift.await.unwrap();

		assert!(matches!(outcome_1, SendOutcome::Sent(0)));
		assert_eq!(reset_epoch, 0);
		assert!(reset_rx.try_recv().is_err());

		let expected_frame_1: Vec<(u32, u32)> = (0..16).map(|seq| (1, seq)).collect();
		assert_eq!(sink.sent_to(addr_a), expected_frame_1);

		// Next frame picks up the lifted pace and sends unpaced in a single send_part call.
		let calls_before = sink.send_calls();
		let outcome_2 = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&frame_2,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("frame 2 should complete unpaced without deadlocking");
		assert!(matches!(outcome_2, SendOutcome::Sent(0)));
		assert_eq!(sink.send_calls(), calls_before + 1);
		let mut expected_all = expected_frame_1;
		expected_all.extend((0..16).map(|seq| (2, seq)));
		assert_eq!(sink.sent_to(addr_a), expected_all);
	}

	#[tokio::test]
	async fn shutdown_cancels_pending_paced_send_before_writability() {
		let sink = ControlledSink::new();
		let addr_a = test_addr(41041);

		let routes = PingRoutes::new(Port::Video);
		let mut address = routes.add(test_keys(), true);
		let mut client_address = Some(addr_a);

		let (reset_tx, _) = broadcast::channel(4);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let stop = ShutdownManager::new();
		let send_log = congestion::SendLog::new();
		let live = LiveVideo::default();
		live.set_loss_pace(Some(225_000_000)); // group_shards = 4
		let mut pacer = pacing::Pacer::new(None, true);

		let frame = labelled_shards(1, 16, 1408);
		let mut reset_epoch = 0u32;

		let (entered_rx, release_tx) = sink.hold_on_call(2);
		let stop_bg = stop.clone();
		let trigger = tokio::spawn(async move {
			entered_rx.await.unwrap();
			stop_bg
				.trigger_shutdown(SessionShutdownReason::ManagerShutdown)
				.unwrap();
		});

		let outcome = tokio::time::timeout(
			TEST_TIMEOUT,
			send_video_shards(
				&frame,
				&sink,
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
				&send_log,
				&live,
				false,
				&mut pacer,
			),
		)
		.await
		.expect("shutdown must cancel pending paced send before writability is released");
		trigger.await.unwrap();

		assert!(matches!(outcome, SendOutcome::Shutdown));
		assert!(
			release_tx.send(()).is_err(),
			"pending send future should have been dropped on shutdown"
		);
		let expected_prefix: Vec<(u32, u32)> = (0..4).map(|seq| (1, seq)).collect();
		assert_eq!(sink.sent_to(addr_a), expected_prefix);
	}

	#[tokio::test]
	async fn await_interruptible_updates_client_address_immediately_on_ordinary_ping() {
		let addr_a = test_addr(41051);
		let addr_b = test_addr(41052);

		let routes = PingRoutes::new(Port::Video);
		let mut address = routes.add(test_keys(), true);
		let mut client_address = Some(addr_a);
		let (reset_tx, mut reset_rx) = broadcast::channel(4);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let stop = ShutdownManager::new();
		let mut reset_epoch = 0u32;

		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		{
			let fut = await_interruptible(
				std::future::pending::<()>(),
				&mut client_address,
				&mut address,
				&resume_pending,
				&mut reset_epoch,
				&reset_tx,
				&stop,
			);
			tokio::pin!(fut);

			assert!(matches!(fut.as_mut().poll(&mut cx), std::task::Poll::Pending));
			assert_eq!(routes.route(b"PING", addr_b), Routed::Client);
			assert!(matches!(fut.as_mut().poll(&mut cx), std::task::Poll::Pending));
		}

		// Dropping the still-blocked future must observe the address update already applied
		// while the inner future remained pending, with no reset.
		assert_eq!(client_address, Some(addr_b));
		assert_eq!(reset_epoch, 0);
		assert!(reset_rx.try_recv().is_err());
	}

	#[tokio::test]
	async fn unpaced_send_batch_services_ordinary_ping_and_aborts_on_resume() {
		let addr_a = test_addr(41061);
		let addr_b = test_addr(41062);

		// Part 1: ordinary PING while unpaced send_batch is blocked after a committed prefix
		// keeps the send future pinned (no replay of the prefix), completes frame 1 to addr_a
		// exactly once, and sends frame 2 to addr_b.
		{
			let sink = ControlledSink::new();
			let routes = PingRoutes::new(Port::Video);
			let mut address = routes.add(test_keys(), true);
			let mut client_address = Some(addr_a);
			let (reset_tx, mut reset_rx) = broadcast::channel(4);
			let resume_pending = Arc::new(AtomicBool::new(false));
			let stop = ShutdownManager::new();
			let send_log = congestion::SendLog::new();
			let live = LiveVideo::default();
			live.set_loss_pace(None);
			let mut pacer = pacing::Pacer::new(None, true);
			let frame_1 = labelled_shards(1, 16, 1408);
			let frame_2 = labelled_shards(2, 12, 1408);
			let mut reset_epoch = 0u32;

			let (entered_rx, release_tx) = sink.hold_on_call_after_prefix(1, 4);
			let sink_bg = sink.clone();
			let routes_bg = routes.clone();
			let driver = tokio::spawn(async move {
				entered_rx.await.unwrap();
				assert_eq!(sink_bg.send_calls(), 1);
				assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
				for _ in 0..8 {
					tokio::task::yield_now().await;
				}
				assert_eq!(
					sink_bg.send_calls(),
					1,
					"pinned unpaced send_batch future must not be restarted/replayed on ordinary PING"
				);
				release_tx.send(()).unwrap();
			});

			let outcome_1 = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&frame_1,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("unpaced ordinary PING send should complete once released");
			driver.await.unwrap();

			assert!(matches!(outcome_1, SendOutcome::Sent(0)));
			assert_eq!(reset_epoch, 0);
			assert!(reset_rx.try_recv().is_err());
			assert_eq!(client_address, Some(addr_b));

			let outcome_2 = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&frame_2,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("next unpaced frame should complete to new route");
			assert!(matches!(outcome_2, SendOutcome::Sent(0)));

			let expected_1: Vec<(u32, u32)> = (0..16).map(|seq| (1, seq)).collect();
			let expected_2: Vec<(u32, u32)> = (0..12).map(|seq| (2, seq)).collect();
			assert_eq!(sink.sent_to(addr_a), expected_1);
			assert_eq!(sink.sent_to(addr_b), expected_2);
		}

		// Part 2: resume PING while unpaced send_batch is blocked before its first write
		// aborts before writability is released with zero shards sent.
		{
			let sink = ControlledSink::new();
			let routes = PingRoutes::new(Port::Video);
			let mut address = routes.add(test_keys(), true);
			let mut client_address = Some(addr_a);
			let (reset_tx, mut reset_rx) = broadcast::channel(4);
			let resume_pending = Arc::new(AtomicBool::new(false));
			let stop = ShutdownManager::new();
			let send_log = congestion::SendLog::new();
			let live = LiveVideo::default();
			live.set_loss_pace(None);
			let mut pacer = pacing::Pacer::new(None, true);
			let stale_frame = labelled_shards(1, 16, 1408);
			let mut reset_epoch = 0u32;

			let (entered_rx, release_tx) = sink.hold_on_call(1);
			let routes_bg = routes.clone();
			let resume_bg = resume_pending.clone();
			let inject = tokio::spawn(async move {
				entered_rx.await.unwrap();
				resume_bg.store(true, Ordering::Relaxed);
				assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
			});

			let outcome = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&stale_frame,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("resume PING must cancel blocked unpaced send_batch before writability is released");
			inject.await.unwrap();

			assert!(matches!(outcome, SendOutcome::Reset));
			assert_eq!(reset_epoch, 1);
			assert_eq!(reset_rx.try_recv(), Ok(1));
			assert!(reset_rx.try_recv().is_err());
			assert_eq!(client_address, Some(addr_b));
			assert!(
				release_tx.send(()).is_err(),
				"blocked unpaced send_batch future should have been dropped on resume reset"
			);
			assert!(sink.sent_to(addr_a).is_empty());
			assert!(sink.sent_to(addr_b).is_empty());
		}

		// Part 3: resume PING while unpaced send_batch is blocked partway through its chunks
		// (after a committed prefix) abandons the unsent suffix before writability is released
		// and delivers the first new-epoch frame to the resumed route.
		{
			let sink = ControlledSink::new();
			let routes = PingRoutes::new(Port::Video);
			let mut address = routes.add(test_keys(), true);
			let mut client_address = Some(addr_a);
			let (reset_tx, mut reset_rx) = broadcast::channel(4);
			let resume_pending = Arc::new(AtomicBool::new(false));
			let stop = ShutdownManager::new();
			let send_log = congestion::SendLog::new();
			let live = LiveVideo::default();
			live.set_loss_pace(None);
			let mut pacer = pacing::Pacer::new(None, true);
			let stale_frame = labelled_shards(1, 16, 1408);
			let fresh_frame = labelled_shards(2, 12, 1408);
			let mut reset_epoch = 0u32;

			let (entered_rx, release_tx) = sink.hold_on_call_after_prefix(1, 4);
			let routes_bg = routes.clone();
			let resume_bg = resume_pending.clone();
			let inject = tokio::spawn(async move {
				entered_rx.await.unwrap();
				resume_bg.store(true, Ordering::Relaxed);
				assert_eq!(routes_bg.route(b"PING", addr_b), Routed::Client);
			});

			let outcome = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&stale_frame,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("resume PING must cancel partially sent unpaced send_batch before writability is released");
			inject.await.unwrap();

			assert!(matches!(outcome, SendOutcome::Reset));
			assert_eq!(reset_epoch, 1);
			assert_eq!(reset_rx.try_recv(), Ok(1));
			assert!(reset_rx.try_recv().is_err());
			assert_eq!(client_address, Some(addr_b));
			assert!(
				release_tx.send(()).is_err(),
				"partially sent unpaced send_batch future should have been dropped on resume reset"
			);

			let expected_prefix: Vec<(u32, u32)> = (0..4).map(|seq| (1, seq)).collect();
			assert_eq!(sink.sent_to(addr_a), expected_prefix);
			assert!(sink.sent_to(addr_b).is_empty());

			let fresh_outcome = tokio::time::timeout(
				TEST_TIMEOUT,
				send_video_shards(
					&fresh_frame,
					&sink,
					&mut client_address,
					&mut address,
					&resume_pending,
					&mut reset_epoch,
					&reset_tx,
					&stop,
					&send_log,
					&live,
					false,
					&mut pacer,
				),
			)
			.await
			.expect("new-epoch unpaced frame should complete without deadlocking");
			assert!(matches!(fresh_outcome, SendOutcome::Sent(0)));
			assert_eq!(sink.sent_to(addr_a), expected_prefix);
			let expected_fresh: Vec<(u32, u32)> = (0..12).map(|seq| (2, seq)).collect();
			assert_eq!(sink.sent_to(addr_b), expected_fresh);
		}
	}
}
