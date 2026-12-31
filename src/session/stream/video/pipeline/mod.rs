//! Video encoding and streaming pipeline.
//!
//! This module handles video encoding with pixelforge
//! and packetization for network transmission.

mod content_rate;
mod dmabuf;
mod encode_loop;
mod encoder;
mod fence;
mod hdr_dynamic;
mod hdr_sei;
mod light;
mod slow_game;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ash::vk;
use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc, watch};

use super::frame_hub::FrameHub;
use crate::extensions::HdrFormat;
use crate::gpu::GpuContext;
use crate::session::SessionKeysReceiver;
use crate::session::compositor::frame::{FrameColorSpace, HdrMetadata, HdrModeState};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartWaiter;

use crate::session::stream::control::capture_timing;
use crate::session::stream::video::congestion;
use crate::session::stream::video::gf16;
use crate::session::stream::video::gso_socket::UdpGsoSocket;
use crate::session::stream::video::host_timing::Encoded;
use crate::session::stream::video::live::LiveVideo;
use crate::session::stream::video::pacing;
use crate::session::stream::video::packetizer::{self, FrameType, NV_VIDEO_PACKET_SIZE, Packetizer, ShardSink};
use crate::session::stream::video::pyrowave_records;
use crate::session::stream::video::rate::{Shape, StreamChange};
use crate::session::stream::video::{
	ClientEndpoint, EncodedFrame, FrameStats, RateControlMode, ReferenceRequest, StatsSender, StreamInfo, StreamReset,
	VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoSink, VideoStreamConfig, VideoStreamContext,
};

pub(crate) use dmabuf::KcmpProbe;
use encode_loop::{EncodeLoop, EncodedFrames, Requests};
use encoder::{PendingPacket, PyroWaveStream, StreamEncoder};
use hdr_dynamic::{DynamicHdr, DynamicMetadata};
use light::Light;

use pixelforge::pyrowave::PyroWaveChroma;
use pixelforge::{
	ChromaFormat, Codec, ColorRange, ColorSpec, EncodeConfig, Encoder, EncoderTuningMode, PixelForgeError, RateControl,
	RgbFormat, RgbSource, Source, StreamColor, VideoContext,
};

/// Maximum number of frames in flight (submitted to the encoder and not yet
/// finished sending) before we start dropping new captures.
///
/// This is the pipeline's backpressure policy, chosen for low latency: rather
/// than block the encoding thread and let already-captured frames queue up
/// (growing end-to-end latency), when the consumer (packetize/network-send)
/// falls this far behind we *drop the new capture before encoding it* so the
/// stream stays realtime. Dropping pre-encode keeps the encoded P-frame chain
/// valid — a dropped frame never enters the encoder's reference state, unlike
/// discarding an already-encoded packet, which would break decoding until the
/// next IDR. Sized just above pixelforge's encode pipeline depth (2) to keep the
/// GPU fed plus one slot of slack, bounding added latency to ~3 frames.
///
/// This bounds queueing inside the application only. A frame leaves the count
/// when the consumer takes the resolved frame to packetize and send it (or
/// drops it earlier on encode failure), matching upstream's dequeue-release
/// admission policy so an isolated large send on a healthy link does not count
/// against the 3-frame budget; a sustained stall still closes the gate because
/// subsequent frames queued behind the stuck send keep their slots. Data
/// already accepted by the kernel socket send buffer isn't counted here; the
/// socket's share is bounded by its send buffer (see
/// `VideoStreamConfig::send_buffer_size`).
pub(super) const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Map a DRM fourcc format code to the corresponding pixelforge RgbFormat
/// and Vulkan import format.
fn drm_fourcc_to_input(fourcc: u32) -> (RgbFormat, vk::Format) {
	// DRM fourcc values (from drm_fourcc.h):
	// ARGB8888 = 0x34325241, XRGB8888 = 0x34325258
	// ABGR8888 = 0x34324241, XBGR8888 = 0x34324258
	// ABGR2101010 = 0x30334241, XBGR2101010 = 0x30334258
	// ARGB2101010 = 0x30335241, XRGB2101010 = 0x30335258
	// ABGR16161616F = 0x48344241, XBGR16161616F = 0x48344258
	//
	// X-variants share the same bit layout as their A-counterparts; the
	// alpha bits are simply ignored. vkd3d-proton's swapchain typically
	// allocates XBGR2101010 (XB30) for HDR — treating that as the BGRx
	// fallback (8-bit BGRA) produces rainbow corruption when 10-bit
	// packed data is read as 8-bit channels.
	match fourcc {
		0x34324241 | 0x34324258 => (RgbFormat::RGBA, vk::Format::R8G8B8A8_UNORM), // ABGR/XBGR8888
		0x30334241 | 0x30334258 => {
			(RgbFormat::ABGR2101010, vk::Format::A2B10G10R10_UNORM_PACK32) // ABGR/XBGR 2101010
		},
		0x48344241 | 0x48344258 => (RgbFormat::RGBA16F, vk::Format::R16G16B16A16_SFLOAT), // ABGR/XBGR16161616F
		_ => (RgbFormat::BGRx, vk::Format::B8G8R8A8_UNORM),                               // ARGB/XRGB8888 (fallback)
	}
}

/// The colour range a session's stream uses.
fn range(full_range: bool) -> ColorRange {
	if full_range {
		ColorRange::Full
	} else {
		ColorRange::Limited
	}
}

/// The HDR stream colour of a session: HDR10, or HLG for a client that picked it.
fn hdr_color(range: ColorRange, format: HdrFormat) -> StreamColor {
	match format {
		HdrFormat::Hlg => StreamColor::Hlg { range },
		HdrFormat::Pq | HdrFormat::DolbyVision => StreamColor::Hdr10 { range },
	}
}

/// The SDR stream colour of a session: BT.709, or BT.601 for a client that asked for it.
fn sdr_color(range: ColorRange, rec601: bool) -> StreamColor {
	if rec601 {
		StreamColor::Sdr601 { range }
	} else {
		StreamColor::Sdr { range }
	}
}

/// What a session's frames hold and what its stream says, before any frame
/// says otherwise: sRGB as BT.709 (or BT.601), or PQ as HDR10 (or HLG).
fn session_colors(
	dynamic_range: VideoDynamicRange,
	format: HdrFormat,
	full_range: bool,
	rec601: bool,
) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match dynamic_range {
		VideoDynamicRange::Sdr => (ColorSpec::Srgb, sdr_color(range, rec601)),
		VideoDynamicRange::Hdr => (ColorSpec::Bt2020Pq, hdr_color(range, format)),
	}
}

/// What an HDR session's frame holds, and what the stream becomes for it: SDR
/// frames stay BT.709 (or BT.601), HDR frames become BT.2020+PQ (or HLG). With
/// `always_hdr`, SDR frames do too.
fn frame_colors(
	frame: FrameColorSpace,
	format: HdrFormat,
	full_range: bool,
	rec601: bool,
	always_hdr: bool,
) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match frame {
		FrameColorSpace::Srgb if always_hdr => (ColorSpec::Srgb, hdr_color(range, format)),
		FrameColorSpace::Srgb => (ColorSpec::Srgb, sdr_color(range, rec601)),
		FrameColorSpace::Bt2020Pq => (ColorSpec::Bt2020Pq, hdr_color(range, format)),
		FrameColorSpace::ScrgbLinear => (ColorSpec::Bt709Linear, hdr_color(range, format)),
	}
}

/// Whether an HDR stream stays HDR for SDR frames: a Dolby Vision decoder needs its data with every
/// frame, and a packed 4:4:4 stream does not say what its samples are.
fn always_hdr(ctx: &VideoStreamContext) -> bool {
	ctx.hdr_format == HdrFormat::DolbyVision || ctx.packed_444
}

/// What a stream tells the screen about each of its pictures, if anything.
fn dynamic_hdr(ctx: &VideoStreamContext) -> Option<DynamicHdr> {
	match ctx.hdr_format {
		HdrFormat::DolbyVision => Some(DynamicHdr::DolbyVision),
		HdrFormat::Pq if ctx.hdr10_plus => Some(DynamicHdr::Hdr10Plus),
		_ => None,
	}
}

/// Whether the encoder currently writes an HDR stream.
fn is_hdr(encoder: &StreamEncoder) -> bool {
	matches!(encoder.color(), StreamColor::Hdr10 { .. } | StreamColor::Hlg { .. })
}

/// Whether the consumer puts HDR metadata in the encoder's key frames: a video codec's, while it
/// writes HDR10. A PyroWave frame header has no place for it, and HLG carries none.
fn injects_hdr(encoder: &StreamEncoder) -> bool {
	matches!(encoder, StreamEncoder::Video(_)) && matches!(encoder.color(), StreamColor::Hdr10 { .. })
}

pub(crate) struct VideoPipeline {}

/// A single frame's latency breakdown for periodic summary reporting.
struct LatencySample {
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	submit: std::time::Duration,
	consumer_queue: std::time::Duration,
	encode_wait: std::time::Duration,
	gpu_encode: Option<std::time::Duration>,
	bitstream_ready: Option<std::time::Duration>,
	packetize: std::time::Duration,
	send: std::time::Duration,
	total: std::time::Duration,
	encoded_bytes: usize,
	is_key_frame: bool,
}

