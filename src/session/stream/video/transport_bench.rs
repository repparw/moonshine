//! Deterministic CPU and loopback UDP benchmark for Moonshine's video transport path.
//!
//! Exercises the real [`Packetizer`] and [`UdpGsoSocket`] over `127.0.0.1` against an
//! in-process UDP receiver thread without requiring a GPU, compositor, or external client.

use std::net::UdpSocket as StdUdpSocket;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use fec_rs::ReedSolomon;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::session::SessionKeyData;
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::gso_socket::UdpGsoSocket;
use crate::session::stream::video::packetizer::{NV_PACKET_OFFSET, PAYLOAD_OFFSET, Packetizer};

/// Parameters for a loopback transport benchmark run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransportBenchConfig {
	/// Number of steady-state frames to measure.
	pub frames: u32,
	/// Number of unmeasured warmup frames before recording stats.
	pub warmup_frames: u32,
	/// Target stream frame rate (used to derive synthetic frame size from bitrate).
	pub fps: u32,
	/// Target stream bitrate in Mbps (used to derive synthetic frame size).
	pub bitrate_mbps: u32,
	/// Client-requested video packet size in bytes (Moonlight default: 1392).
	pub packet_size: usize,
	/// FEC parity percentage (defaults to `VideoStreamConfig::default().fec_percentage`).
	pub fec_percentage: u8,
	/// Minimum FEC parity shards per block.
	pub minimum_fec_packets: u32,
	/// Whether to enable AES-128-GCM video stream encryption.
	pub encrypt: bool,
}

impl Default for TransportBenchConfig {
	fn default() -> Self {
		Self {
			frames: 300,
			warmup_frames: 30,
			fps: 60,
			bitrate_mbps: 150,
			packet_size: 1392,
			fec_percentage: VideoStreamConfig::default().fec_percentage,
			minimum_fec_packets: 0,
			encrypt: false,
		}
	}
}

impl TransportBenchConfig {
	/// 4K60 150 Mbps preset (312,500 B/frame).
	pub fn preset_4k60() -> Self {
		Self {
			fps: 60,
			bitrate_mbps: 150,
			..Self::default()
		}
	}

	/// 1440p120 150 Mbps preset (156,250 B/frame).
	pub fn preset_1440p120() -> Self {
		Self {
			fps: 120,
			bitrate_mbps: 150,
			..Self::default()
		}
	}

	/// Synthetic encoded frame size in bytes: `bitrate_bps / 8 / fps`.
	pub fn frame_bytes(&self) -> usize {
		let fps = usize::try_from(self.fps.max(1)).unwrap_or(1);
		let bps = usize::try_from(self.bitrate_mbps).unwrap_or(150) * 1_000_000;
		(bps / 8 / fps).max(1)
	}
}

/// Percentile summary for a latency series in microseconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatencySummary {
	/// 50th percentile (median) in microseconds.
	pub p50_us: f64,
	/// 95th percentile in microseconds.
	pub p95_us: f64,
	/// 99th percentile in microseconds.
	pub p99_us: f64,
	/// Arithmetic mean in microseconds.
	pub mean_us: f64,
}

/// Machine-readable report produced by [`run_transport_benchmark`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransportBenchReport {
	/// Configuration used for this run.
	pub config: TransportBenchConfig,
	/// Encoded synthetic payload size per frame in bytes.
	pub frame_bytes: usize,
	/// Total steady-state UDP packets transmitted.
	pub packets_sent: u64,
	/// Total steady-state UDP packets received on loopback.
	pub packets_received: u64,
	/// Steady-state packets not observed by the loopback receiver.
	pub packets_dropped: u64,
	/// Total steady-state UDP payload bytes transmitted.
	pub wire_bytes_total: u64,
	/// Number of GSO chunks that fell back to per-shard sends.
	pub gso_fallbacks: u64,
	/// Sender thread CPU time per steady-state frame (microseconds).
	pub sender_cpu_us_per_frame: f64,
	/// Process minor page faults per steady-state frame.
	pub minor_page_faults_per_frame: f64,
	/// Wall-clock packetization latency summary.
	pub packetize: LatencySummary,
	/// Wall-clock UDP send latency summary.
	pub send: LatencySummary,
	/// Time from frame start to first data packet arrival at the receiver.
	pub ttfp: LatencySummary,
	/// Time from frame start to last data packet arrival at the receiver.
	pub ttldp: LatencySummary,
	/// Whether the deterministic 1-erasure-per-block FEC reconstruction self-check passed.
	pub fec_recovery_ok: bool,
}

