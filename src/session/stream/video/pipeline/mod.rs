//! Video encoding and streaming pipeline.
//!
//! This module handles video encoding with pixelforge
//! and packetization for network transmission.

mod dmabuf;
mod fence;
mod hdr_sei;

use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use ash::vk;
use async_shutdown::ShutdownManager;
use smithay::backend::allocator::Buffer;
use tokio::sync::{broadcast, mpsc, watch};

use crate::session::SessionKeysReceiver;
use crate::session::compositor::CompositorFrames;
use crate::session::compositor::frame::{FrameColorSpace, HdrMetadata, HdrModeState, color_space, hdr_metadata};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartWaiter;

use crate::session::stream::video::packetizer::Packetizer;
use crate::session::stream::video::shard_batch::ShardBatch;
use crate::session::stream::video::{
	FrameStats, VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoStreamConfig, VideoStreamContext,
};

pub(crate) use dmabuf::KcmpProbe;
use dmabuf::{DmaBufImporter, DmaBufPlane};

use pixelforge::{
	ChromaFormat, Codec, ColorRange, ColorSpec, EncodeConfig, EncodeFuture, Encoder, EncoderTuningMode, Frame,
	PixelForgeError, RateControl, RgbFormat, RgbSource, Source, StreamColor, VideoContext, VideoContextBuilder,
};

/// Maximum number of frames in flight (submitted to the encoder but not yet
/// taken by the network sender) before we start dropping new captures.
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
/// when the sender takes it, before it is written to the socket, so data the
/// socket and the kernel below it still hold isn't counted here; the socket's
/// share is bounded by its send buffer (see `VideoStreamConfig::send_buffer_size`).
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

/// What a session's frames hold and what its stream says, before any frame
/// says otherwise: sRGB as BT.709, or PQ as HDR10.
fn session_colors(dynamic_range: VideoDynamicRange, full_range: bool) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match dynamic_range {
		VideoDynamicRange::Sdr => (ColorSpec::Srgb, StreamColor::Sdr { range }),
		VideoDynamicRange::Hdr => (ColorSpec::Bt2020Pq, StreamColor::Hdr10 { range }),
	}
}

/// What an HDR session's frame holds, and what the stream becomes for it: SDR
/// frames stay BT.709, HDR frames become BT.2020+PQ.
fn frame_colors(frame: FrameColorSpace, full_range: bool) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match frame {
		FrameColorSpace::Srgb => (ColorSpec::Srgb, StreamColor::Sdr { range }),
		FrameColorSpace::Bt2020Pq => (ColorSpec::Bt2020Pq, StreamColor::Hdr10 { range }),
		FrameColorSpace::ScrgbLinear => (ColorSpec::Bt709Linear, StreamColor::Hdr10 { range }),
	}
}