/// Log a summary of latency statistics over a batch of samples.
///
/// `elapsed` is the wall-clock time the batch was collected over, used to
/// derive throughput (fps, bitrate).
fn log_latency_summary(client: &str, samples: &[LatencySample], elapsed: std::time::Duration) {
	let n = samples.len();
	if n == 0 {
		return;
	}

	let elapsed_s = elapsed.as_secs_f64().max(f64::EPSILON);
	let bytes_total: usize = samples.iter().map(|s| s.encoded_bytes).sum();
	let keyframes = samples.iter().filter(|s| s.is_key_frame).count();

	let mut totals: Vec<u64> = samples.iter().map(|s| s.total.as_micros() as u64).collect();
	totals.sort_unstable();

	let mut channel: Vec<u64> = samples.iter().map(|s| s.channel_wait.as_micros() as u64).collect();
	channel.sort_unstable();

	let mut imports: Vec<u64> = samples.iter().map(|s| s.import.as_micros() as u64).collect();
	imports.sort_unstable();

	let mut converts: Vec<u64> = samples.iter().map(|s| s.convert.as_micros() as u64).collect();
	converts.sort_unstable();

	let mut submits: Vec<u64> = samples.iter().map(|s| s.submit.as_micros() as u64).collect();
	submits.sort_unstable();

	let mut consumer_queues: Vec<u64> = samples.iter().map(|s| s.consumer_queue.as_micros() as u64).collect();
	consumer_queues.sort_unstable();

	let mut encode_waits: Vec<u64> = samples.iter().map(|s| s.encode_wait.as_micros() as u64).collect();
	encode_waits.sort_unstable();

	// Pixelforge reports these only when video-queue GPU timestamps are supported.
	// A missing sample must not be interpreted as zero GPU time.
	let mut gpu_encodes: Vec<u64> = samples
		.iter()
		.filter_map(|s| s.gpu_encode.map(|d| d.as_micros() as u64))
		.collect();
	gpu_encodes.sort_unstable();
	let mut bitstream_readies: Vec<u64> = samples
		.iter()
		.filter_map(|s| s.bitstream_ready.map(|d| d.as_micros() as u64))
		.collect();
	bitstream_readies.sort_unstable();

	let mut packetizes: Vec<u64> = samples.iter().map(|s| s.packetize.as_micros() as u64).collect();
	packetizes.sort_unstable();

	let mut sends: Vec<u64> = samples.iter().map(|s| s.send.as_micros() as u64).collect();
	sends.sort_unstable();

	let p50 = |v: &[u64]| v[v.len() / 2];
	let p95 = |v: &[u64]| v[(v.len() as f64 * 0.95) as usize];
	let p99 = |v: &[u64]| v[(v.len() as f64 * 0.99) as usize];
	let gpu_encode_p50_us = (!gpu_encodes.is_empty()).then(|| p50(&gpu_encodes));
	let gpu_encode_p95_us = (!gpu_encodes.is_empty()).then(|| p95(&gpu_encodes));
	let bitstream_ready_p50_us = (!bitstream_readies.is_empty()).then(|| p50(&bitstream_readies));
	let bitstream_ready_p95_us = (!bitstream_readies.is_empty()).then(|| p95(&bitstream_readies));

	tracing::debug!(
		client,
		frames = n,
		fps = (n as f64 / elapsed_s).round() as u32,
		bitrate_kbps = ((bytes_total * 8) as f64 / elapsed_s / 1000.0).round() as u64,
		keyframes,
		total_p50_us = p50(&totals),
		total_p95_us = p95(&totals),
		total_p99_us = p99(&totals),
		channel_p50_us = p50(&channel),
		channel_p95_us = p95(&channel),
		channel_p99_us = p99(&channel),
		import_p50_us = p50(&imports),
		convert_p50_us = p50(&converts),
		convert_p95_us = p95(&converts),
		convert_p99_us = p99(&converts),
		submit_p50_us = p50(&submits),
		submit_p95_us = p95(&submits),
		submit_p99_us = p99(&submits),
		consumer_queue_p50_us = p50(&consumer_queues),
		consumer_queue_p95_us = p95(&consumer_queues),
		consumer_queue_p99_us = p99(&consumer_queues),
		encode_wait_p50_us = p50(&encode_waits),
		encode_wait_p95_us = p95(&encode_waits),
		encode_wait_p99_us = p99(&encode_waits),
		gpu_timing_samples = gpu_encodes.len(),
		gpu_encode_p50_us = ?gpu_encode_p50_us,
		gpu_encode_p95_us = ?gpu_encode_p95_us,
		bitstream_ready_p50_us = ?bitstream_ready_p50_us,
		bitstream_ready_p95_us = ?bitstream_ready_p95_us,
		packetize_p50_us = p50(&packetizes),
		send_p50_us = p50(&sends),
		send_p95_us = p95(&sends),
		send_p99_us = p99(&sends),
		"Frame latency summary (μs)"
	);
}

/// Per-submitted-frame context handed to the packet consumer thread, in
/// submission order. It travels alongside that frame's [`EncodeFuture`] in a
/// single [`ConsumerMessage::Frame`], so the packet is paired with its context by
/// construction — there is no separate packet channel to keep in lockstep.
struct FrameContext {
	/// When the source frame was captured.
	created_at: std::time::Instant,
	/// The compositor's sequence number for the source frame; `None` for the
	/// IDR re-encode path, which has no captured frame.
	sequence: Option<u64>,
	/// Pre-encode latency breakdown measured on the encoding thread.
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	/// Time spent in the `submit` call.
	submit: std::time::Duration,
	/// When the submit call returned and the frame was ready for packet consumption.
	submitted_at: std::time::Instant,
	/// Whether HDR SEI metadata should be injected on key frames for this frame
	/// (true when the encoder's VUI is BT.2020+PQ).
	inject_hdr: bool,
	/// HDR mastering metadata to inject: the content's, or the fallback of the client's display.
	hdr_metadata: Option<HdrMetadata>,
	/// The color space of the captured frame; `None` for the IDR re-encode path.
	content: Option<FrameColorSpace>,
}

/// Message from the encoding thread to the packet consumer thread, in
/// submission order.
enum ConsumerMessage {
	/// A submitted frame's context together with the [`PendingPacket`] that
	/// resolves with its encoded packet. Awaiting it yields the packet
	/// for exactly this frame, so context and packet are paired by construction.
	Frame(FrameContext, PendingPacket),
	/// Reset the RTP/frame counters (client reconnect/resume), so subsequent
	/// packets restart from frame 1. Ordered with `Frame` messages so it takes
	/// effect before any frame submitted after the reset. The reset's epoch tags
	/// later packet batches so stale ones can be dropped, and its packet size is
	/// theirs.
	ResetCounters(StreamReset),
}

/// Decrements the in-flight frame counter when dropped: on an early `continue`
/// in the consumer loop, or when the frame finishes streaming over UDP or to
/// the browser sink. This is what tells the encoding thread a slot has freed up
/// so it can stop dropping new captures.
struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

/// Marks `packetizing_or_sending` true while the consumer is packetizing/FEC-encoding
/// and streaming a frame over UDP or awaiting browser sink backpressure, resetting
/// it on drop so backpressure warnings can distinguish post-encode packetize/send
/// backpressure from slow GPU encoding.
struct ConsumerBusyGuard<'a>(&'a AtomicBool);

impl<'a> ConsumerBusyGuard<'a> {
	fn enter(flag: &'a AtomicBool) -> Self {
		flag.store(true, Ordering::Relaxed);
		Self(flag)
	}
}

impl Drop for ConsumerBusyGuard<'_> {
	fn drop(&mut self) {
		self.0.store(false, Ordering::Relaxed);
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SinkCancelReason {
	Reset,
	Shutdown,
}

/// Sends a contiguous slice of equal-sized shards to a client UDP address.
trait ShardSliceSender {
	async fn send_slice(&self, bytes: &[u8], shard_size: usize, addr: std::net::SocketAddr) -> u32;
}

impl ShardSliceSender for UdpGsoSocket {
	async fn send_slice(&self, bytes: &[u8], shard_size: usize, addr: std::net::SocketAddr) -> u32 {
		UdpGsoSocket::send_slice(self, bytes, shard_size, addr).await
	}
}

/// Wait until `client_rx` publishes a `reset_epoch` greater than `frame_epoch`.
///
/// If the sender is dropped before that happens, this pends forever so shutdown
/// cancellation (not reset cancellation) handles the exit.
async fn wait_for_epoch_advance(client_rx: &mut watch::Receiver<ClientEndpoint>, frame_epoch: u32) {
	if client_rx.wait_for(|ep| ep.reset_epoch > frame_epoch).await.is_err() {
		std::future::pending::<()>().await;
	}
}

/// Send an encoded frame to the browser sink while honoring shutdown and reset
/// epoch cancellation.
async fn send_to_browser(
	browser: &mpsc::Sender<EncodedFrame>,
	frame: EncodedFrame,
	client_rx: &mut watch::Receiver<ClientEndpoint>,
	stop_session_manager: &ShutdownManager<SessionShutdownReason>,
	frame_epoch: u32,
) -> Result<bool, SinkCancelReason> {
	if stop_session_manager.is_shutdown_triggered() {
		return Err(SinkCancelReason::Shutdown);
	}
	if frame_epoch < client_rx.borrow_and_update().reset_epoch {
		return Err(SinkCancelReason::Reset);
	}
	tokio::select! {
		biased;
		_ = stop_session_manager.wait_shutdown_triggered() => Err(SinkCancelReason::Shutdown),
		_ = wait_for_epoch_advance(client_rx, frame_epoch) => Err(SinkCancelReason::Reset),
		res = browser.send(frame) => Ok(res.is_ok()),
	}
}

/// Streams each block's data and parity shard slices directly over UDP GSO to
/// a frame-pinned client address while honoring `reset_epoch` and shutdown
/// cancellation.
#[cfg_attr(test, allow(dead_code))]
pub(super) struct UdpShardSink<'a, S = UdpGsoSocket> {
	socket: &'a S,
	client_rx: &'a mut watch::Receiver<ClientEndpoint>,
	stop_session_manager: &'a ShutdownManager<SessionShutdownReason>,
	/// Destination snapshotted once for the whole frame (including `None`) so
	/// same-epoch PING address updates apply at the next frame instead of
	/// splitting data and parity across ports or delivering parity alone.
	addr: Option<std::net::SocketAddr>,
	frame_epoch: u32,
	last_send_warn: &'a mut Option<std::time::Instant>,
	send_log: &'a congestion::SendLog,
	encrypted: bool,
	pacer: &'a mut pacing::Pacer,
	loss_pace: Option<u64>,
	least_pace: u64,
	last_send_tx: &'a watch::Sender<tokio::time::Instant>,
	first_send_at: Option<std::time::Instant>,
	send_dur: std::time::Duration,
	cancel_reason: Option<SinkCancelReason>,
}

impl<'a, S> UdpShardSink<'a, S> {
	#[allow(clippy::too_many_arguments)]
	pub(super) fn new(
		socket: &'a S,
		client_rx: &'a mut watch::Receiver<ClientEndpoint>,
		stop_session_manager: &'a ShutdownManager<SessionShutdownReason>,
		frame_epoch: u32,
		last_send_warn: &'a mut Option<std::time::Instant>,
		send_log: &'a congestion::SendLog,
		encrypted: bool,
		pacer: &'a mut pacing::Pacer,
		loss_pace: Option<u64>,
		least_pace: u64,
		last_send_tx: &'a watch::Sender<tokio::time::Instant>,
	) -> Self {
		let addr = client_rx.borrow_and_update().addr;
		Self {
			socket,
			client_rx,
			stop_session_manager,
			addr,
			frame_epoch,
			last_send_warn,
			send_log,
			encrypted,
			pacer,
			loss_pace,
			least_pace,
			last_send_tx,
			first_send_at: None,
			send_dur: std::time::Duration::ZERO,
			cancel_reason: None,
		}
	}
}