struct FrameExpectation {
	expected_total_packets: usize,
	expected_data_packets: usize,
	frame_start: Instant,
}

struct FrameReceipt {
	received_packets: usize,
	ttfp_us: f64,
	ttldp_us: f64,
}

fn thread_cpu_us() -> u64 {
	let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `ts` is a valid mutable `timespec` for `CLOCK_THREAD_CPUTIME_ID`.
	let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
	if rc != 0 {
		return 0;
	}
	(ts.tv_sec as u64)
		.saturating_mul(1_000_000)
		.saturating_add((ts.tv_nsec as u64) / 1_000)
}

fn process_minor_page_faults() -> u64 {
	let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
	// SAFETY: `RUSAGE_SELF` writes into the initialized `rusage` struct.
	let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
	if rc != 0 {
		return 0;
	}
	// SAFETY: `getrusage` succeeded and populated `usage`.
	let usage = unsafe { usage.assume_init() };
	usage.ru_minflt.max(0) as u64
}

fn summarize_us(samples: &mut [f64]) -> LatencySummary {
	if samples.is_empty() {
		return LatencySummary {
			p50_us: 0.0,
			p95_us: 0.0,
			p99_us: 0.0,
			mean_us: 0.0,
		};
	}
	samples.sort_by(|a, b| a.total_cmp(b));
	let mean_us = samples.iter().sum::<f64>() / samples.len() as f64;
	LatencySummary {
		p50_us: percentile_sorted(samples, 0.50),
		p95_us: percentile_sorted(samples, 0.95),
		p99_us: percentile_sorted(samples, 0.99),
		mean_us,
	}
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
	if sorted.is_empty() {
		return 0.0;
	}
	let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
	sorted[idx.min(sorted.len() - 1)]
}

/// Deterministic pseudo-random payload so compression/zero-page optimizations cannot skew results.
fn build_synthetic_frame(len: usize) -> Vec<u8> {
	let mut state = 0x9e37_79b9_7f4a_7c15u64;
	let mut out = vec![0u8; len];
	for byte in &mut out {
		state ^= state >> 12;
		state ^= state << 25;
		state ^= state >> 27;
		*byte = ((state.wrapping_mul(0x2545_f491_4f6c_dd1d)) >> 56) as u8;
	}
	out
}

/// Verify that one erased data shard per FEC block can be reconstructed identically via Reed-Solomon.
fn verify_fec_recovery(packetizer: &mut Packetizer, payload: &[u8], config: &TransportBenchConfig) -> bool {
	if config.encrypt || config.fec_percentage == 0 {
		return true;
	}
	let mut seq = 1u32;
	let Ok(batch) = packetizer.packetize(
		payload,
		true,
		config.packet_size,
		config.minimum_fec_packets,
		config.fec_percentage,
		1,
		&mut seq,
		90_000,
		0,
	) else {
		return false;
	};
	let shard_size = batch.shard_size();
	let shards: Vec<&[u8]> = batch.as_bytes().chunks_exact(shard_size).collect();
	if shards.is_empty() {
		return false;
	}

	let mut offset = 0usize;
	while offset < shards.len() {
		let first = shards[offset];
		if first.len() < PAYLOAD_OFFSET {
			return false;
		}
		let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
		let data_shards = ((fec_info >> 22) & 0x3ff) as usize;
		let fec_pct = ((fec_info >> 4) & 0xff) as usize;
		if data_shards == 0 {
			return false;
		}
		let parity_shards = (data_shards * fec_pct).div_ceil(100);
		let block_total = data_shards + parity_shards;
		if offset + block_total > shards.len() {
			return false;
		}
		if parity_shards > 0 {
			let Ok(rs) = ReedSolomon::new(data_shards, parity_shards) else {
				return false;
			};
			// Parity shards have RTP and NvVideoPacket headers patched after FEC encoding,
			// so verify exact byte-for-byte recovery over the payload region.
			let original = shards[offset][PAYLOAD_OFFSET..].to_vec();
			let mut block: Vec<Option<Vec<u8>>> = shards[offset..offset + block_total]
				.iter()
				.map(|s| Some(s[PAYLOAD_OFFSET..].to_vec()))
				.collect();
			// Erase the first data shard in this block and reconstruct it.
			block[0] = None;
			if rs.reconstruct(&mut block).is_err() {
				return false;
			}
			if block[0].as_deref() != Some(original.as_slice()) {
				return false;
			}
		}
		offset += block_total;
	}
	true
}