/// Whether the encoder currently writes an HDR10 stream.
fn is_hdr(encoder: &Encoder) -> bool {
	matches!(encoder.config().color, StreamColor::Hdr10 { .. })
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
fn log_latency_summary(samples: &[LatencySample], elapsed: std::time::Duration) {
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
	/// HDR mastering metadata to inject, if any.
	hdr_metadata: Option<HdrMetadata>,
}

/// Message from the encoding thread to the packet consumer thread, in
/// submission order.
enum ConsumerMessage {
	/// A submitted frame's context together with the [`EncodeFuture`] that
	/// resolves with its encoded packet. Awaiting the future yields the packet
	/// for exactly this frame, so context and packet are paired by construction.
	Frame(FrameContext, EncodeFuture),
	/// Reset the RTP/frame counters (client reconnect/resume), so subsequent
	/// packets restart from frame 1. Ordered with `Frame` messages so it takes
	/// effect before any frame submitted after the reset. Carries the reset's
	/// epoch, which tags later packet batches so stale ones can be dropped.
	ResetCounters(u32),
}

/// Decrements the in-flight frame counter when dropped: on an early `continue`
/// in the consumer loop, or when the network sender takes the frame's
/// [`PacketBatch`]. This is what tells the encoding thread a slot has freed up
/// so it can stop dropping new captures.
struct InFlightGuard(Arc<AtomicUsize>);

/// A packetized frame on its way to the network sender.
///
/// The batch holds its frame's in-flight slot while it waits in the send queue,
/// so a sender that stops draining (a stalled socket) fills the slots and the
/// encoding thread drops new captures instead of frames queueing up behind the
/// socket. The sender releases the slot as it takes the batch with
/// [`PacketBatch::into_parts`], before writing it to the socket, so the send
/// itself (e.g. waiting for a large keyframe to fit in the socket buffer) and
/// the data still queued in the socket afterwards don't count against the
/// limit.
pub(super) struct PacketBatch {
	epoch: u32,
	shards: ShardBatch,
	in_flight: InFlightGuard,
}

impl PacketBatch {
	/// Release the frame's in-flight slot and return the reset epoch the frame
	/// was packetized in (see [`ConsumerMessage::ResetCounters`]) and its shards.
	///
	/// The slot is released here, when the sender dequeues the batch, not when
	/// its shards are sent or leave the host.
	pub(super) fn into_parts(self) -> (u32, ShardBatch) {
		drop(self.in_flight);
		(self.epoch, self.shards)
	}

	/// An empty batch holding a new in-flight slot, as the encoding thread and
	/// the consumer would produce it.
	#[cfg(test)]
	pub(super) fn holding_slot(in_flight: &Arc<AtomicUsize>) -> Self {
		in_flight.fetch_add(1, Ordering::Relaxed);
		Self {
			epoch: 0,
			shards: ShardBatch::empty(),
			in_flight: InFlightGuard(in_flight.clone()),
		}
	}
}

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

/// Packet consumer thread: for each submitted frame, awaits its
/// [`EncodeFuture`] to get the encoded packet, injects HDR SEI if needed,
/// packetizes and sends it over the network channel, and emits latency stats.
///
/// Running this off the encoding thread is what realizes the latency win of the
/// asynchronous encoder: a packet is resolved by pixelforge's readback thread at
/// roughly the GPU encode time and sent here immediately, rather than waiting for
/// the encoding thread's next loop iteration. Pairing is implicit — each message
/// carries both the context and the future for the same frame.
///
/// `in_flight` counts frames submitted but not yet taken by the network sender;
/// each frame's [`InFlightGuard`] decrements it when the sender takes the frame
/// (or when the frame is dropped here), which is the signal the encoding
/// thread's drop-to-catch-up gate reads.
#[allow(clippy::too_many_arguments)]
async fn run_packet_consumer(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	packet_tx: mpsc::Sender<PacketBatch>,
	stats_tx: broadcast::Sender<FrameStats>,
	in_flight: Arc<AtomicUsize>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
) {
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut reset_epoch = 0u32;
	let mut latency_samples: Vec<LatencySample> = Vec::with_capacity(512);
	let mut last_summary_time = std::time::Instant::now();
	let frame_interval_us = 1_000_000 / ctx.fps as u128;
	let mut epoch = None;
	let mut next_rtp_ticks = 0u64;

	// Driven by the message channel: one `Frame` per submitted frame. When the
	// encoding thread drops its sender, this loop ends after the last frame.
	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future) = match msg {
			ConsumerMessage::ResetCounters(epoch) => {
				frame_number = 0;
				sequence_number = 0;
				reset_epoch = epoch;
				continue;
			},
			ConsumerMessage::Frame(frame_context, future) => (frame_context, future),
		};

		// This frame is in flight until the network sender takes its batch: the
		// slot travels with the batch below, and the early `continue`s release it
		// here.
		let in_flight_slot = InFlightGuard(in_flight.clone());

		let t_wait_started = std::time::Instant::now();
		let consumer_queue_dur = t_wait_started.saturating_duration_since(frame_context.submitted_at);
		let mut packet = match future.await {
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
		if packet.is_key_frame() && frame_context.inject_hdr {
			// Fall back to default HDR10 metadata when the content provides none
			// (e.g. scRGB swapchains carry no mastering metadata), staying
			// consistent with the control-stream HDR metadata.
			let m = frame_context.hdr_metadata.unwrap_or_else(HdrMetadata::fallback);
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &m, ctx.video_format);
		}

		// GPU hardware time and submit-to-bitstream-ready wall time come from
		// pixelforge. Neither is interchangeable with the async future's wait.
		let gpu_encode = packet.stats.gpu_time_ns.map(std::time::Duration::from_nanos);
		let bitstream_ready = Some(std::time::Duration::from_nanos(packet.stats.wall_latency_ns));
		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.is_key_frame();

		// Clients take the RTP timestamp (90 kHz) as the frame's presentation time.
		let epoch = *epoch.get_or_insert(frame_context.created_at);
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

		let shards = match packetizer.packetize(
			&packet.data,
			is_key_frame,
			ctx.packet_size,
			ctx.minimum_fec_packets,
			config.fec_percentage,
			frame_number,
			&mut sequence_number,
			rtp_timestamp,
			latency_100us,
		) {
			Ok(shards) => shards,
			// Drop just this frame rather than tearing down the session: the
			// client sees a gap (the frame number was already consumed) and
			// requests an IDR, which recovers the stream.
			Err(()) => {
				tracing::warn!("Failed to packetize encoded frame");
				continue;
			},
		};

		let t_packetized = std::time::Instant::now();

		// A closed packet channel means the network sender is gone, i.e. the
		// session is already tearing down. Stop the consumer; the encoding thread
		// then sees its `frame_ctx_tx` fail and exits too, which drops the
		// video-pipeline shutdown token and tears the session down.
		let batch = PacketBatch {
			epoch: reset_epoch,
			shards,
			in_flight: in_flight_slot,
		};
		if packet_tx.send(batch).await.is_err() {
			tracing::debug!("Couldn't send packet batch, video packet channel closed.");
			break;
		}

		let t_sent = std::time::Instant::now();

		let packetize_dur = t_packetized - t_start;
		let send_dur = t_sent - t_packetized;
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

		let _ = stats_tx.send(FrameStats {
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
			log_latency_summary(&latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frames: CompositorFrames,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		start: StartWaiter,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video pipeline.");

		let inner = VideoPipelineInner {
			config,
			context,
			keys_rx,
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
					packet_tx,
					idr_tx,
					idr_frame_request_rx,
					invalidate_request_rx,
					reset_request_rx,
					stop_session_manager,
					hdr_metadata_tx,
					start,
					stats_tx,
				);
			})
			.map_err(|e| tracing::error!("Failed to start video pipeline thread: {e}"))?;

		Ok(Self {})
	}
}

struct VideoPipelineInner {
	config: VideoStreamConfig,
	context: VideoStreamContext,
	keys_rx: SessionKeysReceiver,
}

/// Single-slot latest-frame mailbox bridging a blocking capture channel onto an
/// async `tokio::select!` waiter. Replacing an unconsumed frame drops the older
/// frame outside the lock so its DMA-BUF pool slot returns to the compositor
/// immediately.
struct LatestFrameMailbox<F> {
	state: std::sync::Mutex<FrameMailboxState<F>>,
	notify: tokio::sync::Notify,
}

struct FrameMailboxState<F> {
	latest: Option<F>,
	disconnected: bool,
}

impl<F> LatestFrameMailbox<F> {
	fn new() -> Arc<Self> {
		Arc::new(Self {
			state: std::sync::Mutex::new(FrameMailboxState {
				latest: None,
				disconnected: false,
			}),
			notify: tokio::sync::Notify::new(),
		})
	}

	fn offer(&self, frame: F) {
		let evicted = {
			let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
			guard.latest.replace(frame)
		};
		drop(evicted);
		self.notify.notify_one();
	}