impl<S: ShardSliceSender> ShardSink for UdpShardSink<'_, S> {
	async fn send_shards(&mut self, bytes: &[u8], shard_size: usize) -> Result<(), ()> {
		if self.stop_session_manager.is_shutdown_triggered() {
			self.cancel_reason = Some(SinkCancelReason::Shutdown);
			return Err(());
		}
		let endpoint = *self.client_rx.borrow_and_update();
		// Frames from before a resume's reset would reach the new client with
		// old frame numbers, making it drop the reset frames as stale.
		if self.frame_epoch < endpoint.reset_epoch {
			self.cancel_reason = Some(SinkCancelReason::Reset);
			return Err(());
		}
		let Some(addr) = self.addr else {
			return Ok(());
		};
		if shard_size == 0 || bytes.is_empty() {
			return Ok(());
		}

		// The send time of each datagram, for the client's arrival reports.
		// Taken before the send, so a full socket buffer counts as a queue.
		let t_send = std::time::Instant::now();
		self.first_send_at.get_or_insert(t_send);
		let send_log = self.send_log;
		let encrypted = self.encrypted;
		let record = |slice: &[u8]| {
			let now = std::time::Instant::now();
			for shard in slice.chunks(shard_size) {
				if let Some(id) = congestion::SendLog::packet_id(shard, encrypted) {
					send_log.record(id, shard.len(), now);
				}
			}
		};

		// Race the GSO send (and optional pacer wait) against both shutdown and
		// reset-epoch advances so a stalled socket cannot block session shutdown
		// or keep sending stale chunks to an old address after a client resumes.
		let result = tokio::select! {
			biased;
			_ = self.stop_session_manager.wait_shutdown_triggered() => {
				Err(SinkCancelReason::Shutdown)
			}
			_ = wait_for_epoch_advance(self.client_rx, self.frame_epoch) => {
				Err(SinkCancelReason::Reset)
			}
			failed_chunks = async {
				let Some(group) = self.pacer.group(shard_size, self.loss_pace, self.least_pace) else {
					record(bytes);
					let failed_chunks = self.socket.send_slice(bytes, shard_size, addr).await;
					self.last_send_tx.send_replace(tokio::time::Instant::now());
					return failed_chunks;
				};
				let mut failed_chunks = 0;
				for group in bytes.chunks(group * shard_size) {
					self.pacer.wait(group.len() / shard_size, shard_size).await;
					record(group);
					failed_chunks += self.socket.send_slice(group, shard_size, addr).await;
					self.last_send_tx.send_replace(tokio::time::Instant::now());
				}
				failed_chunks
			} => {
				Ok(failed_chunks)
			}
		};
		self.send_dur += t_send.elapsed();

		match result {
			Ok(failed_chunks) => {
				if failed_chunks > 0
					&& self
						.last_send_warn
						.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1))
				{
					tracing::warn!("GSO send failed for {failed_chunks} chunk(s), sent per-shard instead");
					*self.last_send_warn = Some(std::time::Instant::now());
				}
				Ok(())
			},
			Err(reason) => {
				self.cancel_reason = Some(reason);
				Err(())
			},
		}
	}
}