/// Run the deterministic loopback video transport benchmark and return structured metrics.
pub async fn run_transport_benchmark(config: TransportBenchConfig) -> Result<TransportBenchReport, String> {
	if !VideoStreamConfig::valid_packet_size(config.packet_size) {
		return Err(format!("invalid packet size: {}", config.packet_size));
	}

	let frame_bytes = config.frame_bytes();
	let frame_payload = build_synthetic_frame(frame_bytes);

	let keys = SessionKeyData {
		remote_input_key: vec![0x42u8; 16],
		remote_input_key_id: 1,
	};
	let (_keys_tx, keys_rx) = watch::channel(keys);
	let mut packetizer = Packetizer::new(config.encrypt, keys_rx);

	let fec_recovery_ok = verify_fec_recovery(&mut packetizer, &frame_payload, &config);

	let recv_sock = StdUdpSocket::bind("127.0.0.1:0").map_err(|e| format!("bind receiver: {e}"))?;
	let _ = socket2::SockRef::from(&recv_sock).set_recv_buffer_size(8 * 1024 * 1024);
	recv_sock
		.set_read_timeout(Some(Duration::from_millis(250)))
		.map_err(|e| format!("set receiver timeout: {e}"))?;
	let recv_addr = recv_sock.local_addr().map_err(|e| format!("receiver addr: {e}"))?;

	let sender = UdpGsoSocket::new("127.0.0.1", 0)
		.await
		.map_err(|()| "failed to initialize UdpGsoSocket".to_string())?;
	sender.grow_send_buffer(8 * 1024 * 1024);

	let (expect_tx, expect_rx) = std_mpsc::channel::<FrameExpectation>();
	let (receipt_tx, receipt_rx) = std_mpsc::channel::<FrameReceipt>();

	let recv_thread = std::thread::spawn(move || {
		let mut buf = vec![0u8; 65_536];
		while let Ok(exp) = expect_rx.recv() {
			let mut received = 0usize;
			let mut ttfp_us = 0.0f64;
			let mut ttldp_us = 0.0f64;
			while received < exp.expected_total_packets {
				match recv_sock.recv(&mut buf) {
					Ok(_) => {
						let elapsed_us = exp.frame_start.elapsed().as_secs_f64() * 1_000_000.0;
						received += 1;
						if received == 1 {
							ttfp_us = elapsed_us;
						}
						if received == exp.expected_data_packets {
							ttldp_us = elapsed_us;
						}
					},
					Err(_) => break,
				}
			}
			if received > 0 && ttldp_us == 0.0 {
				ttldp_us = exp.frame_start.elapsed().as_secs_f64() * 1_000_000.0;
			}
			if receipt_tx
				.send(FrameReceipt {
					received_packets: received,
					ttfp_us,
					ttldp_us,
				})
				.is_err()
			{
				break;
			}
		}
	});

	let total_frames = config.warmup_frames + config.frames;
	let mut sequence_number = 1u32;
	let mut packetize_samples = Vec::with_capacity(config.frames as usize);
	let mut send_samples = Vec::with_capacity(config.frames as usize);
	let mut ttfp_samples = Vec::with_capacity(config.frames as usize);
	let mut ttldp_samples = Vec::with_capacity(config.frames as usize);

	let mut packets_sent = 0u64;
	let mut packets_received = 0u64;
	let mut wire_bytes_total = 0u64;
	let mut gso_fallbacks = 0u64;
	let mut sender_cpu_us_total = 0u64;
	let mut minflt_before = 0u64;

	let requested_shard_payload_size = config.packet_size - 16;
	let expected_data_packets = (8 + frame_bytes).div_ceil(requested_shard_payload_size);
	let mut known_shard_count: Option<usize> = None;

	for i in 0..total_frames {
		let measured = i >= config.warmup_frames;
		if i == config.warmup_frames {
			minflt_before = process_minor_page_faults();
		}

		let frame_number = i + 1;
		let is_key_frame = i % 60 == 0;
		let rtp_timestamp = frame_number.wrapping_mul(90_000 / config.fps.max(1));

		let cpu_start = if measured { thread_cpu_us() } else { 0 };
		let frame_start = Instant::now();

		// Pre-arm receiver before packetize() once shard_count is known so it is
		// already blocked in recv() when send_batch() fires (avoids loopback drops
		// when kernel net.core.rmem_max is at its 208 KiB Linux default).
		if let Some(expected_total_packets) = known_shard_count {
			expect_tx
				.send(FrameExpectation {
					expected_total_packets,
					expected_data_packets: expected_data_packets.min(expected_total_packets),
					frame_start,
				})
				.map_err(|e| format!("signal receiver: {e}"))?;
		}

		let batch = packetizer
			.packetize(
				&frame_payload,
				is_key_frame,
				config.packet_size,
				config.minimum_fec_packets,
				config.fec_percentage,
				frame_number,
				&mut sequence_number,
				rtp_timestamp,
				0,
			)
			.map_err(|()| format!("packetize failed on frame {frame_number}"))?;
		let packetize_us = frame_start.elapsed().as_secs_f64() * 1_000_000.0;

		let shard_count = batch.shard_count();
		let wire_bytes = batch.as_bytes().len() as u64;

		if known_shard_count.is_none() {
			known_shard_count = Some(shard_count);
			expect_tx
				.send(FrameExpectation {
					expected_total_packets: shard_count,
					expected_data_packets: expected_data_packets.min(shard_count),
					frame_start,
				})
				.map_err(|e| format!("signal receiver: {e}"))?;
		}

		let send_start = Instant::now();
		let fallbacks = sender.send_batch(&batch, recv_addr).await;
		let send_us = send_start.elapsed().as_secs_f64() * 1_000_000.0;
		let cpu_delta = if measured {
			thread_cpu_us().saturating_sub(cpu_start)
		} else {
			0
		};

		let receipt = receipt_rx.recv().map_err(|e| format!("receive frame receipt: {e}"))?;

		if measured {
			packets_sent += shard_count as u64;
			packets_received += receipt.received_packets as u64;
			wire_bytes_total += wire_bytes;
			gso_fallbacks += fallbacks as u64;
			sender_cpu_us_total += cpu_delta;
			packetize_samples.push(packetize_us);
			send_samples.push(send_us);
			ttfp_samples.push(receipt.ttfp_us);
			ttldp_samples.push(receipt.ttldp_us);
		}
	}

	let minflt_after = process_minor_page_faults();
	drop(expect_tx);
	let _ = recv_thread.join();

	let measured_frames = config.frames.max(1) as f64;
	Ok(TransportBenchReport {
		config,
		frame_bytes,
		packets_sent,
		packets_received,
		packets_dropped: packets_sent.saturating_sub(packets_received),
		wire_bytes_total,
		gso_fallbacks,
		sender_cpu_us_per_frame: sender_cpu_us_total as f64 / measured_frames,
		minor_page_faults_per_frame: minflt_after.saturating_sub(minflt_before) as f64 / measured_frames,
		packetize: summarize_us(&mut packetize_samples),
		send: summarize_us(&mut send_samples),
		ttfp: summarize_us(&mut ttfp_samples),
		ttldp: summarize_us(&mut ttldp_samples),
		fec_recovery_ok,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn loopback_transport_bench_delivers_intact_and_recovers_fec() {
		let cfg = TransportBenchConfig {
			frames: 10,
			warmup_frames: 2,
			..TransportBenchConfig::preset_1440p120()
		};
		let report = run_transport_benchmark(cfg)
			.await
			.expect("transport bench should succeed");
		assert_eq!(report.packets_dropped, 0);
		assert!(report.packets_sent > 0);
		assert_eq!(report.packets_sent, report.packets_received);
		assert!(report.fec_recovery_ok);
	}
}