	fn mark_disconnected(&self) {
		{
			let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
			guard.disconnected = true;
		}
		self.notify.notify_one();
	}

	fn try_take(&self) -> Result<Option<F>, ()> {
		let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(frame) = guard.latest.take() {
			Ok(Some(frame))
		} else if guard.disconnected {
			Err(())
		} else {
			Ok(None)
		}
	}

	async fn wait_ready(&self) {
		loop {
			let notified = self.notify.notified();
			{
				let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
				if guard.latest.is_some() || guard.disconnected {
					return;
				}
			}
			notified.await;
		}
	}
}

/// Drain any additional frames already queued in the capture channel so only the
/// newest frame is encoded and older queued frames are dropped immediately.
fn drain_to_latest_frame<F, E>(mut latest: F, mut try_recv: impl FnMut() -> Result<F, E>) -> (F, usize) {
	let mut dropped = 0usize;
	while let Ok(newer) = try_recv() {
		latest = newer;
		dropped += 1;
	}
	(latest, dropped)
}

#[derive(Default)]
struct RecoveryRequests {
	reset_epoch: Option<u32>,
	idr_requested: bool,
	invalidations: Vec<u32>,
}

impl RecoveryRequests {
	fn any(&self) -> bool {
		self.reset_epoch.is_some() || self.idr_requested || !self.invalidations.is_empty()
	}

	fn drain_nonblocking(
		&mut self,
		reset_rx: &mut broadcast::Receiver<u32>,
		idr_rx: &mut broadcast::Receiver<()>,
		invalidate_rx: &mut broadcast::Receiver<(u32, u32)>,
		reset_open: &mut bool,
		idr_open: &mut bool,
		invalidate_open: &mut bool,
	) {
		if *reset_open {
			loop {
				match reset_rx.try_recv() {
					Ok(epoch) => self.reset_epoch = Some(epoch),
					Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
					Err(broadcast::error::TryRecvError::Empty) => break,
					Err(broadcast::error::TryRecvError::Closed) => {
						*reset_open = false;
						break;
					},
				}
			}
		}

		if *idr_open {
			loop {
				match idr_rx.try_recv() {
					Ok(()) => {
						self.idr_requested = true;
					},
					Err(broadcast::error::TryRecvError::Lagged(n)) => {
						tracing::debug!("IDR frame channel lagged by {n} messages.");
						self.idr_requested = true;
					},
					Err(broadcast::error::TryRecvError::Empty) => break,
					Err(broadcast::error::TryRecvError::Closed) => {
						*idr_open = false;
						break;
					},
				}
			}
		}

		if *invalidate_open {
			loop {
				match invalidate_rx.try_recv() {
					Ok((first, _last)) => {
						self.invalidations.push(first);
					},
					Err(broadcast::error::TryRecvError::Lagged(n)) => {
						tracing::debug!("Invalidation channel lagged by {n} messages; forcing IDR.");
						self.idr_requested = true;
					},
					Err(broadcast::error::TryRecvError::Empty) => break,
					Err(broadcast::error::TryRecvError::Closed) => {
						*invalidate_open = false;
						break;
					},
				}
			}
		}
	}
}

enum EncodeWake<F> {
	/// Ready to proceed with an optional newest frame and any recovery requests.
	Ready {
		frame: Option<F>,
		recovery: RecoveryRequests,
	},
	/// Capture channel disconnected (compositor stopped).
	Disconnected,
	/// Session shutdown triggered.
	Shutdown,
}

