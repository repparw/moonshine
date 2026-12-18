//! Deterministic CPU and loopback UDP benchmark for Moonshine's video transport path.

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransportBenchConfig {
	pub frames: u32,
	pub warmup_frames: u32,
	pub fps: u32,
	pub bitrate_mbps: u32,
	pub packet_size: usize,
	pub fec_percentage: u8,
	pub minimum_fec_packets: u32,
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
	pub fn preset_4k60() -> Self {
		Self {
			fps: 60,
			bitrate_mbps: 150,
			..Self::default()
		}
	}

	pub fn preset_1440p120() -> Self {
		Self {
			fps: 120,
			bitrate_mbps: 150,
			..Self::default()
		}
	}

	pub fn frame_bytes(&self) -> usize {
		let fps = usize::try_from(self.fps.max(1)).unwrap_or(1);
		let bps = usize::try_from(self.bitrate_mbps).unwrap_or(150) * 1_000_000;
		(bps / 8 / fps).max(1)
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatencySummary {
	pub p50_us: f64,
	pub p95_us: f64,
	pub p99_us: f64,
	pub mean_us: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransportBenchReport {
	pub config: TransportBenchConfig,
	pub frame_bytes: usize,
	pub packets_sent: u64,
	pub packets_received: u64,
	pub packets_dropped: u64,
	pub wire_bytes_total: u64,
	pub gso_fallbacks: u64,
	pub sender_cpu_us_per_frame: f64,
	pub minor_page_faults_per_frame: f64,
	pub packetize: LatencySummary,
	pub send: LatencySummary,
	pub ttfp: LatencySummary,
	pub ttldp: LatencySummary,
	pub fec_recovery_ok: bool,
}

fn thread_cpu_us() -> u64 {
	let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `ts` is a valid mutable `timespec` for `CLOCK_THREAD_CPUTIME_ID`.
	if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
		return 0;
	}
	(ts.tv_sec as u64)
		.saturating_mul(1_000_000)
		.saturating_add((ts.tv_nsec as u64) / 1_000)
}

fn process_minor_page_faults() -> u64 {
	let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
	// SAFETY: `RUSAGE_SELF` writes into the initialized `rusage` struct.
	if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
		return 0;
	}
	// SAFETY: `getrusage` succeeded and populated `usage`.
	unsafe { usage.assume_init() }.ru_minflt.max(0) as u64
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
	let pct = |p: f64| samples[(((samples.len() - 1) as f64 * p).round() as usize).min(samples.len() - 1)];
	LatencySummary {
		p50_us: pct(0.50),
		p95_us: pct(0.95),
		p99_us: pct(0.99),
		mean_us: samples.iter().sum::<f64>() / samples.len() as f64,
	}
}

fn build_synthetic_frame(len: usize) -> Vec<u8> {
	let mut state = 0x9e37_79b9_7f4a_7c15u64;
	(0..len)
		.map(|_| {
			state ^= state >> 12;
			state ^= state << 25;
			state ^= state >> 27;
			(state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
		})
		.collect()
}

/// Verify that one erased data shard per FEC block reconstructs byte-for-byte over the payload.
fn verify_fec_recovery(packetizer: &mut Packetizer, payload: &[u8], cfg: &TransportBenchConfig) -> bool {
	if cfg.encrypt || cfg.fec_percentage == 0 {
		return true;
	}
	let mut seq = 1u32;
	let Ok(batch) = packetizer.packetize(
		payload,
		true,
		cfg.packet_size,
		cfg.minimum_fec_packets,
		cfg.fec_percentage,
		1,
		&mut seq,
		90_000,
		0,
	) else {
		return false;
	};
	let shards: Vec<&[u8]> = batch.as_bytes().chunks_exact(batch.shard_size()).collect();
	let mut offset = 0usize;
	while offset < shards.len() {
		let first = shards[offset];
		if first.len() < PAYLOAD_OFFSET {
			return false;
		}
		let fec_info = u32::from_le_bytes(first[NV_PACKET_OFFSET + 12..NV_PACKET_OFFSET + 16].try_into().unwrap());
		let data_shards = ((fec_info >> 22) & 0x3ff) as usize;
		let parity_shards = (data_shards * ((fec_info >> 4) & 0xff) as usize).div_ceil(100);
		let block_total = data_shards + parity_shards;
		if data_shards == 0 || offset + block_total > shards.len() {
			return false;
		}
		if parity_shards > 0 {
			let Ok(rs) = ReedSolomon::new(data_shards, parity_shards) else {
				return false;
			};
			let original = shards[offset][PAYLOAD_OFFSET..].to_vec();
			let mut block: Vec<Option<Vec<u8>>> = shards[offset..offset + block_total]
				.iter()
				.map(|s| Some(s[PAYLOAD_OFFSET..].to_vec()))
				.collect();
			block[0] = None;
			if rs.reconstruct(&mut block).is_err() || block[0].as_deref() != Some(original.as_slice()) {
				return false;
			}
		}
		offset += block_total;
	}
	!shards.is_empty()
}

/// Run the deterministic loopback video transport benchmark and return structured metrics.
pub async fn run_transport_benchmark(config: TransportBenchConfig) -> Result<TransportBenchReport, String> {
	if !VideoStreamConfig::valid_packet_size(config.packet_size) {
		return Err(format!("invalid packet size: {}", config.packet_size));
	}

	let frame_bytes = config.frame_bytes();
	let frame_payload = build_synthetic_frame(frame_bytes);
	let (_keys_tx, keys_rx) = watch::channel(SessionKeyData {
		remote_input_key: vec![0x42u8; 16],
		remote_input_key_id: 1,
	});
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

	let (expect_tx, expect_rx) = std_mpsc::channel::<(usize, usize, Instant)>();
	let (receipt_tx, receipt_rx) = std_mpsc::channel::<(usize, f64, f64)>();

	let recv_thread = std::thread::spawn(move || {
		let mut buf = vec![0u8; 65_536];
		while let Ok((expected_total, expected_data, frame_start)) = expect_rx.recv() {
			let (mut received, mut ttfp_us, mut ttldp_us) = (0usize, 0.0f64, 0.0f64);
			while received < expected_total && recv_sock.recv(&mut buf).is_ok() {
				let us = frame_start.elapsed().as_secs_f64() * 1_000_000.0;
				received += 1;
				if received == 1 {
					ttfp_us = us;
				}
				if received == expected_data {
					ttldp_us = us;
				}
			}
			if received > 0 && ttldp_us == 0.0 {
				ttldp_us = frame_start.elapsed().as_secs_f64() * 1_000_000.0;
			}
			if receipt_tx.send((received, ttfp_us, ttldp_us)).is_err() {
				break;
			}
		}
	});

	let cap = config.frames as usize;
	let (mut packetize_us_v, mut send_us_v, mut ttfp_us_v, mut ttldp_us_v) = (
		Vec::with_capacity(cap),
		Vec::with_capacity(cap),
		Vec::with_capacity(cap),
		Vec::with_capacity(cap),
	);
	let (mut packets_sent, mut packets_received, mut wire_bytes_total, mut gso_fallbacks) = (0u64, 0u64, 0u64, 0u64);
	let (mut sender_cpu_us_total, mut minflt_before, mut sequence_number) = (0u64, 0u64, 1u32);
	let expected_data_packets = (8 + frame_bytes).div_ceil(config.packet_size - 16);
	let mut known_shard_count: Option<usize> = None;

	for i in 0..(config.warmup_frames + config.frames) {
		let measured = i >= config.warmup_frames;
		if i == config.warmup_frames {
			minflt_before = process_minor_page_faults();
		}

		let frame_number = i + 1;
		let rtp_timestamp = frame_number.wrapping_mul(90_000 / config.fps.max(1));
		let cpu_start = if measured { thread_cpu_us() } else { 0 };
		let frame_start = Instant::now();

		// Pre-arm receiver before packetize() once shard_count is known so it is parked in recv().
		if let Some(total) = known_shard_count {
			expect_tx
				.send((total, expected_data_packets.min(total), frame_start))
				.map_err(|e| format!("signal receiver: {e}"))?;
		}

		let batch = packetizer
			.packetize(
				&frame_payload,
				i % 60 == 0,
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

		if known_shard_count.is_none() {
			known_shard_count = Some(shard_count);
			expect_tx
				.send((shard_count, expected_data_packets.min(shard_count), frame_start))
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

		let (received, ttfp_us, ttldp_us) = receipt_rx.recv().map_err(|e| format!("receive frame receipt: {e}"))?;
		if measured {
			packets_sent += shard_count as u64;
			packets_received += received as u64;
			wire_bytes_total += batch.as_bytes().len() as u64;
			gso_fallbacks += fallbacks as u64;
			sender_cpu_us_total += cpu_delta;
			packetize_us_v.push(packetize_us);
			send_us_v.push(send_us);
			ttfp_us_v.push(ttfp_us);
			ttldp_us_v.push(ttldp_us);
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
		packetize: summarize_us(&mut packetize_us_v),
		send: summarize_us(&mut send_us_v),
		ttfp: summarize_us(&mut ttfp_us_v),
		ttldp: summarize_us(&mut ttldp_us_v),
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