/// Packet consumer task: for each submitted frame, awaits its
/// [`EncodeFuture`] to get the encoded packet, injects HDR SEI if needed,
/// streams data-first FEC blocks directly over UDP GSO (or forwards raw encoded
/// frames to the browser sink), and emits latency stats.
///
/// Running this off the encoding thread is what realizes the latency win of the
/// asynchronous encoder: a packet is resolved by pixelforge's readback thread at
/// roughly the GPU encode time and sent here immediately, rather than waiting for
/// the encoding thread's next loop iteration. Pairing is implicit — each message
/// carries both the context and the future for the same frame.
///
/// `in_flight` counts frames submitted and not yet taken for packetization and
/// sending; each frame's [`InFlightGuard`] is released once the consumer
/// resolves the encoded frame and starts sending it (or earlier if it fails),
/// matching upstream's dequeue-release admission policy. A stalled send still
/// closes the encoding thread's drop-to-catch-up gate because frames queued
/// behind it in `ctx_rx` retain their slots.
#[allow(clippy::too_many_arguments)]
async fn run_packet_consumer<S: ShardSliceSender>(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	socket: Arc<S>,
	mut client_rx: watch::Receiver<ClientEndpoint>,
	send_log: Arc<congestion::SendLog>,
	last_send_tx: watch::Sender<tokio::time::Instant>,
	mut pacer: pacing::Pacer,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	stats_tx: StatsSender,
	in_flight: Arc<AtomicUsize>,
	packetizing_or_sending: Arc<AtomicBool>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	live: Arc<LiveVideo>,
	config: VideoStreamConfig,
	sink: watch::Receiver<VideoSink>,
	light_rx: watch::Receiver<Option<Light>>,
	client: &'static str,
) {
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut reset_epoch = 0u32;
	let mut packet_size = ctx.packet_size;
	let mut latency_samples: Vec<LatencySample> = Vec::with_capacity(512);
	let mut last_summary_time = std::time::Instant::now();
	let frame_interval_us = 1_000_000_000 / ctx.fps_millihz.max(1) as u128;
	let mut next_rtp_ticks = 0u64;
	// Rate-limits the GSO-fallback warning.
	let mut last_send_warn: Option<std::time::Instant> = None;
	// The HDR data of each picture, for a stream that has it.
	let mut dynamic_metadata = dynamic_hdr(&ctx).map(DynamicMetadata::new);
	// When the DVR last asked for a keyframe.
	let mut dvr_asked: Option<std::time::Instant> = None;

	// Driven by the message channel: one `Frame` per submitted frame. When the
	// encoding thread drops its sender, this loop ends after the last frame.
	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future) = match msg {
			ConsumerMessage::ResetCounters(reset) => {
				frame_number = 0;
				sequence_number = 0;
				reset_epoch = reset.epoch;
				packet_size = reset.packet_size;
				continue;
			},
			ConsumerMessage::Frame(frame_context, future) => (frame_context, future),
		};

		// This frame stays in flight until the consumer resolves it and begins
		// packetizing/sending (or drops it on an early `continue`), matching
		// upstream's dequeue-release admission policy.
		let in_flight_slot = InFlightGuard(in_flight.clone());

		let t_wait_started = std::time::Instant::now();
		let consumer_queue_dur = t_wait_started.saturating_duration_since(frame_context.submitted_at);
		let mut packet = match future.resolve().await {
			Ok(packet) => packet,
			Err(e) => {
				// A frame whose bitstream overflowed its destination buffer was
				// truncated and is not sent. Request an IDR so the next frame is a
				// keyframe, keeping the client's reference chain decodable.
				if let PixelForgeError::BufferOverflow { written, capacity } = &e {
					tracing::warn!(
						written,
						capacity,
						"Encoded frame overflowed bitstream buffer; requesting IDR"
					);
					let _ = idr_tx.send(());
				} else {
					tracing::warn!("Failed to read back encoded frame: {e}");
				}
				continue;
			},
		};
		let t_packet_ready = std::time::Instant::now();
		let encode_wait_dur = t_packet_ready.saturating_duration_since(frame_context.submitted_at);

		// Inject HDR metadata into the bitstream on key frames, but only when
		// encoding as BT.2020+PQ. SDR frames encoded as BT.709 carry no HDR SEI.
		// Nor do the frames of a packed 4:4:4 stream: its samples are not a picture for a decoder.
		if packet.key_frame && frame_context.inject_hdr && !ctx.packed_444 {
			// The frame carries its content's metadata, or, for content that declares none (e.g.
			// scRGB swapchains), that of the client's display now, as the control stream's HDR
			// mode message does.
			let m = frame_context.hdr_metadata.unwrap_or_else(HdrMetadata::fallback);
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &m, ctx.video_format);
		}
		if let Some(dynamic) = dynamic_metadata.as_mut().filter(|_| frame_context.inject_hdr) {
			let mastering = frame_context.hdr_metadata.unwrap_or_else(HdrMetadata::fallback);
			let light = light_rx.borrow();
			dynamic.add_to(
				&mut packet.data,
				ctx.video_format,
				light.as_ref(),
				&mastering,
				frame_context.created_at,
			);
		}

		// The DVR keeps the frame as the encoder wrote it, and asks for keyframes to start clips on.
		if let Some(tap) = &ctx.dvr
			&& tap.video(frame_context.created_at, packet.key_frame, &packet.data)
			&& dvr_asked.is_none_or(|asked| asked.elapsed() >= std::time::Duration::from_millis(500))
		{
			dvr_asked = Some(std::time::Instant::now());
			let _ = idr_tx.send(());
		}

		// GPU hardware time and submit-to-bitstream-ready wall time come from
		// pixelforge. Neither is interchangeable with the async future's wait.
		let gpu_encode = packet.gpu_time;
		let bitstream_ready = Some(packet.wall_latency);
		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.key_frame;

		// Clients take the RTP timestamp (90 kHz) as the frame's presentation time.
		let epoch = live.timing.epoch(frame_context.created_at);
		let since_epoch = frame_context.created_at.duration_since(epoch);
		// A re-encoded frame is stamped when it is encoded, which can be later
		// than the capture time of a frame still in the queue.
		let rtp_ticks = ((since_epoch.as_micros() * 90_000 / 1_000_000) as u64).max(next_rtp_ticks);
		next_rtp_ticks = rtp_ticks + 1;
		let rtp_timestamp = rtp_ticks as u32;
		frame_number += 1;

		let t_start = std::time::Instant::now();
		// Capture-to-packetization latency in 100µs units, clamped to u16::MAX
		// (~6.55s). Clamp in the wider u128 *before* the cast, otherwise the
		// `as u16` would wrap for latencies > ~6.55s and report a tiny value.
		let processing_latency = t_start.duration_since(frame_context.created_at);
		let latency_100us = (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16;

		let frame_type = if is_key_frame {
			FrameType::Key
		} else if packet.recovery_frame {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		let extra_flags = if packet.long_term {
			packetizer::EXTRA_FLAG_LTR_FRAME
		} else {
			0
		};

		// Release the in-flight slot before packetizing/sending (matching upstream's
		// dequeue-release admission policy) so an isolated slow send on a healthy
		// link does not count against the 3-frame budget. A sustained stall still
		// closes the gate because subsequent frames queued in `ctx_rx` keep their
		// slots until dequeued here.
		drop(in_flight_slot);

		// A browser frames the stream itself, so it gets the encoded frame as it is.
		let current_sink = sink.borrow().clone();
		let (packetize_dur, send_dur, t_sent) = match current_sink {
			VideoSink::Browser(browser) => {
				let encoded_frame = EncodedFrame {
					data: std::mem::take(&mut packet.data),
					key_frame: is_key_frame,
					recovery: packet.recovery_frame,
					frame_number,
					captured_at: frame_context.created_at,
				};
				let _busy = ConsumerBusyGuard::enter(&packetizing_or_sending);
				let t_send_start = std::time::Instant::now();
				match send_to_browser(
					&browser,
					encoded_frame,
					&mut client_rx,
					&stop_session_manager,
					reset_epoch,
				)
				.await
				{
					Ok(true) => {
						live.counters.sent();
						let t_sent = std::time::Instant::now();
						(std::time::Duration::ZERO, t_sent.duration_since(t_send_start), t_sent)
					},
					Ok(false) | Err(SinkCancelReason::Reset) => continue,
					Err(SinkCancelReason::Shutdown) => break,
				}
			},
			VideoSink::GameStream => {
				if stop_session_manager.is_shutdown_triggered() {
					break;
				}
				if reset_epoch < client_rx.borrow_and_update().reset_epoch {
					continue;
				}
				// Record framing lets a native client show a PyroWave frame that lost packets.
				// The capture time goes in front of the frame, after the frame header.
				let capture_time = ctx
					.capture_timing
					.then(|| capture_timing::host_micros(frame_context.created_at));
				let header = 8 + if capture_time.is_some() { 8 } else { 0 };
				// GF(2^16) FEC rebuilds whole frames, so records are not needed with it.
				let records = (ctx.pyrowave_records && !ctx.fec_gf16 && ctx.video_format == VideoFormat::PyroWave)
					.then(|| pyrowave_records::lay_out(&packet.data, packet_size - NV_VIDEO_PACKET_SIZE, header))
					.flatten();
				if let Some(records) = &records {
					packet.data.clone_from(&records.data);
				}
				if let Some(time) = capture_time {
					packet.data.splice(0..0, time.to_le_bytes());
				}

				let _busy = ConsumerBusyGuard::enter(&packetizing_or_sending);
				let mut udp_sink = UdpShardSink::new(
					socket.as_ref(),
					&mut client_rx,
					&stop_session_manager,
					reset_epoch,
					&mut last_send_warn,
					send_log.as_ref(),
					ctx.encrypt_video,
					&mut pacer,
					live.loss_pace(),
					live.least_pace(),
					&last_send_tx,
				);
				let stream_res = if ctx.fec_gf16 {
					match packetizer.packetize_gf16(
						&packet.data,
						frame_type,
						extra_flags,
						packet_size,
						ctx.minimum_fec_packets,
						live.fec_percentage(),
						frame_number,
						&mut sequence_number,
						rtp_timestamp,
						latency_100us,
					) {
						Ok(shards) => udp_sink.send_shards(shards.as_bytes(), shards.shard_size()).await,
						Err(()) => Err(()),
					}
				} else {
					packetizer
						.packetize_streaming(
							&packet.data,
							frame_type,
							extra_flags,
							packet_size,
							ctx.minimum_fec_packets,
							live.fec_percentage(),
							frame_number,
							&mut sequence_number,
							rtp_timestamp,
							latency_100us,
							records.as_ref().map(|records| records.record_starts.as_slice()),
							&mut udp_sink,
						)
						.await
				};
				if stream_res.is_err() {
					match udp_sink.cancel_reason {
						Some(SinkCancelReason::Shutdown) => break,
						Some(SinkCancelReason::Reset) => continue,
						None => {
							// Drop just this frame rather than tearing down the session: the
							// client sees a gap (the frame number was already consumed) and
							// requests an IDR, which recovers the stream.
							tracing::warn!("Failed to packetize encoded frame");
							continue;
						},
					}
				}
				let t_sent = std::time::Instant::now();
				if let Some(first_send_at) = udp_sink.first_send_at {
					// A picture that is sent again has no capture of its own.
					if frame_context.sequence.is_some() && live.timing.reports() {
						live.timing.sent(
							Encoded {
								frame: frame_number,
								captured_at: frame_context.created_at,
								capture: frame_context.channel_wait,
								queue: frame_context.submitted_at.duration_since(frame_context.created_at),
								encode: encode_wait_dur,
							},
							first_send_at,
							t_sent,
						);
					}
				}
				live.counters.sent();
				let send_dur = udp_sink.send_dur;
				let packetize_dur = t_sent.duration_since(t_start).saturating_sub(send_dur);
				(packetize_dur, send_dur, t_sent)
			},
		};

		let total = t_sent.duration_since(frame_context.created_at);

		// Warn on spike frames (total > frame interval) so they stand out.
		if config.log_frame_spikes && total.as_micros() > frame_interval_us {
			tracing::warn!(
				total_us = total.as_micros() as u64,
				channel_us = frame_context.channel_wait.as_micros() as u64,
				import_us = frame_context.import.as_micros() as u64,
				convert_us = frame_context.convert.as_micros() as u64,
				submit_us = frame_context.submit.as_micros() as u64,
				consumer_queue_us = consumer_queue_dur.as_micros() as u64,
				encode_wait_us = encode_wait_dur.as_micros() as u64,
				packetize_us = packetize_dur.as_micros() as u64,
				send_us = send_dur.as_micros() as u64,
				encoded_bytes,
				is_key_frame,
				sequence = frame_context.sequence,
				"SPIKE: frame latency exceeds {}us",
				frame_interval_us
			);
		}

		latency_samples.push(LatencySample {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			gpu_encode,
			bitstream_ready,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		stats_tx.frame(FrameStats {
			frame_number,
			captured_at: std::time::SystemTime::now() - frame_context.created_at.elapsed(),
			content: frame_context.content,
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			gpu_encode,
			bitstream_ready,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		// Periodic summary every 5 seconds.
		if last_summary_time.elapsed() >= std::time::Duration::from_secs(5) && !latency_samples.is_empty() {
			log_latency_summary(client, &latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frames: FrameHub,
		gpu: GpuContext,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		live: Arc<LiveVideo>,
		keys_rx: SessionKeysReceiver,
		socket: Arc<UdpGsoSocket>,
		client_rx: watch::Receiver<ClientEndpoint>,
		send_log: Arc<congestion::SendLog>,
		last_send_tx: watch::Sender<tokio::time::Instant>,
		pacer: pacing::Pacer,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<ReferenceRequest>,
		reset_request_rx: broadcast::Receiver<StreamReset>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		start: StartWaiter,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
		rate_rx: mpsc::UnboundedReceiver<StreamChange>,
		scale_from: Option<(u32, u32)>,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video pipeline.");

		let inner = VideoPipelineInner {
			gpu,
			config,
			context,
			live,
			keys_rx,
			scale_from,
		};

		// Capture the main (multi-threaded) runtime handle so the OS-threaded
		// encoding loop can spawn the async packet consumer as a task on it. `new`
		// is called from within the session runtime, so `current()` is valid here.
		let runtime = tokio::runtime::Handle::current();

		std::thread::Builder::new()
			.name("video-pipeline".to_string())
			.spawn(move || {
				inner.run(
					runtime,
					frames,
					socket,
					client_rx,
					send_log,
					last_send_tx,
					pacer,
					idr_tx,
					idr_frame_request_rx,
					invalidate_request_rx,
					reset_request_rx,
					stop_session_manager,
					hdr_metadata_tx,
					start,
					stats_tx,
					sink,
					rate_rx,
				);
			})
			.map_err(|e| tracing::error!("Failed to start video pipeline thread: {e}"))?;

		Ok(Self {})
	}
}

/// Tells statistics readers the stream ended when dropped.
struct StreamStoppedOnDrop(StatsSender);

impl Drop for StreamStoppedOnDrop {
	fn drop(&mut self) {
		self.0.stopped();
	}
}

struct VideoPipelineInner {
	gpu: GpuContext,
	config: VideoStreamConfig,
	context: VideoStreamContext,
	live: Arc<LiveVideo>,
	keys_rx: SessionKeysReceiver,
	/// For a stream at its own size (a guest's): the size the frames are expected at. The
	/// encoder then stays at the stream's size and scales every frame to it. `None` for the
	/// owner, whose encoder follows the frames' size.
	scale_from: Option<(u32, u32)>,
}

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		self,
		runtime: tokio::runtime::Handle,
		frames: FrameHub,
		socket: Arc<UdpGsoSocket>,
		client_rx: watch::Receiver<ClientEndpoint>,
		send_log: Arc<congestion::SendLog>,
		last_send_tx: watch::Sender<tokio::time::Instant>,
		pacer: pacing::Pacer,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<ReferenceRequest>,
		reset_request_rx: broadcast::Receiver<StreamReset>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		mut start: StartWaiter,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
		rate_rx: mpsc::UnboundedReceiver<StreamChange>,
	) {
		tracing::debug!("Starting video pipeline.");

		// Trigger session shutdown if we exit unexpectedly.
		let _session_stop_token =
			stop_session_manager.trigger_shutdown_token(SessionShutdownReason::VideoEncoderStopped);
		let _delay_stop = stop_session_manager.delay_shutdown_token();

		// Wait for the start signal before entering the encode loop.
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("Failed to build tokio runtime for video pipeline");
		if !rt.block_on(start.wait(&stop_session_manager)) {
			tracing::debug!("Video pipeline stopped before start signal.");
			return;
		}

		// Create the encoder.
		let (context, encoder) = match self.create_encoder() {
			Ok(result) => result,
			Err(e) => {
				tracing::error!("Failed to create video encoder: {e}");
				return;
			},
		};

		// Stats readers learn the stream's parameters before its first frame, and that it ended
		// once its last frame is sent, however the loop exits. The session doesn't finish stopping
		// until this thread is done, so the next stream starts after this one has stopped.
		stats_tx.started(StreamInfo::from(&self.context));
		let _stopped = StreamStoppedOnDrop(stats_tx.clone());

		// Start the capture and encoding loop.
		let requests = Requests {
			key_frames: idr_frame_request_rx,
			references: invalidate_request_rx,
			resets: reset_request_rx,
			changes: rate_rx,
		};
		let (consumer, encoded) = self.spawn_consumer(
			&runtime,
			socket,
			client_rx,
			send_log,
			last_send_tx,
			pacer,
			stop_session_manager.clone(),
			idr_tx,
			stats_tx,
			sink,
		);
		let result = EncodeLoop::new(&self, context, encoder, requests, encoded, hdr_metadata_tx)
			.run(frames, &stop_session_manager);
		// The loop dropped its end: wait until the consumer sent the packets that remain. This
		// runs on a plain OS thread outside the runtime, so block on the task handle.
		if result.is_ok()
			&& let Err(e) = runtime.block_on(consumer)
		{
			tracing::warn!("Packet consumer task panicked: {e:?}");
		}
		if let Err(e) = result {
			tracing::error!("Video encoding loop failed: {e}");
		}

		tracing::debug!("Video pipeline stopped.");
	}

	/// Start the consumer, which awaits each encoded frame, packetizes it and sends it.
	///
	/// The encoder is asynchronous: each `submit()` returns a future that resolves with that
	/// frame's packet once the GPU finishes. The encoding loop hands each future with its frame's
	/// context to the consumer, in submission order, so packets go out as soon as the GPU
	/// finishes, independent of the loop's cadence.
	#[allow(clippy::too_many_arguments)]
	fn spawn_consumer(
		&self,
		runtime: &tokio::runtime::Handle,
		socket: Arc<UdpGsoSocket>,
		client_rx: watch::Receiver<ClientEndpoint>,
		send_log: Arc<congestion::SendLog>,
		last_send_tx: watch::Sender<tokio::time::Instant>,
		pacer: pacing::Pacer,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		idr_tx: broadcast::Sender<()>,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
	) -> (tokio::task::JoinHandle<()>, EncodedFrames) {
		let ctx = &self.context;
		let mut packetizer = Packetizer::new(ctx.encrypt_video, self.keys_rx.clone());
		packetizer.warm_up(self.live.fec_percentage(), ctx.minimum_fec_packets);
		let in_flight = Arc::new(AtomicUsize::new(0));
		let packetizing_or_sending = Arc::new(AtomicBool::new(false));
		// Sized just above the gate on `in_flight`, so it never blocks the producer: that gate
		// governs admission, not the channel filling.
		let (messages, message_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT + 2);
		let (light, light_rx) = watch::channel(None);
		let encoded = EncodedFrames {
			messages,
			in_flight: in_flight.clone(),
			packetizing_or_sending: packetizing_or_sending.clone(),
			light,
		};
		// Pure async work with no blocking GPU calls, so it runs as a task on the main runtime.
		// Only the capture and encode loop needs a real thread, as it blocks on the frame channel
		// and the Vulkan submit path.
		let consumer = runtime.spawn(run_packet_consumer(
			message_rx,
			socket,
			client_rx,
			send_log,
			last_send_tx,
			pacer,
			stop_session_manager,
			stats_tx,
			in_flight,
			packetizing_or_sending,
			idr_tx,
			packetizer,
			ctx.clone(),
			self.live.clone(),
			self.config.clone(),
			sink,
			light_rx,
			if self.scale_from.is_some() { "guest" } else { "owner" },
		));
		(consumer, encoded)
	}

	fn create_encoder(&self) -> Result<(VideoContext, StreamEncoder), String> {
		// A new video context (its own device) on the process-wide instance (see
		// `crate::gpu`).
		let context = self
			.gpu
			.video_context()
			.map_err(|e| format!("Failed to create video context: {e}"))?;
		let encoder = self.new_encoder(
			context.clone(),
			Shape::of(&self.context),
			self.scale_from,
			self.context.packet_size,
		)?;
		Ok((context, encoder))
	}

	/// The frames as the encoder sees them: in `format`, holding `color`, and, for a stream
	/// that scales, of `size`.
	fn rgb_source(&self, format: RgbFormat, color: ColorSpec, size: Option<(u32, u32)>) -> RgbSource {
		let rgb = RgbSource::new(format, color);
		match (self.scale_from, size) {
			(Some(_), Some((width, height))) => rgb.with_size(width, height),
			_ => rgb,
		}
	}

	/// An encoder for a stream of `shape`, at the launch's bitrate, for frames of
	/// `source_size` when it scales, that go out in packets of `packet_size`. It is made for the
	/// highest bitrate the client may set, as its bitrate can never go over that one.
	fn new_encoder(
		&self,
		context: VideoContext,
		shape: Shape,
		source_size: Option<(u32, u32)>,
		packet_size: usize,
	) -> Result<StreamEncoder, String> {
		let ctx = &self.context;

		// Convert our video format to pixelforge's codec.
		let codec = match ctx.video_format {
			VideoFormat::H264 => Codec::H264,
			VideoFormat::Hevc => Codec::H265,
			VideoFormat::Av1 => Codec::AV1,
			VideoFormat::PyroWave => return self.create_pyrowave(context, shape, source_size, packet_size),
		};

		// Convert pixel format.
		let pixel_format = match ctx.chroma_sampling_type {
			VideoChromaSampling::Yuv420 => ChromaFormat::Yuv420,
			VideoChromaSampling::Yuv444 => ChromaFormat::Yuv444,
		};

		// Convert bit depth based on dynamic range.
		let bit_depth = match ctx.dynamic_range {
			VideoDynamicRange::Sdr => pixelforge::BitDepth::Eight,
			VideoDynamicRange::Hdr => pixelforge::BitDepth::Ten,
		};

		// The stream's colour, and the RGB frames the compositor hands over. The
		// frames' real format and colour space are only known per frame; the
		// encoding loop reconfigures the encoder to them as they arrive.
		let (source, color) = session_colors(ctx.dynamic_range, ctx.hdr_format, ctx.full_range, ctx.rec601);

		// The FEC share of the launch plays no part in the peak.
		let fec = self.config.fec_percentage;
		let peak = ctx.budget(fec, fec).peak_encoder_bps().max(ctx.bitrate) as u32;

		// Create encode configuration.
		let config = match codec {
			Codec::H264 => EncodeConfig::h264(shape.width, shape.height),
			Codec::H265 => EncodeConfig::h265(shape.width, shape.height),
			Codec::AV1 => EncodeConfig::av1(shape.width, shape.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(pixel_format)
		.with_bit_depth(bit_depth)
		.with_source(Source::Rgb(self.rgb_source(RgbFormat::BGRx, source, source_size)))
		.with_color(color)
		// The 1-frame VBV below caps every frame either way.
		.with_rate_control(match self.config.rate_control {
			RateControlMode::Cbr => RateControl::Cbr { bitrate: peak },
			RateControlMode::Vbr => RateControl::Vbr {
				target: peak,
				max: peak,
			},
		})
		.with_frame_rate(shape.fps_millihz, 1000)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		// Each reference predicted from costs encode time (RADV H.264 takes ~75%
		// longer with two than with one); invalidation recovers from the whole
		// window either way.
		.with_active_reference_frames(1)
		// The newest LTR frame the client acknowledged stays outside the window, to recover
		// from a loss that covers all of it.
		.with_acknowledged_references(ctx.acknowledged_references)
		.with_virtual_buffer_size_ms(1_000_000 / shape.fps_millihz.max(1))
		.with_initial_virtual_buffer_size_ms(0);

		let config = if ctx.packed_444 {
			config.with_packed_yuv444()
		} else {
			config
		};

		// Acknowledged references take two more DPB slots, which a large frame at a low level
		// may not have. The stream goes on without them then.
		let encoder = match Encoder::new(context.clone(), config.clone()) {
			Err(e) if config.acknowledged_references => {
				tracing::warn!("Cannot keep acknowledged LTR frames ({e}), recovering from the reference window only.");
				Encoder::new(context.clone(), config.with_acknowledged_references(false))
			},
			result => result,
		};
		// The healthcheck doesn't advertise formats the GPU can't encode, so only a client
		// that requested one anyway should get the "unsupported" hint.
		let encoder = encoder.map_err(|e| {
			let hint = if context.supports_encode_format(codec, pixel_format, bit_depth) {
				""
			} else {
				" (this GPU does not support this format, try disabling YUV 4:4:4 or HDR in the client)"
			};
			format!(
				"Failed to create {codec:?} encoder ({:?}, {:?}): {e}{hint}",
				ctx.chroma_sampling_type, ctx.dynamic_range
			)
		})?;

		let mut encoder = StreamEncoder::Video(encoder);
		encoder
			.set_bitrate(ctx.bitrate as u32)
			.map_err(|e| format!("Failed to set the encoder's bitrate: {e}"))?;
		Ok(encoder)
	}

	/// PyroWave's encoder, for the browser. It is made for the first frame, and again whenever a
	/// frame's format or colour changes.
	fn create_pyrowave(
		&self,
		context: VideoContext,
		shape: Shape,
		source_size: Option<(u32, u32)>,
		packet_size: usize,
	) -> Result<StreamEncoder, String> {
		let ctx = &self.context;
		if !context.supports_pyrowave() {
			return Err("This GPU cannot run PyroWave".to_string());
		}
		let chroma = match ctx.chroma_sampling_type {
			VideoChromaSampling::Yuv420 => PyroWaveChroma::Yuv420,
			VideoChromaSampling::Yuv444 => PyroWaveChroma::Yuv444,
		};
		let (source, color) = session_colors(ctx.dynamic_range, ctx.hdr_format, ctx.full_range, ctx.rec601);
		let mut stream = PyroWaveStream::new(
			context.clone(),
			shape.width,
			shape.height,
			chroma,
			ctx.dynamic_range == VideoDynamicRange::Hdr,
			ctx.bitrate as u64,
			shape.fps_millihz.div_ceil(1000),
			Source::Rgb(self.rgb_source(RgbFormat::BGRx, source, source_size)),
			color,
		);
		if let Some(limit) = pyrowave_frame_limit(ctx, packet_size, self.live.fec_percentage()) {
			stream.limit_frame_bytes(limit);
		}
		Ok(StreamEncoder::PyroWave(stream))
	}

	/// Keep the encoder's frames within what packets of `packet_size` carry, from its next frame on.
	/// Only PyroWave's come near that.
	fn limit_frames(&self, encoder: &mut StreamEncoder, packet_size: usize) {
		if let StreamEncoder::PyroWave(stream) = encoder
			&& let Some(limit) = pyrowave_frame_limit(&self.context, packet_size, self.live.fec_percentage())
		{
			stream.limit_frame_bytes(limit);
		}
	}
}

/// The most bytes a PyroWave frame may have in packets of `packet_size`: a native client takes at
/// most as many packets per frame as its FEC blocks hold.
fn pyrowave_frame_limit(ctx: &VideoStreamContext, packet_size: usize, fec_percentage: u8) -> Option<usize> {
	let capture_time = if ctx.capture_timing { 8 } else { 0 };
	if ctx.fec_gf16 {
		let capacity = gf16::frame_capacity(packet_size - NV_VIDEO_PACKET_SIZE);
		Some(capacity.saturating_sub(8 + capture_time))
	} else if ctx.pyrowave_records {
		Some(packetizer::frame_capacity(packet_size, fec_percentage).saturating_sub(capture_time))
	} else {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::extensions::HdrFormat;
	use crate::session::SessionKeyData;
	use ash::vk;
	use pixelforge::ColorRange;

	const ABGR16161616F: u32 = 0x48344241; // "AB4H"
	const XBGR16161616F: u32 = 0x48344258; // "XB4H"

	#[test]
	fn drm_fourcc_abgr_xbgr_fp16_maps_to_rgba16f() {
		// Regression guard for the XBGR16161616F (XB4H) case: NVIDIA's Wayland
		// WSI emits the X-variant for FP16 scRGB swapchains, and handling only
		// the A-variant caused 16F buffers to fall through to the 8-bit BGRx
		// fallback and produce garbled pixels.
		for fourcc in [ABGR16161616F, XBGR16161616F] {
			let (fmt, vk) = drm_fourcc_to_input(fourcc);
			assert_eq!(fmt, RgbFormat::RGBA16F);
			assert_eq!(vk, vk::Format::R16G16B16A16_SFLOAT);
		}
	}

	#[test]
	fn rec601_is_only_for_sdr_frames() {
		let range = ColorRange::Limited;
		let session = |dynamic_range, rec601| session_colors(dynamic_range, HdrFormat::Pq, false, rec601).1;
		assert_eq!(session(VideoDynamicRange::Sdr, true), StreamColor::Sdr601 { range });
		assert_eq!(session(VideoDynamicRange::Sdr, false), StreamColor::Sdr { range });
		assert_eq!(session(VideoDynamicRange::Hdr, true), StreamColor::Hdr10 { range });

		let frame = |content, always_hdr| frame_colors(content, HdrFormat::Pq, false, true, always_hdr).1;
		assert_eq!(frame(FrameColorSpace::Srgb, false), StreamColor::Sdr601 { range });
		assert_eq!(frame(FrameColorSpace::Srgb, true), StreamColor::Hdr10 { range });
		assert_eq!(frame(FrameColorSpace::Bt2020Pq, false), StreamColor::Hdr10 { range });
		assert_eq!(frame(FrameColorSpace::ScrgbLinear, false), StreamColor::Hdr10 { range });
	}

	#[test]
	fn pyrowave_frames_fit_the_packets_of_their_size() {
		for (pyrowave_records, fec_gf16) in [(true, false), (true, true)] {
			let ctx = VideoStreamContext {
				pyrowave_records,
				fec_gf16,
				packet_size: 1360,
				..Default::default()
			};
			let limit = |packet_size| pyrowave_frame_limit(&ctx, packet_size, 20).unwrap();
			assert!(limit(992) < limit(1360));
			let mut packetizer = Packetizer::new(false, watch::channel(SessionKeyData::new(vec![0; 16], 1)).1);
			let mut packetize = |bytes: usize, size: usize| {
				let data = vec![0u8; bytes];
				let mut sequence = 0;
				if fec_gf16 {
					packetizer.packetize_gf16(&data, FrameType::Key, 0, size, 2, 20, 1, &mut sequence, 0, 0)
				} else {
					packetizer.packetize(&data, FrameType::Key, 0, size, 2, 20, 1, &mut sequence, 0, 0, None)
				}
			};
			assert!(packetize(limit(1360), 1360).is_ok());
			assert!(packetize(limit(992), 992).is_ok());
			// A frame at the limit of the larger size does not go into the smaller packets. With the
			// usual FEC it can, at the cost of its FEC.
			if fec_gf16 {
				assert!(packetize(limit(1360), 992).is_err());
			}
		}
		assert_eq!(pyrowave_frame_limit(&VideoStreamContext::default(), 1360, 20), None);
	}

	#[test]
	fn drm_fourcc_unknown_falls_back_to_bgrx() {
		// Anything outside the known set must fall back to the 8-bit BGRx
		// assumption — matches the `_ =>` arm in the production match.
		let (fmt, vk) = drm_fourcc_to_input(0xDEADBEEF);
		assert_eq!(fmt, RgbFormat::BGRx);
		assert_eq!(vk, vk::Format::B8G8R8A8_UNORM);
	}

	#[tokio::test]
	async fn udp_shard_sink_cancels_on_reset_epoch() {
		use super::{ClientEndpoint, ShardSink, SinkCancelReason, UdpGsoSocket, UdpShardSink};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use tokio::sync::watch;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let (client_tx, mut client_rx) = watch::channel(ClientEndpoint {
			addr: Some(receiver.local_addr().unwrap()),
			reset_epoch: 1,
		});
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let mut last_send_warn = None;
		let send_log = super::congestion::SendLog::new();
		let mut pacer = super::pacing::Pacer::new(None, true);
		let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
		let mut sink = UdpShardSink::new(
			&socket,
			&mut client_rx,
			&stop,
			0,
			&mut last_send_warn,
			&send_log,
			false,
			&mut pacer,
			None,
			0,
			&last_send_tx,
		);

		let result = sink.send_shards(&[0u8; 64], 64).await;
		assert!(result.is_err());
		assert_eq!(sink.cancel_reason, Some(SinkCancelReason::Reset));
		drop(client_tx);
	}

	#[tokio::test]
	async fn udp_shard_sink_cancels_mid_slice_on_epoch_advance() {
		use super::{
			ClientEndpoint, FrameType, InFlightGuard, Packetizer, ShardSliceSender, SinkCancelReason, UdpShardSink,
		};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use std::net::SocketAddr;
		use std::sync::Arc;
		use std::sync::atomic::{AtomicUsize, Ordering};
		use tokio::sync::{Notify, watch};

		struct GatedSliceSender {
			shards_per_chunk: usize,
			chunks_sent: Arc<AtomicUsize>,
			entered_mid_slice: Arc<Notify>,
			gate: Arc<Notify>,
		}

		impl ShardSliceSender for GatedSliceSender {
			async fn send_slice(&self, bytes: &[u8], shard_size: usize, _addr: SocketAddr) -> u32 {
				let chunk_bytes = self.shards_per_chunk * shard_size;
				for (idx, _chunk) in bytes.chunks(chunk_bytes).enumerate() {
					if idx == 1 {
						self.entered_mid_slice.notify_one();
						self.gate.notified().await;
					}
					self.chunks_sent.fetch_add(1, Ordering::SeqCst);
				}
				0
			}
		}

		let old_addr: SocketAddr = "127.0.0.1:47998".parse().unwrap();
		let new_addr: SocketAddr = "127.0.0.1:47999".parse().unwrap();
		let (client_tx, mut client_rx) = watch::channel(ClientEndpoint {
			addr: Some(old_addr),
			reset_epoch: 0,
		});
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let in_flight = Arc::new(AtomicUsize::new(1));
		let chunks_sent = Arc::new(AtomicUsize::new(0));
		let entered_mid_slice = Arc::new(Notify::new());
		let gate = Arc::new(Notify::new());

		let (_, keys_rx) = watch::channel(crate::session::SessionKeyData::new(vec![0x42; 16], 1));
		let mut packetizer = Packetizer::new(false, keys_rx);

		let task = tokio::spawn({
			let in_flight = in_flight.clone();
			let chunks_sent = chunks_sent.clone();
			let entered_mid_slice = entered_mid_slice.clone();
			let gate = gate.clone();
			async move {
				let _in_flight_slot = InFlightGuard(in_flight);
				let sender = GatedSliceSender {
					shards_per_chunk: 2,
					chunks_sent,
					entered_mid_slice,
					gate,
				};
				let mut last_send_warn = None;
				let send_log = super::congestion::SendLog::new();
				let mut pacer = super::pacing::Pacer::new(None, true);
				let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
				let mut sink = UdpShardSink::new(
					&sender,
					&mut client_rx,
					&stop,
					0,
					&mut last_send_warn,
					&send_log,
					false,
					&mut pacer,
					None,
					0,
					&last_send_tx,
				);
				// Large enough for multiple data chunks (and parity shards) so
				// the first `send_slice` suspends after chunk 0.
				let payload = vec![0xAB; 2000];
				let mut seq = 1u32;
				let result = packetizer
					.packetize_streaming(
						&payload,
						FrameType::Recovery,
						0,
						200,
						2,
						20,
						1,
						&mut seq,
						0,
						0,
						None,
						&mut sink,
					)
					.await;
				assert!(result.is_err());
				assert_eq!(sink.cancel_reason, Some(SinkCancelReason::Reset));
			}
		});

		tokio::time::timeout(std::time::Duration::from_secs(1), entered_mid_slice.notified())
			.await
			.expect("send_slice did not reach mid-slice gate");
		assert_eq!(chunks_sent.load(Ordering::SeqCst), 1);
		assert_eq!(in_flight.load(Ordering::SeqCst), 1);

		// Publish a resume with a new epoch while `send_slice` is blocked on
		// `gate` (intentionally never notified).
		client_tx.send_replace(ClientEndpoint {
			addr: Some(new_addr),
			reset_epoch: 1,
		});

		tokio::time::timeout(std::time::Duration::from_secs(1), task)
			.await
			.expect("blocked send_slice was not cancelled on epoch advance")
			.unwrap();
		assert_eq!(in_flight.load(Ordering::SeqCst), 0);
		assert_eq!(chunks_sent.load(Ordering::SeqCst), 1);
		drop(gate);
	}

	#[tokio::test]
	async fn udp_shard_sink_cancels_on_shutdown() {
		use super::{ClientEndpoint, ShardSink, SinkCancelReason, UdpGsoSocket, UdpShardSink};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use tokio::sync::watch;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let (_client_tx, mut client_rx) = watch::channel(ClientEndpoint {
			addr: Some(receiver.local_addr().unwrap()),
			reset_epoch: 0,
		});
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
		let mut last_send_warn = None;
		let send_log = super::congestion::SendLog::new();
		let mut pacer = super::pacing::Pacer::new(None, true);
		let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
		let mut sink = UdpShardSink::new(
			&socket,
			&mut client_rx,
			&stop,
			0,
			&mut last_send_warn,
			&send_log,
			false,
			&mut pacer,
			None,
			0,
			&last_send_tx,
		);

		let result = sink.send_shards(&[0u8; 64], 64).await;
		assert!(result.is_err());
		assert_eq!(sink.cancel_reason, Some(SinkCancelReason::Shutdown));
	}

	#[tokio::test]
	async fn udp_shard_sink_pins_destination_port_across_data_and_parity_until_next_frame() {
		use super::{ClientEndpoint, FrameType, Packetizer, ShardSliceSender, UdpShardSink};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use std::net::SocketAddr;
		use std::sync::Mutex;
		use tokio::sync::watch;

		struct PortSwitchingSender {
			client_tx: watch::Sender<ClientEndpoint>,
			next_addr: SocketAddr,
			recorded: Mutex<Vec<SocketAddr>>,
		}

		impl ShardSliceSender for PortSwitchingSender {
			async fn send_slice(&self, _bytes: &[u8], _shard_size: usize, addr: SocketAddr) -> u32 {
				let mut recorded = self.recorded.lock().unwrap();
				recorded.push(addr);
				// Simulate an ordinary same-epoch PING changing the client port
				// between frame 1's data shards and parity shards.
				if recorded.len() == 1 {
					self.client_tx.send_replace(ClientEndpoint {
						addr: Some(self.next_addr),
						reset_epoch: 0,
					});
				}
				0
			}
		}

		let port_a: SocketAddr = "127.0.0.1:47998".parse().unwrap();
		let port_b: SocketAddr = "127.0.0.1:47999".parse().unwrap();
		let (client_tx, mut client_rx) = watch::channel(ClientEndpoint {
			addr: Some(port_a),
			reset_epoch: 0,
		});
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let sender = PortSwitchingSender {
			client_tx,
			next_addr: port_b,
			recorded: Mutex::new(Vec::new()),
		};
		let (_, keys_rx) = watch::channel(crate::session::SessionKeyData::new(vec![0x42; 16], 1));
		let mut packetizer = Packetizer::new(false, keys_rx);
		let mut last_send_warn = None;
		let send_log = super::congestion::SendLog::new();
		let mut pacer = super::pacing::Pacer::new(None, true);
		let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
		let payload = vec![0xAB; 4096];
		let mut seq = 1u32;

		// Frame 1: data and parity must both go to port_a even though a
		// same-epoch PING updated the endpoint to port_b after the data slice.
		let mut sink1 = UdpShardSink::new(
			&sender,
			&mut client_rx,
			&stop,
			0,
			&mut last_send_warn,
			&send_log,
			false,
			&mut pacer,
			None,
			0,
			&last_send_tx,
		);
		packetizer
			.packetize_streaming(
				&payload,
				FrameType::Predicted,
				0,
				1392,
				2,
				20,
				1,
				&mut seq,
				0,
				0,
				None,
				&mut sink1,
			)
			.await
			.unwrap();
		assert_eq!(*sender.recorded.lock().unwrap(), vec![port_a, port_a]);

		// Frame 2: the same-epoch port change takes effect on the next frame.
		let mut sink2 = UdpShardSink::new(
			&sender,
			&mut client_rx,
			&stop,
			0,
			&mut last_send_warn,
			&send_log,
			false,
			&mut pacer,
			None,
			0,
			&last_send_tx,
		);
		packetizer
			.packetize_streaming(
				&payload,
				FrameType::Predicted,
				0,
				1392,
				2,
				20,
				2,
				&mut seq,
				1500,
				0,
				None,
				&mut sink2,
			)
			.await
			.unwrap();
		assert_eq!(*sender.recorded.lock().unwrap(), vec![port_a, port_a, port_b, port_b]);
	}

	#[tokio::test]
	async fn udp_shard_sink_pins_none_destination_until_next_frame_after_first_ping() {
		use super::{ClientEndpoint, FrameType, Packetizer, ShardSink, ShardSliceSender, UdpShardSink};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use std::net::SocketAddr;
		use std::sync::Mutex;
		use tokio::sync::watch;

		struct RecordingSender {
			recorded: Mutex<Vec<SocketAddr>>,
		}

		impl ShardSliceSender for RecordingSender {
			async fn send_slice(&self, _bytes: &[u8], _shard_size: usize, addr: SocketAddr) -> u32 {
				self.recorded.lock().unwrap().push(addr);
				0
			}
		}

		struct PingAfterFirstSlice<'a, S> {
			inner: UdpShardSink<'a, S>,
			client_tx: &'a watch::Sender<ClientEndpoint>,
			first_addr: SocketAddr,
			calls: usize,
		}

		impl<S: ShardSliceSender> ShardSink for PingAfterFirstSlice<'_, S> {
			async fn send_shards(&mut self, bytes: &[u8], shard_size: usize) -> Result<(), ()> {
				self.calls += 1;
				let res = self.inner.send_shards(bytes, shard_size).await;
				// Simulate the first PING arriving between data and parity shards
				// on the same epoch while the frame started with `addr == None`.
				if self.calls == 1 {
					self.client_tx.send_replace(ClientEndpoint {
						addr: Some(self.first_addr),
						reset_epoch: 0,
					});
				}
				res
			}
		}

		let first_addr: SocketAddr = "127.0.0.1:47998".parse().unwrap();
		let (client_tx, mut client_rx) = watch::channel(ClientEndpoint::default());
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let sender = RecordingSender {
			recorded: Mutex::new(Vec::new()),
		};
		let (_, keys_rx) = watch::channel(crate::session::SessionKeyData::new(vec![0x42; 16], 1));
		let mut packetizer = Packetizer::new(false, keys_rx);
		let mut last_send_warn = None;
		let send_log = super::congestion::SendLog::new();
		let mut pacer = super::pacing::Pacer::new(None, true);
		let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
		let payload = vec![0xAB; 4096];
		let mut seq = 1u32;

		// Frame 1 starts with `addr == None`; parity must not be delivered alone
		// after the first PING arrives between data and parity.
		let mut sink1 = PingAfterFirstSlice {
			inner: UdpShardSink::new(
				&sender,
				&mut client_rx,
				&stop,
				0,
				&mut last_send_warn,
				&send_log,
				false,
				&mut pacer,
				None,
				0,
				&last_send_tx,
			),
			client_tx: &client_tx,
			first_addr,
			calls: 0,
		};
		packetizer
			.packetize_streaming(
				&payload,
				FrameType::Predicted,
				0,
				1392,
				2,
				20,
				1,
				&mut seq,
				0,
				0,
				None,
				&mut sink1,
			)
			.await
			.unwrap();
		assert_eq!(sink1.calls, 2);
		assert!(sender.recorded.lock().unwrap().is_empty());

		// Frame 2 snapshots the newly arrived address and delivers both data and parity.
		let mut sink2 = UdpShardSink::new(
			&sender,
			&mut client_rx,
			&stop,
			0,
			&mut last_send_warn,
			&send_log,
			false,
			&mut pacer,
			None,
			0,
			&last_send_tx,
		);
		packetizer
			.packetize_streaming(
				&payload,
				FrameType::Predicted,
				0,
				1392,
				2,
				20,
				2,
				&mut seq,
				1500,
				0,
				None,
				&mut sink2,
			)
			.await
			.unwrap();
		assert_eq!(*sender.recorded.lock().unwrap(), vec![first_addr, first_addr]);
	}

	fn test_frame_message(payload: Vec<u8>) -> super::ConsumerMessage {
		use super::encoder::{EncodedPacket, PendingPacket};
		use super::{ConsumerMessage, FrameContext};

		let now = std::time::Instant::now();
		ConsumerMessage::Frame(
			FrameContext {
				created_at: now,
				sequence: None,
				channel_wait: std::time::Duration::ZERO,
				import: std::time::Duration::ZERO,
				convert: std::time::Duration::ZERO,
				submit: std::time::Duration::ZERO,
				submitted_at: now,
				inject_hdr: false,
				hdr_metadata: None,
				content: None,
			},
			PendingPacket::Ready(Box::new(EncodedPacket {
				data: payload,
				key_frame: false,
				recovery_frame: false,
				long_term: false,
				gpu_time: None,
				wall_latency: std::time::Duration::ZERO,
			})),
		)
	}

	#[tokio::test]
	async fn a_reset_changes_the_packet_size_with_the_frame_numbers() {
		let ctx = VideoStreamContext {
			packet_size: 992,
			fps_millihz: 60_000,
			minimum_fec_packets: 2,
			..Default::default()
		};
		let in_flight = Arc::new(AtomicUsize::new(0));
		let (messages, message_rx) = mpsc::channel(16);

		// Each frame starts with a data slice. Observe the wire headers after
		// packetization, including the first packet after each queued reset.
		#[derive(Default)]
		struct Capture(std::sync::Mutex<Vec<(u32, usize, u16)>>);
		impl ShardSliceSender for Capture {
			async fn send_slice(&self, bytes: &[u8], size: usize, _: std::net::SocketAddr) -> u32 {
				// Only the first shard of block zero starts the frame.
				let fec_info = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
				let shard_index = (fec_info >> 12) & 0x3ff;
				let block_index = (bytes[27] >> 4) & 3;
				if block_index == 0 && shard_index == 0 {
					let frame = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
					let sequence = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
					self.0.lock().unwrap().push((frame, size, sequence));
				}
				0
			}
		}
		let sender = Arc::new(Capture::default());
		let (_client, client_rx) = watch::channel(ClientEndpoint {
			addr: Some("127.0.0.1:47998".parse().unwrap()),
			reset_epoch: 0,
		});
		let keys = watch::channel(SessionKeyData::new(vec![0; 16], 1)).1;
		let (_sink, sink_rx) = watch::channel(VideoSink::GameStream);
		let (_light, light_rx) = watch::channel(None);
		let frame = || {
			in_flight.fetch_add(1, Ordering::Relaxed);
			test_frame_message(vec![7; 5000])
		};
		let reset = |epoch, packet_size| ConsumerMessage::ResetCounters(StreamReset { epoch, packet_size });
		// Queued at once, so the frames before a reset are still waiting when it comes.
		for message in [
			frame(),
			frame(),
			reset(1, 1360),
			frame(),
			frame(),
			reset(2, 992),
			frame(),
		] {
			messages.try_send(message).ok().unwrap();
		}
		drop(messages);
		run_packet_consumer(
			message_rx,
			sender.clone(),
			client_rx,
			Arc::new(congestion::SendLog::new()),
			watch::channel(tokio::time::Instant::now()).0,
			pacing::Pacer::new(None, true),
			ShutdownManager::new(),
			StatsSender::new(1),
			in_flight,
			Arc::new(AtomicBool::new(false)),
			broadcast::channel(1).0,
			Packetizer::new(false, keys),
			ctx,
			Arc::new(LiveVideo::new(20)),
			VideoStreamConfig::default(),
			sink_rx,
			light_rx,
			"owner",
		)
		.await;
		let frames = sender.0.lock().unwrap();
		let sizes: Vec<_> = frames.iter().map(|&(frame, size, _)| (frame, size)).collect();
		assert_eq!(sizes, [(1, 1008), (2, 1008), (1, 1376), (2, 1376), (1, 1008)]);
		assert_eq!(frames[2].2, frames[0].2);
		assert_eq!(frames[4].2, frames[0].2);
	}

	#[tokio::test]
	async fn consumer_releases_in_flight_slot_before_send_and_queues_behind_stalled_send() {
		use super::{
			ClientEndpoint, MAX_FRAMES_IN_FLIGHT, Packetizer, ShardSliceSender, StatsSender, VideoSink,
			VideoStreamConfig, VideoStreamContext, run_packet_consumer,
		};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use std::net::SocketAddr;
		use std::sync::Arc;
		use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
		use tokio::sync::{Notify, broadcast, mpsc, watch};

		struct StallOnSecondSliceSender {
			calls: AtomicUsize,
			entered_final: Notify,
			release_final: Notify,
		}

		impl ShardSliceSender for StallOnSecondSliceSender {
			async fn send_slice(&self, _bytes: &[u8], _shard_size: usize, _addr: SocketAddr) -> u32 {
				let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
				if call == 2 {
					self.entered_final.notify_one();
					self.release_final.notified().await;
				}
				0
			}
		}

		let make_consumer_args = || {
			let addr: SocketAddr = "127.0.0.1:47998".parse().unwrap();
			let (client_tx, client_rx) = watch::channel(ClientEndpoint {
				addr: Some(addr),
				reset_epoch: 0,
			});
			let stop = ShutdownManager::<SessionShutdownReason>::new();
			let stats_tx = StatsSender::new(16);
			let in_flight = Arc::new(AtomicUsize::new(0));
			let busy = Arc::new(AtomicBool::new(false));
			let (idr_tx, _idr_rx) = broadcast::channel(4);
			let (_, keys_rx) = watch::channel(crate::session::SessionKeyData::new(vec![0x42; 16], 1));
			let packetizer = Packetizer::new(false, keys_rx);
			let ctx = VideoStreamContext {
				fps: 60,
				fps_millihz: 60_000,
				packet_size: 1392,
				minimum_fec_packets: 2,
				..Default::default()
			};
			let config = VideoStreamConfig {
				fec_percentage: 20,
				log_frame_spikes: false,
				..Default::default()
			};
			let live = Arc::new(super::LiveVideo::new(20));
			let send_log = Arc::new(super::congestion::SendLog::new());
			let (last_send_tx, _last_send_rx) = watch::channel(tokio::time::Instant::now());
			let (_light_tx, light_rx) = watch::channel(None);
			let (_sink_tx, sink_rx) = watch::channel(VideoSink::GameStream);
			let (ctx_tx, ctx_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT + 2);
			(
				client_tx,
				client_rx,
				send_log,
				last_send_tx,
				stop,
				stats_tx,
				in_flight,
				busy,
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				ctx_tx,
				ctx_rx,
			)
		};

		// Case 1: stall the final parity send of frame 1 through the real consumer.
		// Frame 1 has already released its slot before sending (matching upstream's
		// dequeue-release policy), while up to MAX_FRAMES_IN_FLIGHT queued frames
		// behind it hold their slots and close the gate until the stall drains.
		{
			let (
				_client_tx,
				client_rx,
				send_log,
				last_send_tx,
				stop,
				stats_tx,
				in_flight,
				busy,
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				ctx_tx,
				ctx_rx,
			) = make_consumer_args();
			let sender = Arc::new(StallOnSecondSliceSender {
				calls: AtomicUsize::new(0),
				entered_final: Notify::new(),
				release_final: Notify::new(),
			});
			let consumer = tokio::spawn(run_packet_consumer(
				ctx_rx,
				sender.clone(),
				client_rx,
				send_log,
				last_send_tx,
				super::pacing::Pacer::new(None, true),
				stop,
				stats_tx,
				in_flight.clone(),
				busy.clone(),
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				"owner",
			));

			in_flight.fetch_add(1, Ordering::SeqCst);
			ctx_tx.send(test_frame_message(vec![0xAB; 4096])).await.unwrap();

			tokio::time::timeout(std::time::Duration::from_secs(1), sender.entered_final.notified())
				.await
				.expect("consumer did not reach stalled final parity send");
			assert_eq!(in_flight.load(Ordering::SeqCst), 0);
			assert!(busy.load(Ordering::SeqCst));

			// Queue MAX_FRAMES_IN_FLIGHT frames behind the stalled send; each keeps
			// its slot until the consumer takes it, closing the drop gate.
			for _ in 0..MAX_FRAMES_IN_FLIGHT {
				assert!(in_flight.load(Ordering::SeqCst) < MAX_FRAMES_IN_FLIGHT);
				in_flight.fetch_add(1, Ordering::SeqCst);
				ctx_tx.send(test_frame_message(vec![0xAB; 4096])).await.unwrap();
			}
			assert_eq!(in_flight.load(Ordering::SeqCst), MAX_FRAMES_IN_FLIGHT);

			// Release the stall and close the channel so all frames drain and release slots.
			sender.release_final.notify_one();
			drop(ctx_tx);
			tokio::time::timeout(std::time::Duration::from_secs(1), consumer)
				.await
				.expect("consumer did not finish after stall release")
				.unwrap();
			assert_eq!(in_flight.load(Ordering::SeqCst), 0);
			assert!(!busy.load(Ordering::SeqCst));
			assert_eq!(sender.calls.load(Ordering::SeqCst), (1 + MAX_FRAMES_IN_FLIGHT) * 2);
		}

		// Case 2: stall the final parity send with MAX_FRAMES_IN_FLIGHT frames queued
		// behind it and cancel via reset-epoch advance; all queued stale frames must
		// be skipped and every slot released.
		{
			let (
				client_tx,
				client_rx,
				send_log,
				last_send_tx,
				stop,
				stats_tx,
				in_flight,
				busy,
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				ctx_tx,
				ctx_rx,
			) = make_consumer_args();
			let sender = Arc::new(StallOnSecondSliceSender {
				calls: AtomicUsize::new(0),
				entered_final: Notify::new(),
				release_final: Notify::new(),
			});
			let consumer = tokio::spawn(run_packet_consumer(
				ctx_rx,
				sender.clone(),
				client_rx,
				send_log,
				last_send_tx,
				super::pacing::Pacer::new(None, true),
				stop,
				stats_tx,
				in_flight.clone(),
				busy.clone(),
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				"owner",
			));

			for _ in 0..=MAX_FRAMES_IN_FLIGHT {
				in_flight.fetch_add(1, Ordering::SeqCst);
				ctx_tx.send(test_frame_message(vec![0xAB; 4096])).await.unwrap();
			}
			tokio::time::timeout(std::time::Duration::from_secs(1), sender.entered_final.notified())
				.await
				.expect("consumer did not reach stalled final parity send");
			assert_eq!(in_flight.load(Ordering::SeqCst), MAX_FRAMES_IN_FLIGHT);

			// Advance reset_epoch without releasing the stall gate.
			client_tx.send_modify(|ep| ep.reset_epoch = 1);
			drop(ctx_tx);
			tokio::time::timeout(std::time::Duration::from_secs(1), consumer)
				.await
				.expect("consumer did not cancel stalled send on reset")
				.unwrap();
			assert_eq!(in_flight.load(Ordering::SeqCst), 0);
			assert!(!busy.load(Ordering::SeqCst));
			assert_eq!(sender.calls.load(Ordering::SeqCst), 2);
		}

		// Case 3: stall the final parity send and cancel via session shutdown;
		// the consumer exits promptly and clears busy.
		{
			let (
				_client_tx,
				client_rx,
				send_log,
				last_send_tx,
				stop,
				stats_tx,
				in_flight,
				busy,
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				ctx_tx,
				ctx_rx,
			) = make_consumer_args();
			let sender = Arc::new(StallOnSecondSliceSender {
				calls: AtomicUsize::new(0),
				entered_final: Notify::new(),
				release_final: Notify::new(),
			});
			let consumer = tokio::spawn(run_packet_consumer(
				ctx_rx,
				sender.clone(),
				client_rx,
				send_log,
				last_send_tx,
				super::pacing::Pacer::new(None, true),
				stop.clone(),
				stats_tx,
				in_flight.clone(),
				busy.clone(),
				idr_tx,
				packetizer,
				ctx,
				live,
				config,
				sink_rx,
				light_rx,
				"owner",
			));

			in_flight.fetch_add(1, Ordering::SeqCst);
			ctx_tx.send(test_frame_message(vec![0xAB; 4096])).await.unwrap();
			tokio::time::timeout(std::time::Duration::from_secs(1), sender.entered_final.notified())
				.await
				.expect("consumer did not reach stalled final parity send");
			assert_eq!(in_flight.load(Ordering::SeqCst), 0);
			assert!(busy.load(Ordering::SeqCst));

			stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
			tokio::time::timeout(std::time::Duration::from_secs(1), consumer)
				.await
				.expect("consumer did not exit on shutdown while stalled")
				.unwrap();
			assert_eq!(in_flight.load(Ordering::SeqCst), 0);
			assert!(!busy.load(Ordering::SeqCst));
		}
	}

	#[tokio::test]
	async fn browser_sink_backpressure_and_reset_cancellation() {
		use super::{ClientEndpoint, EncodedFrame, InFlightGuard, SinkCancelReason, send_to_browser};
		use crate::session::manager::SessionShutdownReason;
		use async_shutdown::ShutdownManager;
		use std::sync::Arc;
		use std::sync::atomic::{AtomicUsize, Ordering};
		use tokio::sync::{mpsc, watch};

		let (browser_tx, mut browser_rx) = mpsc::channel::<EncodedFrame>(1);
		let (client_tx, mut client_rx) = watch::channel(ClientEndpoint::default());
		let stop = ShutdownManager::<SessionShutdownReason>::new();

		// Fill the single-slot browser channel with a recovery frame.
		let frame1 = EncodedFrame {
			data: vec![1, 2, 3],
			key_frame: false,
			recovery: true,
			frame_number: 1,
			captured_at: std::time::Instant::now(),
		};
		assert_eq!(
			send_to_browser(&browser_tx, frame1, &mut client_rx, &stop, 0).await,
			Ok(true)
		);

		// A second frame blocks on channel backpressure while holding InFlightGuard,
		// and cancels cleanly if reset_epoch advances.
		let in_flight = Arc::new(AtomicUsize::new(1));
		let blocked = tokio::spawn({
			let browser_tx = browser_tx.clone();
			let mut client_rx = client_rx.clone();
			let stop = stop.clone();
			let in_flight = in_flight.clone();
			async move {
				let _guard = InFlightGuard(in_flight);
				let frame2 = EncodedFrame {
					data: vec![4, 5, 6],
					key_frame: false,
					recovery: false,
					frame_number: 2,
					captured_at: std::time::Instant::now(),
				};
				send_to_browser(&browser_tx, frame2, &mut client_rx, &stop, 0).await
			}
		});

		tokio::task::yield_now().await;
		assert_eq!(in_flight.load(Ordering::SeqCst), 1);

		client_tx.send_modify(|ep| ep.reset_epoch = 1);
		let res = tokio::time::timeout(std::time::Duration::from_secs(1), blocked)
			.await
			.expect("blocked browser send was not cancelled on reset")
			.unwrap();
		assert_eq!(res, Err(SinkCancelReason::Reset));
		assert_eq!(in_flight.load(Ordering::SeqCst), 0);

		let delivered = browser_rx.recv().await.unwrap();
		assert_eq!(delivered.frame_number, 1);
		assert!(delivered.recovery);
		assert_eq!(delivered.data, vec![1, 2, 3]);
	}
}
