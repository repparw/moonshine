use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pixelforge::PixelForgeError;
use tokio::sync::{broadcast, mpsc, watch};

use super::encoder::{EncodedPacket, PendingPacket};
use super::{ConsumerMessage, FrameContext, run_packet_consumer};
use crate::extensions::HdrFormat;
use crate::session::SessionKeyData;
use crate::session::stream::video::client_fec::FecChoice;
use crate::session::stream::video::live::LiveVideo;
use crate::session::stream::video::packetizer::Packetizer;
use crate::session::stream::video::{
	StatsSender, StreamEvent, VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoSink, VideoStreamConfig,
	VideoStreamContext,
};

fn test_stream_context() -> VideoStreamContext {
	// Use `..VideoStreamContext::default()` so boolean/optional fields added on
	// newer upstream branches (e.g. `rec601: bool`) default to `false`/`None`
	// without breaking builds on older fork bases.
	VideoStreamContext {
		width: 1920,
		height: 1080,
		fps: 60,
		fps_millihz: 60_000,
		packet_size: 1024,
		bitrate: 20_000_000,
		video_format: VideoFormat::Hevc,
		dynamic_range: VideoDynamicRange::Sdr,
		hdr_format: HdrFormat::Pq,
		chroma_sampling_type: VideoChromaSampling::Yuv420,
		max_reference_frames: 1,
		launch_bitrate_kbps: 20_000,
		fec_choice: FecChoice::Fixed(0),
		..VideoStreamContext::default()
	}
}

fn test_frame_context(capture_rejects_total: u64, sequence: Option<u64>) -> FrameContext {
	let now = Instant::now();
	FrameContext {
		created_at: now,
		sequence,
		channel_wait: Duration::ZERO,
		fence_wait: Duration::ZERO,
		dmabuf_import: Duration::ZERO,
		convert: Duration::ZERO,
		submit: Duration::ZERO,
		release_wait_rx: None,
		submitted_at: now,
		inject_hdr: false,
		hdr_metadata: None,
		content: None,
		capture_rejects_total,
	}
}

fn ready_packet(size: usize, key_frame: bool) -> PendingPacket {
	PendingPacket::Ready(Box::new(EncodedPacket {
		data: vec![0xAA; size],
		key_frame,
		recovery_frame: false,
		long_term: false,
		gpu_time: None,
		wall_latency: Duration::ZERO,
	}))
}

#[tokio::test]
async fn capture_rejects_survive_failed_readback_and_packetization_counted_once() {
	let (ctx_tx, ctx_rx) = mpsc::channel(16);
	let (packet_tx, mut packet_rx) = mpsc::channel(16);
	let stats_tx = StatsSender::new(16);
	let mut stats_rx = stats_tx.subscribe();
	let in_flight = Arc::new(AtomicUsize::new(0));
	let (idr_tx, mut idr_rx) = broadcast::channel(8);
	let (_keys_tx, keys_rx) = watch::channel(SessionKeyData::new(vec![0u8; 16], 1));
	let packetizer = Packetizer::new(false, keys_rx);
	let live = Arc::new(LiveVideo::new(0));
	let (_sink_tx, sink_rx) = watch::channel(VideoSink::GameStream);
	let (_light_tx, light_rx) = watch::channel(None);

	let consumer = tokio::spawn(run_packet_consumer(
		ctx_rx,
		packet_tx,
		stats_tx,
		in_flight.clone(),
		idr_tx,
		packetizer,
		test_stream_context(),
		live,
		VideoStreamConfig::default(),
		sink_rx,
		light_rx,
		"test-client",
	));

	// Scenario 1: two capture rejects, one successful submit with failed readback
	// (BufferOverflow), then two healthy frames. The reported total must be 2, counted once.
	in_flight.fetch_add(3, Ordering::Relaxed);
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(2, Some(1)),
			PendingPacket::Failed(PixelForgeError::BufferOverflow {
				written: 2048,
				capacity: 1024,
			}),
		))
		.await
		.unwrap();
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(2, None), // e.g. IDR repeat after BufferOverflow
			ready_packet(256, true),
		))
		.await
		.unwrap();
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(2, Some(2)),
			ready_packet(256, false),
		))
		.await
		.unwrap();

	// Scenario 2: two more capture rejects (monotonic total = 4), one successful submit
	// that fails packetization (exceeds 4 * 1023 wire shard limit), then two healthy frames.
	in_flight.fetch_add(3, Ordering::Relaxed);
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(4, Some(3)),
			ready_packet(5 * 1024 * 1024, true),
		))
		.await
		.unwrap();
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(4, Some(4)),
			ready_packet(256, true),
		))
		.await
		.unwrap();
	ctx_tx
		.send(ConsumerMessage::Frame(
			test_frame_context(4, Some(5)),
			ready_packet(256, false),
		))
		.await
		.unwrap();

	drop(ctx_tx);

	// Drain sent batches so packet_tx never stalls and in-flight guards drop.
	let mut batches_sent = 0usize;
	while let Some(batch) = packet_rx.recv().await {
		drop(batch);
		batches_sent += 1;
	}
	consumer.await.unwrap();

	assert_eq!(batches_sent, 4);
	assert_eq!(in_flight.load(Ordering::Relaxed), 0);
	assert!(idr_rx.try_recv().is_ok(), "BufferOverflow must request an IDR");

	let mut emitted = Vec::new();
	while let Ok(event) = stats_rx.try_recv() {
		if let StreamEvent::Frame(frame) = event {
			emitted.push(frame.capture_rejects);
		}
	}

	// Scenario 1: [2, 0] -> sum == 2, counted once.
	// Scenario 2: [2, 0] -> cumulative sum == 4, counted once.
	assert_eq!(emitted, vec![2, 0, 2, 0]);
	assert_eq!(emitted[..2].iter().sum::<u64>(), 2);
	assert_eq!(emitted.iter().sum::<u64>(), 4);
}