/// Wait for the next frame, IDR request, reference-frame invalidation, stream reset,
/// or shutdown without blocking behind a `frame_interval` timeout.
#[allow(clippy::too_many_arguments)]
async fn wait_for_encode_work<F, E>(
	mailbox: &LatestFrameMailbox<F>,
	mut try_recv_direct: impl FnMut() -> Result<F, E>,
	reset_rx: &mut broadcast::Receiver<u32>,
	idr_rx: &mut broadcast::Receiver<()>,
	invalidate_rx: &mut broadcast::Receiver<(u32, u32)>,
	reset_open: &mut bool,
	idr_open: &mut bool,
	invalidate_open: &mut bool,
	stop: &ShutdownManager<SessionShutdownReason>,
	last_frame_time: &mut std::time::Instant,
) -> EncodeWake<F> {
	let mut recovery = RecoveryRequests::default();
	recovery.drain_nonblocking(reset_rx, idr_rx, invalidate_rx, reset_open, idr_open, invalidate_open);

	let take_latest = |try_recv_direct: &mut dyn FnMut() -> Result<F, E>| -> Result<Option<F>, ()> {
		match mailbox.try_take() {
			Ok(Some(first)) => {
				let (latest, dropped) = drain_to_latest_frame(first, try_recv_direct);
				if dropped > 0 {
					tracing::trace!("Dropped {dropped} stale queued capture frame(s) before encode.");
				}
				Ok(Some(latest))
			},
			Ok(None) => match try_recv_direct() {
				Ok(first) => {
					let (latest, dropped) = drain_to_latest_frame(first, try_recv_direct);
					if dropped > 0 {
						tracing::trace!("Dropped {dropped} stale queued capture frame(s) before encode.");
					}
					Ok(Some(latest))
				},
				Err(_) => Ok(None),
			},
			Err(()) => Err(()),
		}
	};

	match take_latest(&mut try_recv_direct) {
		Ok(Some(frame)) => {
			return EncodeWake::Ready {
				frame: Some(frame),
				recovery,
			};
		},
		Ok(None) if recovery.any() => {
			return EncodeWake::Ready { frame: None, recovery };
		},
		Ok(None) => {},
		Err(()) => return EncodeWake::Disconnected,
	}

	loop {
		if stop.is_shutdown_triggered() {
			return EncodeWake::Shutdown;
		}

		let idle_wait = std::time::Duration::from_secs(5).saturating_sub(last_frame_time.elapsed());
		let idle_sleep = tokio::time::sleep(idle_wait.max(std::time::Duration::from_millis(10)));

		tokio::select! {
			_ = mailbox.wait_ready() => {},
			res = reset_rx.recv(), if *reset_open => match res {
				Ok(epoch) => recovery.reset_epoch = Some(epoch),
				Err(broadcast::error::RecvError::Lagged(_)) => {},
				Err(broadcast::error::RecvError::Closed) => *reset_open = false,
			},
			res = idr_rx.recv(), if *idr_open => match res {
				Ok(()) => recovery.idr_requested = true,
				Err(broadcast::error::RecvError::Lagged(n)) => {
					tracing::debug!("IDR frame channel lagged by {n} messages.");
					recovery.idr_requested = true;
				},
				Err(broadcast::error::RecvError::Closed) => *idr_open = false,
			},
			res = invalidate_rx.recv(), if *invalidate_open => match res {
				Ok((first, _last)) => recovery.invalidations.push(first),
				Err(broadcast::error::RecvError::Lagged(n)) => {
					tracing::debug!("Invalidation channel lagged by {n} messages; forcing IDR.");
					recovery.idr_requested = true;
				},
				Err(broadcast::error::RecvError::Closed) => *invalidate_open = false,
			},
			_ = stop.wait_shutdown_triggered() => return EncodeWake::Shutdown,
			_ = idle_sleep => {
				if last_frame_time.elapsed() > std::time::Duration::from_secs(5) {
					tracing::warn!("No frames received for 5 seconds");
					*last_frame_time = std::time::Instant::now();
				}
				continue;
			},
		}

		// Drain any additional recovery requests that arrived together.
		recovery.drain_nonblocking(reset_rx, idr_rx, invalidate_rx, reset_open, idr_open, invalidate_open);

		match take_latest(&mut try_recv_direct) {
			Ok(Some(frame)) => {
				return EncodeWake::Ready {
					frame: Some(frame),
					recovery,
				};
			},
			Ok(None) if recovery.any() => {
				return EncodeWake::Ready { frame: None, recovery };
			},
			Ok(None) => continue,
			Err(()) => return EncodeWake::Disconnected,
		}
	}
}

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		self,
		runtime: tokio::runtime::Handle,
		frames: CompositorFrames,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		mut start: StartWaiter,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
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

		// Start the capture and encoding loop.
		if let Err(e) = self.run_encoding_loop(
			&rt,
			runtime,
			frames,
			context,
			encoder,
			packet_tx,
			idr_tx,
			idr_frame_request_rx,
			invalidate_request_rx,
			reset_request_rx,
			stop_session_manager,
			hdr_metadata_tx,
			stats_tx,
		) {
			tracing::error!("Video encoding loop failed: {e}");
		}

		tracing::debug!("Video pipeline stopped.");
	}

	fn create_encoder(&self) -> Result<(VideoContext, Encoder), String> {
		let ctx = &self.context;

		// Create Vulkan video context.
		let context = VideoContextBuilder::new()
			.build()
			.map_err(|e| format!("Failed to create video context: {e}"))?;

		// Convert our video format to pixelforge's codec.
		let codec = match ctx.video_format {
			VideoFormat::H264 => Codec::H264,
			VideoFormat::Hevc => Codec::H265,
			VideoFormat::Av1 => Codec::AV1,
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
		let (source, color) = session_colors(ctx.dynamic_range, ctx.full_range);

		// Create encode configuration.
		let config = match codec {
			Codec::H264 => EncodeConfig::h264(ctx.width, ctx.height),
			Codec::H265 => EncodeConfig::h265(ctx.width, ctx.height),
			Codec::AV1 => EncodeConfig::av1(ctx.width, ctx.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(pixel_format)
		.with_bit_depth(bit_depth)
		.with_source(Source::Rgb(RgbSource::new(RgbFormat::BGRx, source)))
		.with_color(color)
		.with_rate_control(RateControl::Cbr {
			bitrate: ctx.bitrate as u32,
		})
		.with_frame_rate(ctx.fps, 1)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		.with_virtual_buffer_size_ms(1000 / ctx.fps)
		.with_initial_virtual_buffer_size_ms(0);

		// The healthcheck doesn't advertise formats the GPU can't encode, so only a client
		// that requested one anyway should get the "unsupported" hint.
		let encoder = Encoder::new(context.clone(), config).map_err(|e| {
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

		Ok((context, encoder))
	}

	#[allow(clippy::too_many_arguments)]
	fn run_encoding_loop(
		&self,
		local_rt: &tokio::runtime::Runtime,
		runtime: tokio::runtime::Handle,
		frames: CompositorFrames,
		context: VideoContext,
		mut encoder: Encoder,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		mut idr_frame_request_rx: broadcast::Receiver<()>,
		mut invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		mut reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		stats_tx: tokio::sync::broadcast::Sender<FrameStats>,
	) -> Result<(), String> {
		let ctx = &self.context;

		// The compositor is launched before the streams start.
		let Some(frames_rx) = frames.get() else {
			return Err("The compositor was not launched".to_string());
		};

		// Bridge ferriscope's blocking `FrameReceiver` onto a single-slot
		// `LatestFrameMailbox` so the encoding loop can `tokio::select!` across
		// new frames, IDR requests, reference invalidations, and shutdown without
		// waiting on a `frame_interval` timeout.
		let frame_mailbox = LatestFrameMailbox::new();
		{
			let frames_for_bridge = Arc::clone(&frames);
			let mailbox_for_bridge = Arc::clone(&frame_mailbox);
			std::thread::Builder::new()
				.name("video-frame-rx".to_string())
				.spawn(move || {
					let Some(rx) = frames_for_bridge.get() else {
						mailbox_for_bridge.mark_disconnected();
						return;
					};
					loop {
						match rx.recv() {
							Ok(frame) => mailbox_for_bridge.offer(frame),
							Err(ferriscope::RecvError::Disconnected) => {
								mailbox_for_bridge.mark_disconnected();
								break;
							},
						}
					}
				})
				.map_err(|e| format!("Failed to spawn video frame receiver thread: {e}"))?;
		}

		let mut packetizer = Packetizer::new(ctx.encrypt_video, self.keys_rx.clone());
		packetizer.warm_up(self.config.fec_percentage, ctx.minimum_fec_packets);

		// The encoder is asynchronous: each `submit()` returns a future that
		// resolves with that frame's packet once the GPU finishes. We hand each
		// future, together with its per-frame context, to a dedicated consumer
		// thread (in submission order via `frame_ctx_tx`) which awaits it and
		// packetizes/sends — so packets go out as soon as the GPU finishes,
		// independent of this loop's cadence.
		//
		// `in_flight` counts frames submitted but not yet taken by the network
		// sender. The encoding thread reads it to decide when to drop new captures
		// (see `MAX_FRAMES_IN_FLIGHT`); a frame's slot is released when the sender
		// takes its batch, or when the consumer drops it. The channel
		// is sized just above that gate so it never actually blocks the producer —
		// admission is governed by the drop gate, not by the channel filling.
		let in_flight = Arc::new(AtomicUsize::new(0));
		let (frame_ctx_tx, frame_ctx_rx) = mpsc::channel::<ConsumerMessage>(MAX_FRAMES_IN_FLIGHT + 2);
		// Lets the drop warning tell a backed-up send queue (network) from frames
		// still encoding (GPU). Weak, so it doesn't keep the channel open.
		let send_queue = packet_tx.downgrade();
		let consumer = {
			let ctx = self.context.clone();
			let config = self.config.clone();
			let in_flight = in_flight.clone();
			// The packetize/send half is pure async work (await the encode future,
			// packetize, send) with no blocking GPU calls, so it runs as a task on
			// moonshine's main runtime — a green thread multiplexed with the rest of
			// the session — rather than its own OS thread. Only this capture/encode
			// loop needs a real thread, as it blocks on the frame channel and the
			// Vulkan submit path.
			runtime.spawn(run_packet_consumer(
				frame_ctx_rx,
				packet_tx,
				stats_tx,
				in_flight,
				idr_tx.clone(),
				packetizer,
				ctx,
				config,
			))
		};

		// Rate-limits the drop-to-catch-up warning.
		let mut last_drop_warn: Option<std::time::Instant> = None;

		// Encoding loop - receives frames from compositor.
		let mut last_frame_time = std::time::Instant::now();
		let mut reset_open = true;
		let mut idr_open = true;
		let mut invalidate_open = true;

		// DMA-BUF importer for zero-copy capture (initialized on first DMA-BUF frame).
		let mut dmabuf_importer: Option<DmaBufImporter> = None;

		// Whether at least one frame has been encoded (for IDR re-encode).
		let mut has_encoded = false;

		// Reference frame invalidation maps the client's frame indices (what the
		// packet consumer stamps into outgoing packets) to pixelforge's display
		// order (`pts`). The consumer numbers successfully-sent frames from 1
		// within an epoch, and pixelforge's display order increments once per
		// submitted frame, so within an epoch:
		//     display_order = frame_number_base + (client_frame_index - 1).
		// `submitted_count` is the display order the next submitted frame will
		// carry; `frame_number_base` is the display order of the first frame of
		// the current epoch and advances on reset (which restarts the consumer's
		// numbering). A rare readback drop can skew this by a frame, which at
		// worst over-invalidates into a (safe) IDR.
		let mut submitted_count: u64 = 0;
		let mut frame_number_base: u64 = 0;

		// Track the last HDR mode state sent to the control stream.
		let mut last_hdr_state = HdrModeState {
			enabled: ctx.dynamic_range == VideoDynamicRange::Hdr,
			metadata: None,
		};

		while !stop_session_manager.is_shutdown_triggered() {
			let wake = local_rt.block_on(wait_for_encode_work(
				&frame_mailbox,
				|| frames_rx.try_recv(),
				&mut reset_request_rx,
				&mut idr_frame_request_rx,
				&mut invalidate_request_rx,
				&mut reset_open,
				&mut idr_open,
				&mut invalidate_open,
				&stop_session_manager,
				&mut last_frame_time,
			));

			let (received_frame, recovery) = match wake {
				EncodeWake::Ready { frame, recovery } => (frame, recovery),
				EncodeWake::Disconnected => {
					tracing::debug!("Frame channel disconnected - compositor stopped");
					let _ = stop_session_manager.trigger_shutdown(SessionShutdownReason::CompositorStopped);
					break;
				},
				EncodeWake::Shutdown => break,
			};

			let mut pending_recovery = false;

			// Apply any stream-reset requests (client reconnect/resume).
			if let Some(epoch) = recovery.reset_epoch {
				tracing::info!("Resetting video frame counter for resumed client and forcing IDR.");
				// Counters live on the consumer task; reset them in order.
				let _ = frame_ctx_tx.blocking_send(ConsumerMessage::ResetCounters(epoch));
				// The next submitted frame becomes the consumer's frame 1 of the
				// new epoch; anchor the invalidation index mapping to it.
				frame_number_base = submitted_count;
				encoder.request_idr();
				pending_recovery = true;
			}

			// Apply any IDR requests.
			if recovery.idr_requested {
				tracing::debug!("IDR frame requested");
				encoder.request_idr();
				pending_recovery = true;
			}

			// Apply any reference-frame-invalidation requests. Each takes effect
			// on the next submitted (or repeated) frame, predicting from a
			// surviving reference or falling back to an IDR when none survives.
			for first in recovery.invalidations {
				let first_display_order = frame_number_base + (first.max(1) as u64 - 1);
				tracing::debug!(
					"Reference frame invalidation requested from client frame {first} (display order {first_display_order})"
				);
				encoder.invalidate_reference_frames(first_display_order);
				pending_recovery = true;
			}

			// When a recovery request arrives on a static screen (no new compositor
			// frame ready) and at least one frame has been encoded, re-encode the
			// last frame right away instead of waiting for `frame_interval`.
			// Never gate `encoder.repeat()` behind `MAX_FRAMES_IN_FLIGHT`.
			if received_frame.is_none() {
				if pending_recovery && has_encoded {
					tracing::debug!("Re-encoding last frame for recovery request (no re-import)");
					let now = std::time::Instant::now();
					match encoder.repeat() {
						Ok(future) => {
							let submitted_at = std::time::Instant::now();
							let inject_hdr = is_hdr(&encoder);
							let frame_context = FrameContext {
								created_at: now,
								sequence: None,
								channel_wait: std::time::Duration::ZERO,
								import: std::time::Duration::ZERO,
								convert: std::time::Duration::ZERO,
								submit: submitted_at.duration_since(now),
								submitted_at,
								inject_hdr,
								hdr_metadata: last_hdr_state.metadata,
							};
							// Count this frame in flight; released when the network sender takes
							// it or the consumer drops it.
							in_flight.fetch_add(1, Ordering::Relaxed);
							submitted_count += 1;
							let _ = frame_ctx_tx.blocking_send(ConsumerMessage::Frame(frame_context, future));
						},
						Err(PixelForgeError::DeviceLost) => {
							return Err("Failed to re-encode frame for IDR request: the GPU was lost".to_string());
						},
						Err(e) => tracing::warn!("Failed to re-encode frame for IDR request: {e}"),
					}
				}
				continue;
			}

			if let Some(frame) = received_frame {
				// Drop-to-catch-up: if the consumer (packetize/network-send) is too
				// far behind, skip this capture *before* encoding it so the stream
				// stays realtime instead of accumulating latency. Dropping pre-encode
				// keeps the encoded P-frame chain valid (a skipped frame never enters
				// the encoder's reference state). Recovery frames (IDR / invalidation)
				// are never gated — the client needs that recovery frame.
				if !pending_recovery && in_flight.load(Ordering::Relaxed) >= MAX_FRAMES_IN_FLIGHT {
					if last_drop_warn.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
						// Batches waiting for the sender hold slots only until it takes them,
						// so any queued batch means the socket isn't draining.
						let queued = send_queue.upgrade().map_or(0, |tx| tx.max_capacity() - tx.capacity());
						if queued > 0 {
							tracing::warn!(
								queued,
								"Video send backpressure: the network isn't keeping up; dropping \
								 captured frames before encode to stay realtime."
							);
						} else {
							tracing::warn!(
								"Video encode backpressure: the encoder isn't keeping up; dropping \
								 captured frames before encode to stay realtime."
							);
						}
						last_drop_warn = Some(std::time::Instant::now());
					}
					continue;
				}

				let t1_received = std::time::Instant::now();

				// ferriscope only delivers DMA-BUF frames to embedders.
				let ferriscope::FrameData::DmaBuf(dmabuf_frame) = &frame.data;
				let dmabuf = &dmabuf_frame.dmabuf;
				let fourcc = dmabuf.format().code as u32;
				let modifier = u64::from(dmabuf.format().modifier);
				let (width, height) = (dmabuf.width(), dmabuf.height());
				let captured_at = frame.info.captured_at;
				let sequence = frame.info.sequence;

				tracing::trace!(
					"Received frame: format=0x{fourcc:08X}, modifier={modifier:#x}, {width}x{height}, planes={}",
					dmabuf.num_planes()
				);

				let importer = match &mut dmabuf_importer {
					Some(imp) => imp,
					None => match DmaBufImporter::new(context.clone()) {
						Ok(imp) => {
							dmabuf_importer = Some(imp);
							dmabuf_importer.as_mut().unwrap()
						},
						Err(e) => {
							tracing::warn!("Failed to create DMA-BUF importer: {e}");
							continue;
						},
					},
				};

				// Wait for the compositor's render to finish before reading the
				// buffer. `None` means it already had.
				if let Some(fence) = &dmabuf_frame.acquire_fence
					&& let Err(e) = fence::wait_sync_file(fence.as_fd(), fence::FENCE_TIMEOUT)
				{
					tracing::warn!("Dropping frame: {e}");
					continue;
				}

				// The planes borrow the frame's fds, which stay open until the
				// frame is dropped.
				let mut planes_buf = [DmaBufPlane {
					fd: 0,
					offset: 0,
					stride: 0,
					modifier: 0,
				}; 4];
				let mut plane_count = 0;
				for ((fd, offset), stride) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).take(4) {
					planes_buf[plane_count] = DmaBufPlane {
						fd: fd.as_raw_fd(),
						offset,
						stride,
						modifier,
					};
					plane_count += 1;
				}
				let planes = &planes_buf[..plane_count];

				// Determine Vulkan format and input format from the frame's DRM fourcc.
				let (frame_input_format, import_vk_format) = drm_fourcc_to_input(fourcc);

				// Import the DMA-BUF (reuses cached VkImage for known DMA-BUF fds).
				// The `Arc` keeps the image alive while the encoder reads it.
				let import = match importer.import_or_reuse(planes[0].fd, width, height, import_vk_format, planes) {
					Ok(import) => import,
					Err(e) => {
						tracing::warn!("Failed to import DMA-BUF: {e}");
						continue;
					},
				};

				let t2_imported = std::time::Instant::now();

				// Tell the encoder what this frame is, and what the stream says about
				// it. Both can change between frames (the render path, or HDR content
				// starting and stopping), and the encoder only does work when they do.
				// In an HDR session, SDR frames are encoded as BT.709 and HDR frames as
				// BT.2020+PQ, with dynamic VUI switching in the encoder. scRGB's and
				// SDR's reference whites are pixelforge's per-source defaults (80 and
				// 203 nits).
				let (frame_source, stream_color) = match ctx.dynamic_range {
					VideoDynamicRange::Sdr => session_colors(ctx.dynamic_range, ctx.full_range),
					VideoDynamicRange::Hdr => frame_colors(color_space(&frame.info.colour), ctx.full_range),
				};
				let was_hdr = is_hdr(&encoder);
				encoder
					.reconfigure(
						Source::Rgb(RgbSource::new(frame_input_format, frame_source)),
						stream_color,
					)
					.map_err(|e| format!("Failed to reconfigure the encoder for the frame: {e}"))?;
				if is_hdr(&encoder) != was_hdr {
					tracing::debug!(
						"Switched encoder to {stream_color:?} for a {frame_input_format:?} {frame_source:?} frame (conversion \
						 {:?})",
						encoder.conversion()
					);
				}

				let frame_hdr_metadata = hdr_metadata(&frame.info.colour);

				// Forward HDR mode state changes to the control stream.
				// In HDR sessions, `enabled` reflects whether the current
				// frame is encoded as BT.2020+PQ (true) or BT.709 (false).
				if ctx.dynamic_range == VideoDynamicRange::Hdr {
					let hdr_enabled = is_hdr(&encoder);
					let new_state = HdrModeState {
						enabled: hdr_enabled,
						metadata: frame_hdr_metadata,
					};
					if new_state != last_hdr_state {
						if new_state.enabled {
							match new_state.metadata {
								Some(m) => tracing::info!(
									"Content switched to HDR (BT.2020/PQ): maxCLL {} nits, maxFALL {} nits",
									m.max_cll,
									m.max_fall
								),
								None => tracing::info!("Content switched to HDR (BT.2020/PQ)"),
							}
						} else {
							tracing::info!("Content switched to SDR (BT.709)");
						}
						last_hdr_state = new_state.clone();
						let _ = hdr_metadata_tx.send(new_state);
					}
				}

				// The colour conversion runs on the GPU as part of the submit below;
				// `convert` covers telling the encoder what the frame is.
				let t3_converted = std::time::Instant::now();

				// Encode the frame. This is asynchronous: it submits the conversion
				// and the encode without blocking; the encoded packet is produced by
				// the readback thread and handled by the consumer thread.
				let encode_result = encoder.submit(Frame::image(import.source()));

				let t4_encoded = std::time::Instant::now();

				match encode_result {
					Ok(future) => {
						// Hand this frame's context plus its packet future to the
						// consumer thread, which awaits the future, injects HDR SEI if
						// needed, packetizes and sends it, and records stats.
						let inject_hdr = is_hdr(&encoder);
						let frame_context = FrameContext {
							created_at: captured_at,
							sequence: Some(sequence),
							channel_wait: t1_received.duration_since(captured_at),
							import: t2_imported.duration_since(t1_received),
							convert: t3_converted.duration_since(t2_imported),
							submit: t4_encoded.duration_since(t3_converted),
							submitted_at: t4_encoded,
							inject_hdr,
							hdr_metadata: last_hdr_state.metadata,
						};
						// Count this frame in flight; released when the network sender takes
						// it or the consumer drops it.
						in_flight.fetch_add(1, Ordering::Relaxed);
						submitted_count += 1;
						let consumer_gone = frame_ctx_tx
							.blocking_send(ConsumerMessage::Frame(frame_context, future))
							.is_err();

						// The encoder reads the frame after `submit` returns. Once it
						// has, dropping the frame returns its buffer to the compositor.
						// The encode itself is already queued, so this wait does not
						// delay the frame; it is the colour conversion, well under a
						// frame interval.
						if let Err(e) = import.source().wait_released() {
							tracing::warn!("Failed to wait for the encoder to read a frame: {e}");
						}
						drop(frame);

						if consumer_gone {
							tracing::debug!("Packet consumer gone; stopping encoding loop.");
							break;
						}
					},
					Err(PixelForgeError::DeviceLost) => {
						return Err("Failed to encode frame: the GPU was lost".to_string());
					},
					Err(e) => tracing::warn!("Failed to encode frame: {e}"),
				}

				if !pending_recovery {
					last_frame_time = std::time::Instant::now();
				}

				has_encoded = true;
			}
		}

		// Drain in-flight encodes (barrier so every packet reaches the channel),
		// then stop the consumer and wait for it to send the remaining packets.
		if let Err(e) = encoder.flush() {
			tracing::warn!("Failed to flush encoder: {e}");
		}
		drop(frame_ctx_tx);
		// Wait for the consumer task to drain and send the remaining packets. This
		// runs on a plain OS thread outside the runtime, so block on the task handle.
		if let Err(e) = runtime.block_on(consumer) {
			tracing::warn!("Packet consumer task panicked: {e:?}");
		}

		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::drm_fourcc_to_input;
	use ash::vk;
	use pixelforge::RgbFormat;

	// DRM fourccs — kept in the test module to document the byte ordering
	// explicitly and guard against accidental typos in the production match.
	// Layout: fourcc_code(a, b, c, d) = a | b<<8 | c<<16 | d<<24.
	const ABGR8888: u32 = 0x34324241; // "AB24"
	const XBGR8888: u32 = 0x34324258; // "XB24"
	const ABGR2101010: u32 = 0x30334241; // "AB30"
	const XBGR2101010: u32 = 0x30334258; // "XB30"
	const ABGR16161616F: u32 = 0x48344241; // "AB4H"
	const XBGR16161616F: u32 = 0x48344258; // "XB4H"

	#[test]
	fn drm_fourcc_abgr_xbgr_8bit_maps_to_rgba() {
		// 8-bit ABGR/XBGR share the same bit layout (alpha vs. padding) and
		// map to R8G8B8A8_UNORM.
		for fourcc in [ABGR8888, XBGR8888] {
			let (fmt, vk) = drm_fourcc_to_input(fourcc);
			assert_eq!(fmt, RgbFormat::RGBA);
			assert_eq!(vk, vk::Format::R8G8B8A8_UNORM);
		}
	}

	#[test]
	fn drm_fourcc_abgr_xbgr_10bit_maps_to_a2b10g10r10() {
		for fourcc in [ABGR2101010, XBGR2101010] {
			let (fmt, vk) = drm_fourcc_to_input(fourcc);
			assert_eq!(fmt, RgbFormat::ABGR2101010);
			assert_eq!(vk, vk::Format::A2B10G10R10_UNORM_PACK32);
		}
	}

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
	fn drm_fourcc_unknown_falls_back_to_bgrx() {
		// Anything outside the known set must fall back to the 8-bit BGRx
		// assumption — matches the `_ =>` arm in the production match.
		let (fmt, vk) = drm_fourcc_to_input(0xDEADBEEF);
		assert_eq!(fmt, RgbFormat::BGRx);
		assert_eq!(vk, vk::Format::B8G8R8A8_UNORM);
	}

	#[tokio::test]
	async fn static_screen_idr_and_invalidation_wake_within_5ms() {
		use super::{EncodeWake, LatestFrameMailbox, ShutdownManager, wait_for_encode_work};
		use tokio::sync::broadcast;

		let mailbox = LatestFrameMailbox::<u32>::new();
		let (_reset_tx, mut reset_rx) = broadcast::channel::<u32>(1);
		let (idr_tx, mut idr_rx) = broadcast::channel::<()>(1);
		let (inv_tx, mut inv_rx) = broadcast::channel::<(u32, u32)>(16);
		let stop = ShutdownManager::new();
		let mut last_frame_time = std::time::Instant::now();
		let (mut reset_open, mut idr_open, mut inv_open) = (true, true, true);

		// Inject RequestIdrFrame while wait_for_encode_work is idle on a static scene.
		let idr_sender = tokio::spawn(async move {
			tokio::time::sleep(std::time::Duration::from_millis(1)).await;
			let sent_at = std::time::Instant::now();
			idr_tx.send(()).unwrap();
			sent_at
		});

		let wake = wait_for_encode_work(
			&mailbox,
			|| Err::<u32, ()>(()),
			&mut reset_rx,
			&mut idr_rx,
			&mut inv_rx,
			&mut reset_open,
			&mut idr_open,
			&mut inv_open,
			&stop,
			&mut last_frame_time,
		)
		.await;
		let woke_at = std::time::Instant::now();
		let sent_at = idr_sender.await.unwrap();
		let latency = woke_at.saturating_duration_since(sent_at);

		match wake {
			EncodeWake::Ready { frame, recovery } => {
				assert!(frame.is_none(), "static scene should have no new frame");
				assert!(recovery.idr_requested, "IDR request must be flagged");
			},
			_ => panic!("expected EncodeWake::Ready for IDR request"),
		}
		assert!(
			latency < std::time::Duration::from_millis(5),
			"IDR wakeup latency {latency:?} exceeded 5 ms"
		);

		// Inject InvalidateReferenceFrames on the same static scene.
		let inv_sender = tokio::spawn(async move {
			tokio::time::sleep(std::time::Duration::from_millis(1)).await;
			let sent_at = std::time::Instant::now();
			inv_tx.send((10, 12)).unwrap();
			sent_at
		});

		let wake = wait_for_encode_work(
			&mailbox,
			|| Err::<u32, ()>(()),
			&mut reset_rx,
			&mut idr_rx,
			&mut inv_rx,
			&mut reset_open,
			&mut idr_open,
			&mut inv_open,
			&stop,
			&mut last_frame_time,
		)
		.await;
		let woke_at = std::time::Instant::now();
		let sent_at = inv_sender.await.unwrap();
		let latency = woke_at.saturating_duration_since(sent_at);

		match wake {
			EncodeWake::Ready { frame, recovery } => {
				assert!(frame.is_none());
				assert_eq!(recovery.invalidations, vec![10]);
			},
			_ => panic!("expected EncodeWake::Ready for invalidation request"),
		}
		assert!(
			latency < std::time::Duration::from_millis(5),
			"invalidation wakeup latency {latency:?} exceeded 5 ms"
		);
	}

	#[tokio::test]
	async fn capture_channel_drains_three_queued_frames_to_latest() {
		use super::{EncodeWake, LatestFrameMailbox, ShutdownManager, wait_for_encode_work};
		use std::collections::VecDeque;
		use tokio::sync::broadcast;

		// Simulate 3 frames queued in a pool_size = 3 capture channel.
		let mailbox = LatestFrameMailbox::<u32>::new();
		let mut queued: VecDeque<u32> = VecDeque::from([1, 2, 3]);
		let (_reset_tx, mut reset_rx) = broadcast::channel::<u32>(1);
		let (_idr_tx, mut idr_rx) = broadcast::channel::<()>(1);
		let (_inv_tx, mut inv_rx) = broadcast::channel::<(u32, u32)>(16);
		let stop = ShutdownManager::new();
		let mut last_frame_time = std::time::Instant::now();
		let (mut reset_open, mut idr_open, mut inv_open) = (true, true, true);

		let wake = wait_for_encode_work(
			&mailbox,
			|| queued.pop_front().ok_or(()),
			&mut reset_rx,
			&mut idr_rx,
			&mut inv_rx,
			&mut reset_open,
			&mut idr_open,
			&mut inv_open,
			&stop,
			&mut last_frame_time,
		)
		.await;

		match wake {
			EncodeWake::Ready { frame, .. } => {
				assert_eq!(frame, Some(3), "only the newest (3rd) frame must be encoded");
			},
			_ => panic!("expected EncodeWake::Ready with latest frame"),
		}
		assert!(queued.is_empty(), "all 2 older queued frames must be drained");

		// Also verify LatestFrameMailbox itself evicts older frames when 3 arrive before take.
		mailbox.offer(10);
		mailbox.offer(20);
		mailbox.offer(30);
		assert_eq!(mailbox.try_take().unwrap(), Some(30));
		assert_eq!(mailbox.try_take().unwrap(), None);
	}
}
