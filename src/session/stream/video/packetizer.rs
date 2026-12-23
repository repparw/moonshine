use fec_rs::ReedSolomon;
use std::collections::{HashMap, hash_map::Entry};
use std::time::Instant;

use crate::session::SessionKeysReceiver;
use crate::session::stream::cipher::{Aead, Cipher};

use crate::session::stream::video::gf16;
use crate::session::stream::video::shard_batch::{ShardBatch, ShardBuf};

/// Maximum allowed number of shards in the encoder (data + parity).
pub(crate) const MAX_SHARDS: usize = 255;

pub(crate) const NV_VIDEO_PACKET_SIZE: usize = 16;
/// The multiFecFlags of every packet.
const MULTI_FEC_FLAGS: u8 = 0x10;
/// In multiFecFlags: a PyroWave packet starts with a block (record framing).
const RECORD_START: u8 = 0x80;
const RTP_HEADER_SIZE: usize = 12;
const PADDING_SIZE: usize = 4;
/// Byte offset where the NvVideoPacket starts within a shard.
const NV_PACKET_OFFSET: usize = RTP_HEADER_SIZE + PADDING_SIZE;
/// Byte offset where the payload starts within a shard.
const PAYLOAD_OFFSET: usize = NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE;

/// Size of the per-shard encryption prefix: iv(12) + frameNumber(4) + tag(16).
const ENC_PREFIX_SIZE: usize = 12 + 4 + 16;

/// Two-bit current and last block indices in `multiFecBlocks`.
const MAX_FEC_BLOCKS: usize = 4;
/// Ten-bit data count in `fecInfo`; zero does not represent 1024.
const MAX_DATA_SHARDS_PER_BLOCK: usize = 1023;

/// Choose the wire percentage first: Moonlight derives parity as
/// ceil(data * percentage / 100). Some counts cannot be expressed by an
/// eight-bit percentage, so the client minimum is bounded by both limits.
fn fec_parameters(data_shards: usize, percentage: u8, minimum: u32) -> (usize, usize) {
	let max_parity = MAX_SHARDS.saturating_sub(data_shards);
	let minimum = (minimum as usize).min(max_parity);
	let minimum_percentage = if minimum == 0 {
		0
	} else {
		(minimum - 1) * 100 / data_shards + 1
	};
	let max_percentage = (max_parity * 100 / data_shards).min(u8::MAX as usize);
	let percentage = (percentage as usize).max(minimum_percentage).min(max_percentage);
	((data_shards * percentage).div_ceil(100), percentage)
}

#[repr(u8)]
enum RtpFlag {
	ContainsPicData = 0x1,
	EndOfFrame = 0x2,
	StartOfFrame = 0x4,
}

/// In `extraFlags`: the frame is a long-term reference the client acknowledges with control
/// message 0x0350 once it decoded it.
pub(crate) const EXTRA_FLAG_LTR_FRAME: u8 = 0x01;

/// The frame types of the video frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
	Predicted = 1,
	Key = 2,
	/// The first frame after a reference frame invalidation: the client drops frames
	/// until it receives one.
	Recovery = 5,
}

#[derive(Debug)]
#[repr(C)]
struct VideoFrameHeader {
	header_type: u8,
	frame_processing_latency: u16,
	frame_type: u8,
	last_payload_len: u32,
}

const VIDEO_FRAME_HEADER_SIZE: usize = 8;

impl VideoFrameHeader {
	fn serialize(&self, buffer: &mut [u8]) {
		buffer[0] = self.header_type;
		buffer[1..3].copy_from_slice(&self.frame_processing_latency.to_le_bytes());
		buffer[3] = self.frame_type;
		buffer[4..8].copy_from_slice(&self.last_payload_len.to_le_bytes());
	}
}

/// Write an RTP header directly into a byte slice at offset 0.
fn write_rtp_header(buf: &mut [u8], sequence_number: u16, timestamp: u32) {
	buf[0] = 0x90;
	buf[1] = 0; // packet_type
	buf[2..4].copy_from_slice(&sequence_number.to_be_bytes());
	buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
	buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // ssrc
}

/// Write an NvVideoPacket directly into a byte slice.
#[allow(clippy::too_many_arguments)]
fn write_nv_video_packet(
	buf: &mut [u8],
	stream_packet_index: u32,
	frame_index: u32,
	flags: u8,
	extra_flags: u8,
	multi_fec_flags: u8,
	multi_fec_blocks: u8,
	fec_info: u32,
) {
	buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
	buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
	buf[8] = flags;
	buf[9] = extra_flags;
	buf[10] = multi_fec_flags;
	buf[11] = multi_fec_blocks;
	buf[12..16].copy_from_slice(&fec_info.to_le_bytes());
}

/// Copy bytes from the logical [header ++ encoded_data] stream into a
/// destination slice, without materializing the concatenation.
fn copy_header_and_data(
	dst: &mut [u8],
	header: &[u8; VIDEO_FRAME_HEADER_SIZE],
	encoded_data: &[u8],
	offset: usize,
	len: usize,
) {
	let total = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
	let end = (offset + len).min(total);
	let mut written = 0;

	if offset < VIDEO_FRAME_HEADER_SIZE {
		let header_end = VIDEO_FRAME_HEADER_SIZE.min(end);
		let n = header_end - offset;
		dst[written..written + n].copy_from_slice(&header[offset..header_end]);
		written += n;
		if end > VIDEO_FRAME_HEADER_SIZE {
			let n = end - VIDEO_FRAME_HEADER_SIZE;
			dst[written..written + n].copy_from_slice(&encoded_data[..n]);
		}
	} else {
		let data_start = offset - VIDEO_FRAME_HEADER_SIZE;
		let data_end = end - VIDEO_FRAME_HEADER_SIZE;
		let n = data_end - data_start;
		dst[written..written + n].copy_from_slice(&encoded_data[data_start..data_end]);
	}
}

/// The most bytes of a frame that still get their FEC share with `packet_size` packets: four
/// blocks of data and parity. An eighth is kept free for PyroWave's padding records.
pub(crate) fn frame_capacity(packet_size: usize, fec_percentage: u8) -> usize {
	let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
	let bytes = MAX_FEC_BLOCKS * data_shards_per_block * packet_size.saturating_sub(NV_VIDEO_PACKET_SIZE);
	(bytes - bytes / 8).saturating_sub(VIDEO_FRAME_HEADER_SIZE)
}

#[derive(Clone, Copy)]
struct BlockSpec {
	block_index: usize,
	start: usize,
	end: usize,
	nr_data_shards: usize,
	nr_parity_shards: usize,
	fec_percentage: usize,
	shard_offset: usize,
	data_seq_start: u32,
	parity_seq_start: u32,
}

impl BlockSpec {
	fn total_shards(&self) -> usize {
		self.nr_data_shards + self.nr_parity_shards
	}
}

#[allow(clippy::too_many_arguments)]
fn write_data_shards(
	shard_buf: &mut ShardBuf,
	spec: &BlockSpec,
	last_block_index: u8,
	extra_flags: u8,
	record_starts: Option<&[bool]>,
	requested_shard_payload_size: usize,
	packet_data_len: usize,
	header_bytes: &[u8; VIDEO_FRAME_HEADER_SIZE],
	encoded_data: &[u8],
	frame_number: u32,
	rtp_timestamp: u32,
) {
	let mut seq = spec.data_seq_start;
	for (block_shard_index, data_shard_index) in (spec.start..spec.end).enumerate() {
		let payload_start = data_shard_index * requested_shard_payload_size;
		let payload_len = requested_shard_payload_size.min(packet_data_len - payload_start);

		let shard = shard_buf.shard_mut(block_shard_index);

		// Write RTP header.
		write_rtp_header(shard, seq as u16, rtp_timestamp);

		// Padding (4 bytes of zeros) is already zeroed.

		// Write NvVideoPacket header.
		let mut flags = RtpFlag::ContainsPicData as u8;
		if block_shard_index == 0 {
			flags |= RtpFlag::StartOfFrame as u8;
		}
		if block_shard_index == spec.nr_data_shards - 1 {
			flags |= RtpFlag::EndOfFrame as u8;
		}
		write_nv_video_packet(
			&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
			seq << 8,
			frame_number,
			flags,
			extra_flags,
			// A PyroWave packet that starts with a block is marked for record framing.
			if record_starts.is_some_and(|starts| starts.get(data_shard_index) == Some(&true)) {
				MULTI_FEC_FLAGS | RECORD_START
			} else {
				MULTI_FEC_FLAGS
			},
			((spec.block_index as u8) << 4) | last_block_index,
			(block_shard_index << 12 | spec.nr_data_shards << 22 | spec.fec_percentage << 4) as u32,
		);

		// Copy payload from [header ++ encoded_data].
		copy_header_and_data(
			&mut shard[PAYLOAD_OFFSET..],
			header_bytes,
			encoded_data,
			payload_start,
			payload_len,
		);

		// Remaining bytes are already zero (padding for undersized last shard).

		seq = seq.wrapping_add(1);
	}
}

fn patch_parity_headers(shard_buf: &mut ShardBuf, spec: &BlockSpec, last_block_index: u8, frame_number: u32) {
	let mut seq = spec.parity_seq_start;
	for block_shard_index in 0..spec.nr_parity_shards {
		let shard = shard_buf.shard_mut(spec.nr_data_shards + block_shard_index);

		// RTP header.
		shard[0] = 0x90;
		shard[1] = 0; // packet_type
		shard[2..4].copy_from_slice(&(seq as u16).to_be_bytes());

		// NvVideoPacket fields that Moonlight needs.
		let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
		nv[4..8].copy_from_slice(&frame_number.to_le_bytes()); // frame_index
		nv[11] = ((spec.block_index as u8) << 4) | last_block_index; // multi_fec_blocks
		let fec_info = ((spec.nr_data_shards + block_shard_index) << 12
			| spec.nr_data_shards << 22
			| spec.fec_percentage << 4) as u32;
		nv[12..16].copy_from_slice(&fec_info.to_le_bytes()); // fec_info

		seq = seq.wrapping_add(1);
	}
}

pub(crate) struct Packetizer {
	fec_encoders: HashMap<(usize, usize), ReedSolomon>,
	/// Watch channel for encryption keys — read eagerly per `packetize()` call.
	keys_rx: SessionKeysReceiver,
	/// Whether video encryption is enabled by the client.
	encrypt: bool,
	/// The AEAD of video encryption (AES-128-GCM, or ChaCha20-Poly1305 for a client that picked
	/// it), `None` when disabled or uninitialized.
	cipher: Option<Aead>,
	/// Last seen `remote_input_key_id` — used to detect key rotation.
	last_key_id: i64,
	/// The cipher `cipher` was made for.
	last_cipher: Cipher,
	/// Monotonically increasing IV counter (one increment per encrypted shard).
	gcm_iv_counter: u64,
	/// The GF(2^16) encoder, reshaped for each block.
	gf16_encoder: Option<reed_solomon_simd::ReedSolomonEncoder>,
}

impl Packetizer {
	pub fn new(encrypt: bool, keys_rx: SessionKeysReceiver) -> Self {
		Self {
			fec_encoders: HashMap::new(),
			keys_rx,
			encrypt,
			cipher: None,
			last_key_id: i64::MIN,
			last_cipher: Cipher::default(),
			gcm_iv_counter: 0,
			gf16_encoder: None,
		}
	}

	/// Update the cipher if the encryption key has rotated.
	/// Called eagerly at the start of each `packetize()` call.
	fn maybe_update_cipher(&mut self) {
		if !self.encrypt {
			return;
		}
		let keys = &*self.keys_rx.borrow();
		let cipher = keys.ciphers.cipher;
		let new_key = keys.remote_input_key_id != self.last_key_id;
		if !new_key && cipher == self.last_cipher {
			return;
		}
		self.last_key_id = keys.remote_input_key_id;
		self.last_cipher = cipher;
		self.cipher = Aead::session(cipher, keys);
		if self.cipher.is_none() {
			tracing::error!(
				"Video encryption key must be exactly 16 bytes, got {}",
				keys.remote_input_key.len()
			);
			return;
		}
		// Only a new key starts the IV counter again: a change of cipher alone may return to a key
		// that sealed with the counter's earlier values.
		if new_key {
			self.gcm_iv_counter = 0;
		}
		tracing::debug!(
			"Video encryption cipher updated for key_id={}: {cipher:?}",
			self.last_key_id
		);
	}

	/// Pre-create FEC encoders for all possible block sizes to avoid
	/// expensive ReedSolomon matrix construction during frame processing.
	/// Frames that need more than four blocks have larger blocks with less
	/// parity, so every size that can carry parity is covered.
	pub fn warm_up(&mut self, fec_percentage: u8, minimum_fec_packets: u32) {
		for nr_data_shards in 1..MAX_SHARDS {
			let (nr_parity_shards, _) = fec_parameters(nr_data_shards, fec_percentage, minimum_fec_packets);
			if nr_parity_shards > 0 {
				let _ = self.get_fec_encoder(nr_data_shards, nr_parity_shards);
			}
		}

		tracing::debug!("FEC encoder cache warmed with {} entries.", self.fec_encoders.len());
	}

	/// Packetize an encoded frame into a batch of network-ready shards.
	///
	/// Returns a `ShardBatch` containing all data + parity shards packed
	/// contiguously in a single allocation per frame.
	#[allow(clippy::too_many_arguments)]
	pub fn packetize(
		&mut self,
		encoded_data: &[u8],
		frame_type: FrameType,
		extra_flags: u8,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
		record_starts: Option<&[bool]>,
	) -> Result<ShardBatch, ()> {
		// Eagerly read current encryption key and update cipher if rotated.
		self.maybe_update_cipher();

		tracing::trace!(
			"Packetizing frame {}, size={}, type={:?}",
			frame_number,
			encoded_data.len(),
			frame_type
		);

		let requested_shard_payload_size = requested_packet_size - NV_VIDEO_PACKET_SIZE;
		let packet_data_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let last_shard_size = packet_data_len % requested_shard_payload_size;
		let last_shard_size = if last_shard_size == 0 {
			requested_shard_payload_size
		} else {
			last_shard_size
		};

		let video_frame_header = VideoFrameHeader {
			header_type: 0x01,
			frame_processing_latency,
			frame_type: frame_type as u8,
			last_payload_len: last_shard_size as u32,
		};

		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		video_frame_header.serialize(&mut header_bytes);

		// The total size of a shard (RTP + padding + NvVideoPacket + payload).
		let requested_shard_size = PAYLOAD_OFFSET + requested_shard_payload_size;

		// When encryption is enabled, reserve space for the per-shard prefix.
		let prefix_size = if self.cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };

		let nr_data_shards = packet_data_len.div_ceil(requested_shard_payload_size);
		assert!(nr_data_shards != 0);
		if nr_data_shards > MAX_FEC_BLOCKS * MAX_DATA_SHARDS_PER_BLOCK {
			tracing::warn!("Encoded frame {frame_number} needs {nr_data_shards} packets, exceeding the wire limit.");
			return Err(());
		}

		// As few blocks as the percentage allows, split evenly so every block
		// gets the same protection (RFC 5052, section 9.1). A frame that needs
		// more than four blocks gets four larger ones, each with the parity that
		// still fits, and none once a block is too large for any.
		let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
		let nr_blocks = nr_data_shards.div_ceil(data_shards_per_block).min(MAX_FEC_BLOCKS);
		let (shards_per_block, larger_blocks) = (nr_data_shards / nr_blocks, nr_data_shards % nr_blocks);
		// Last block occupies bits 6-7, current block bits 4-5.
		let last_block_index = (nr_blocks as u8 - 1) << 6;

		tracing::trace!("Sending {nr_blocks} blocks of video data.");

		// Precompute block layouts, total parity, and parity-bearing block count before
		// allocating the frame batch so 1-block and 0-parity frames stay on the single-pass path.
		let mut specs: [Option<BlockSpec>; MAX_FEC_BLOCKS] = [None; MAX_FEC_BLOCKS];
		let mut total_parity = 0usize;
		let mut parity_blocks = 0usize;
		let mut shard_offset = 0usize;
		let mut next_seq = *sequence_number;

		for (block_index, slot) in specs.iter_mut().take(nr_blocks).enumerate() {
			let start = block_index * shards_per_block + block_index.min(larger_blocks);
			let end = start + shards_per_block + usize::from(block_index < larger_blocks);
			let nr_data_shards = end - start;
			assert!(nr_data_shards != 0);

			let (nr_parity_shards, block_fec_percentage) =
				fec_parameters(nr_data_shards, fec_percentage, minimum_fec_packets);
			total_parity += nr_parity_shards;
			if nr_parity_shards > 0 {
				parity_blocks += 1;
			}

			let data_seq_start = next_seq;
			let parity_seq_start = data_seq_start.wrapping_add(nr_data_shards as u32);
			next_seq = parity_seq_start.wrapping_add(nr_parity_shards as u32);

			*slot = Some(BlockSpec {
				block_index,
				start,
				end,
				nr_data_shards,
				nr_parity_shards,
				fec_percentage: block_fec_percentage,
				shard_offset,
				data_seq_start,
				parity_seq_start,
			});
			shard_offset += nr_data_shards + nr_parity_shards;
		}

		let trace_enabled = tracing::enabled!(tracing::Level::TRACE);
		let t_alloc = trace_enabled.then(Instant::now);
		let mut all_shards = ShardBatch::new(nr_data_shards + total_parity, prefix_size + requested_shard_size);
		let total_alloc_us = t_alloc.map_or(0, |t| t.elapsed().as_micros());
		let mut total_data_write_us = 0u128;
		let mut total_fec_encoder_us = 0u128;
		let mut total_fec_compute_us = 0u128;
		let mut total_fec_headers_us = 0u128;

		if parity_blocks < 2 {
			// Single-pass path for 1-block and 0-parity frames so each block stays hot in cache.
			for spec in specs.into_iter().flatten() {
				let total_shards = spec.total_shards();
				let mut shard_buf = all_shards.block_mut(spec.shard_offset, total_shards, prefix_size);

				let t_fec_encoder = trace_enabled.then(Instant::now);
				let encoder = if spec.nr_parity_shards > 0 {
					Some(self.get_fec_encoder(spec.nr_data_shards, spec.nr_parity_shards)?)
				} else {
					None
				};
				if let Some(t) = t_fec_encoder {
					total_fec_encoder_us += t.elapsed().as_micros();
				}
				tracing::trace!(
					"Sending block {} with {} data shards and {} parity shards.",
					spec.block_index,
					spec.nr_data_shards,
					spec.nr_parity_shards
				);

				let t_data_write = trace_enabled.then(Instant::now);
				write_data_shards(
					&mut shard_buf,
					&spec,
					last_block_index,
					extra_flags,
					record_starts,
					requested_shard_payload_size,
					packet_data_len,
					&header_bytes,
					encoded_data,
					frame_number,
					rtp_timestamp,
				);
				if let Some(t) = t_data_write {
					total_data_write_us += t.elapsed().as_micros();
				}

				if let Some(encoder) = encoder {
					// Create FEC-compatible slice views into the flat buffer.
					let mut fec_slices = shard_buf.as_fec_slices();

					let t_fec_compute = trace_enabled.then(Instant::now);
					encoder
						.encode(&mut fec_slices)
						.map_err(|e| tracing::warn!("Failed to encode packet as FEC shards: {e}"))?;
					if let Some(t) = t_fec_compute {
						total_fec_compute_us += t.elapsed().as_micros();
					}

					let t_fec_headers = trace_enabled.then(Instant::now);
					patch_parity_headers(&mut shard_buf, &spec, last_block_index, frame_number);
					if let Some(t) = t_fec_headers {
						total_fec_headers_us += t.elapsed().as_micros();
					}
				}

				self.encrypt(&mut shard_buf, total_shards, frame_number)?;
			}
		} else {
			// Phased path for frames with 2..=4 parity-bearing blocks: build all data shards
			// first so Rayon FEC encodes run back to back without inter-block copy/encrypt
			// gaps that let worker threads cool down.

			// Phase 1: ensure cached encoders and write all data shards in place.
			for spec in specs.iter().flatten() {
				if spec.nr_parity_shards > 0 {
					let t_fec_encoder = trace_enabled.then(Instant::now);
					let _ = self.get_fec_encoder(spec.nr_data_shards, spec.nr_parity_shards)?;
					if let Some(t) = t_fec_encoder {
						total_fec_encoder_us += t.elapsed().as_micros();
					}
				}

				tracing::trace!(
					"Sending block {} with {} data shards and {} parity shards.",
					spec.block_index,
					spec.nr_data_shards,
					spec.nr_parity_shards
				);

				let mut shard_buf = all_shards.block_mut(spec.shard_offset, spec.total_shards(), prefix_size);
				let t_data_write = trace_enabled.then(Instant::now);
				write_data_shards(
					&mut shard_buf,
					spec,
					last_block_index,
					extra_flags,
					record_starts,
					requested_shard_payload_size,
					packet_data_len,
					&header_bytes,
					encoded_data,
					frame_number,
					rtp_timestamp,
				);
				if let Some(t) = t_data_write {
					total_data_write_us += t.elapsed().as_micros();
				}
			}

			// Phase 2: run FEC encodes back to back across all parity-bearing blocks.
			for spec in specs.iter().flatten() {
				if spec.nr_parity_shards == 0 {
					continue;
				}
				let encoder = self
					.fec_encoders
					.get(&(spec.nr_data_shards, spec.nr_parity_shards))
					.expect("FEC encoder cached in phase 1");
				let mut shard_buf = all_shards.block_mut(spec.shard_offset, spec.total_shards(), prefix_size);
				let mut fec_slices = shard_buf.as_fec_slices();

				let t_fec_compute = trace_enabled.then(Instant::now);
				encoder
					.encode(&mut fec_slices)
					.map_err(|e| tracing::warn!("Failed to encode packet as FEC shards: {e}"))?;
				if let Some(t) = t_fec_compute {
					total_fec_compute_us += t.elapsed().as_micros();
				}
			}

			// Phase 3: patch parity headers and encrypt shards in monotonic IV order.
			for spec in specs.iter().flatten() {
				let total_shards = spec.total_shards();
				let mut shard_buf = all_shards.block_mut(spec.shard_offset, total_shards, prefix_size);
				if spec.nr_parity_shards > 0 {
					let t_fec_headers = trace_enabled.then(Instant::now);
					patch_parity_headers(&mut shard_buf, spec, last_block_index, frame_number);
					if let Some(t) = t_fec_headers {
						total_fec_headers_us += t.elapsed().as_micros();
					}
				}

				self.encrypt(&mut shard_buf, total_shards, frame_number)?;
			}
		}

		*sequence_number = next_seq;

		tracing::trace!("Finished sending frame {frame_number}.");
		tracing::trace!(
			"Packetize breakdown: alloc_us={total_alloc_us} data_write_us={total_data_write_us} fec_encoder_us={total_fec_encoder_us} fec_compute_us={total_fec_compute_us} fec_headers_us={total_fec_headers_us}",
		);

		Ok(all_shards)
	}

	/// Packetize an encoded frame with GF(2^16) FEC (see [`gf16`]), for a client that asked for it.
	#[allow(clippy::too_many_arguments)]
	pub fn packetize_gf16(
		&mut self,
		encoded_data: &[u8],
		frame_type: FrameType,
		extra_flags: u8,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
	) -> Result<ShardBatch, ()> {
		self.maybe_update_cipher();

		let shard_size = gf16::shard_size(requested_packet_size - NV_VIDEO_PACKET_SIZE).ok_or(())?;
		let frame_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let nr_data_shards = frame_len.div_ceil(shard_size);
		let Some(blocks) = gf16::blocks(nr_data_shards, fec_percentage, minimum_fec_packets) else {
			tracing::warn!("Encoded frame {frame_number} needs {nr_data_shards} packets, exceeding the wire limit.");
			return Err(());
		};
		let header = VideoFrameHeader {
			header_type: 0x01,
			frame_processing_latency,
			frame_type: frame_type as u8,
			last_payload_len: (frame_len - (nr_data_shards - 1) * shard_size) as u32,
		};
		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		header.serialize(&mut header_bytes);

		let shard_offset = PAYLOAD_OFFSET + gf16::BLOCK_HEADER_SIZE;
		let packet_size = shard_offset + shard_size;
		let prefix_size = if self.cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };
		let block_count = blocks.len();
		// Moonlight's 2-bit block fields cannot count 16 blocks; the block header does.
		let last_block_index = ((block_count - 1).min(3) as u8) << 6;
		let total_parity: usize = blocks.iter().map(|&(_, _, parity)| parity).sum();
		let mut all_shards = ShardBatch::new(nr_data_shards + total_parity, prefix_size + packet_size);
		let mut offset = 0;
		for (block_index, &(start, data_shards, parity_shards)) in blocks.iter().enumerate() {
			let total_shards = data_shards + parity_shards;
			let mut shard_buf = all_shards.block_mut(offset, total_shards, prefix_size);
			offset += total_shards;
			for index in 0..data_shards {
				let offset = (start + index) * shard_size;
				copy_header_and_data(
					&mut shard_buf.shard_mut(index)[shard_offset..],
					&header_bytes,
					encoded_data,
					offset,
					shard_size.min(frame_len - offset),
				);
			}
			if parity_shards > 0 {
				let failed = |e| tracing::warn!("Failed to encode GF(2^16) parity: {e}");
				let encoder = match self.gf16_encoder.as_mut() {
					Some(encoder) => {
						encoder.reset(data_shards, parity_shards, shard_size).map_err(failed)?;
						encoder
					},
					None => self.gf16_encoder.insert(
						reed_solomon_simd::ReedSolomonEncoder::new(data_shards, parity_shards, shard_size)
							.map_err(failed)?,
					),
				};
				for index in 0..data_shards {
					encoder
						.add_original_shard(&shard_buf.shard_mut(index)[shard_offset..])
						.map_err(failed)?;
				}
				let result = encoder.encode().map_err(failed)?;
				for (index, recovery) in result.recovery_iter().enumerate() {
					shard_buf.shard_mut(data_shards + index)[shard_offset..].copy_from_slice(recovery);
				}
			}
			for index in 0..total_shards {
				let shard = shard_buf.shard_mut(index);
				write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);
				let mut flags = RtpFlag::ContainsPicData as u8;
				if index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if index + 1 == data_shards {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					*sequence_number << 8,
					frame_number,
					flags,
					extra_flags,
					MULTI_FEC_FLAGS | gf16::MULTI_FEC_FLAG,
					((block_index.min(3) as u8) << 4) | last_block_index,
					u32::from(fec_percentage) << 4,
				);
				let block = gf16::BlockHeader {
					shard_index: index as u16,
					data_shards: data_shards as u16,
					parity_shards: parity_shards as u16,
					block_index: block_index as u8,
					block_count: block_count as u8,
				};
				shard[PAYLOAD_OFFSET..shard_offset].copy_from_slice(&block.encode());
				*sequence_number += 1;
			}
			self.encrypt(&mut shard_buf, total_shards, frame_number)?;
		}
		Ok(all_shards)
	}

	/// Encrypts each of the `count` shards of `shard_buf` in place, if video encryption is on.
	fn encrypt(&mut self, shard_buf: &mut ShardBuf, count: usize, frame_number: u32) -> Result<(), ()> {
		let Some(cipher) = &self.cipher else {
			return Ok(());
		};
		for shard_index in 0..count {
			// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
			let mut iv = [0u8; 12];
			iv[..8].copy_from_slice(&self.gcm_iv_counter.to_le_bytes());
			iv[11] = b'V';
			self.gcm_iv_counter += 1;

			// Encrypt the shard data in-place, returning a detached 16-byte tag.
			let shard_data = shard_buf.shard_mut(shard_index);
			let tag = cipher
				.seal(&iv, b"", shard_data)
				.ok_or_else(|| tracing::warn!("Failed to encrypt video shard."))?;

			// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
			let prefix = shard_buf.prefix_mut(shard_index);
			prefix[..12].copy_from_slice(&iv);
			prefix[12..16].copy_from_slice(&frame_number.to_le_bytes());
			prefix[16..32].copy_from_slice(&tag);
		}
		Ok(())
	}

	fn get_fec_encoder(&mut self, nr_data_shards: usize, nr_parity_shards: usize) -> Result<&mut ReedSolomon, ()> {
		Ok(match self.fec_encoders.entry((nr_data_shards, nr_parity_shards)) {
			Entry::Occupied(e) => {
				tracing::trace!("Found a FEC encoder for this combination of shards.");
				e.into_mut()
			},
			Entry::Vacant(e) => {
				tracing::trace!("No FEC encoder for this combination of shards, creating a new one.");
				let encoder = e.insert(
					ReedSolomon::new(nr_data_shards, nr_parity_shards)
						.map_err(|e| tracing::warn!("Couldn't create error correction encoder: {e}"))?,
				);
				tracing::trace!("Finished preparing FEC encoder.");

				encoder
			},
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aes_gcm::{
		Aes128Gcm, Key, Nonce,
		aead::{AeadInPlace, KeyInit},
	};
	use std::collections::BTreeMap;

	fn packetizer() -> Packetizer {
		let (_, keys) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: vec![0x42; 16],
			remote_input_key_id: 1,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: Default::default(),
		});
		Packetizer::new(false, keys)
	}

	/// A frame that exactly fills `data_shards` packets of 80 bytes.
	fn frame(data_shards: usize) -> Vec<u8> {
		(0..data_shards * 64 - VIDEO_FRAME_HEADER_SIZE)
			.map(|index| (index % 251) as u8)
			.collect()
	}

	/// The packets of each block, data first, in block order.
	fn blocks(batch: &ShardBatch) -> Vec<Vec<&[u8]>> {
		let mut blocks = BTreeMap::<u8, Vec<&[u8]>>::new();
		for packet in batch.as_bytes().chunks_exact(batch.shard_size()) {
			blocks.entry((packet[27] >> 4) & 3).or_default().push(packet);
		}
		blocks.into_values().collect()
	}

	/// A block's data count and the parity Moonlight derives from its advertised percentage.
	fn counts(packet: &[u8]) -> (usize, usize) {
		let fec_info = u32::from_le_bytes(packet[28..32].try_into().unwrap()) as usize;
		let (data, percentage) = (fec_info >> 22, (fec_info >> 4) & 0xff);
		(data, (data * percentage).div_ceil(100))
	}

	#[test]
	fn frames_are_split_evenly_across_blocks() {
		for (shards, layout) in [
			(600, vec![(200, 40); 3]),
			(900, vec![(225, 30); 4]),
			(1009, vec![(253, 0), (252, 3), (252, 3), (252, 3)]),
			(4092, vec![(1023, 0); 4]),
		] {
			let data = frame(shards);
			let batch = packetizer()
				.packetize(&data, FrameType::Key, 0, 80, 2, 20, 1, &mut 0, 0, 0, None)
				.unwrap();
			let blocks = blocks(&batch);
			let wire: Vec<_> = blocks.iter().map(|block| counts(block[0])).collect();
			assert_eq!(wire, layout, "{shards} data packets");
			let sent: Vec<u8> = blocks
				.iter()
				.flat_map(|block| &block[..counts(block[0]).0])
				.flat_map(|packet| &packet[PAYLOAD_OFFSET..])
				.copied()
				.collect();
			assert!(sent[VIDEO_FRAME_HEADER_SIZE..] == data[..], "{shards} data packets");
		}
	}

	#[test]
	fn encrypted_blocks_match_plaintext_including_parity() {
		// Uneven blocks with different parity counts and a short final payload.
		let mut data = frame(221);
		data.pop();
		let mut encrypted = packetizer();
		encrypted.encrypt = true;
		let plain = packetizer()
			.packetize(&data, FrameType::Key, 0, 80, 2, 20, 7, &mut 0, 0, 0, None)
			.unwrap();
		let batch = encrypted
			.packetize(&data, FrameType::Key, 0, 80, 2, 20, 7, &mut 0, 0, 0, None)
			.unwrap();

		assert_eq!(plain.shard_count(), (111 + 23) + (110 + 22));
		assert_eq!(batch.shard_count(), plain.shard_count());
		assert_eq!(batch.shard_size(), ENC_PREFIX_SIZE + plain.shard_size());
		let cipher = Aead::session(Cipher::default(), &encrypted.keys_rx.borrow()).unwrap();
		let expected = plain.as_bytes().chunks_exact(plain.shard_size());
		let packets = batch.as_bytes().chunks_exact(batch.shard_size());
		for (index, (packet, expected)) in packets.zip(expected).enumerate() {
			let (prefix, ciphertext) = packet.split_at(ENC_PREFIX_SIZE);
			assert_eq!(prefix[..8], (index as u64).to_le_bytes());
			assert_eq!(prefix[12..16], 7u32.to_le_bytes());
			let mut shard = ciphertext.to_vec();
			assert!(cipher.open(
				prefix[..12].try_into().unwrap(),
				b"",
				&mut shard,
				prefix[16..].try_into().unwrap()
			));
			assert_eq!(shard, expected);
		}
	}

	#[test]
	fn gf16_blocks_follow_the_previous_blocks_parity() {
		// 8193 data shards split into 4097 + 4096, with two parity shards per block.
		let mut data = frame(8193);
		data.pop();
		let batch = packetizer()
			.packetize_gf16(&data, FrameType::Key, 0, 88, 2, 0, 7, &mut 0, 0, 0)
			.unwrap();
		assert_eq!(batch.shard_count(), 8193 + 4);
		let payload = PAYLOAD_OFFSET + gf16::BLOCK_HEADER_SIZE;
		let mut restored = Vec::new();
		for (i, packet) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
			let (block, index, count) = if i < 4099 { (0, i, 4097) } else { (1, i - 4099, 4096) };
			let header = gf16::BlockHeader {
				shard_index: index as u16,
				data_shards: count,
				parity_shards: 2,
				block_index: block,
				block_count: 2,
			};
			assert_eq!(packet[PAYLOAD_OFFSET..payload], header.encode());
			if index < usize::from(count) {
				restored.extend_from_slice(&packet[payload..]);
			}
		}
		assert_eq!(&restored[VIDEO_FRAME_HEADER_SIZE..restored.len() - 1], data);
		assert_eq!(restored.last(), Some(&0));
	}

	#[test]
	fn oversized_frame_does_not_consume_sequence_numbers() {
		let mut sequence = 77;
		let result = packetizer().packetize(&frame(4093), FrameType::Key, 0, 80, 2, 20, 1, &mut sequence, 0, 0, None);
		assert!(result.is_err());
		assert_eq!(sequence, 77);
	}

	#[test]
	fn parity_matches_the_advertised_percentage() {
		for (data_shards, percentage, minimum) in
			[(213, 20, 0), (1, 20, 2), (40, 0, 2), (40, 20, u32::MAX), (600, 100, 2)]
		{
			let batch = packetizer()
				.packetize(
					&frame(data_shards),
					FrameType::Key,
					0,
					80,
					minimum,
					percentage,
					1,
					&mut 0,
					0,
					0,
					None,
				)
				.unwrap();
			for block in blocks(&batch) {
				let (data, parity) = counts(block[0]);
				assert_eq!(
					block.len(),
					data + parity,
					"{data_shards} data packets, minimum {minimum}"
				);
				assert!(parity > 0, "{data_shards} data packets, minimum {minimum}");
			}
		}
	}

	fn encrypted_packetizer(
		key: [u8; 16],
		key_id: i64,
	) -> (Packetizer, tokio::sync::watch::Sender<crate::session::SessionKeyData>) {
		let (tx, rx) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: key.to_vec(),
			remote_input_key_id: key_id,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: Default::default(),
		});
		(Packetizer::new(true, rx), tx)
	}

	/// Independent single-pass reference implementation of the wire layout for
	/// bit-for-bit equivalence checks against `Packetizer::packetize`.
	#[allow(clippy::too_many_arguments)]
	fn reference_single_pass(
		encoded_data: &[u8],
		frame_type: FrameType,
		extra_flags: u8,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
		record_starts: Option<&[bool]>,
		cipher: Option<&Aes128Gcm>,
		gcm_iv_counter: &mut u64,
	) -> (Vec<u8>, usize) {
		let payload_size = requested_packet_size - NV_VIDEO_PACKET_SIZE;
		let packet_data_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let last_shard_size = match packet_data_len % payload_size {
			0 => payload_size,
			rem => rem,
		};

		let mut frame_stream = Vec::with_capacity(packet_data_len);
		frame_stream.push(0x01);
		frame_stream.extend_from_slice(&frame_processing_latency.to_le_bytes());
		frame_stream.push(frame_type as u8);
		frame_stream.extend_from_slice(&(last_shard_size as u32).to_le_bytes());
		frame_stream.extend_from_slice(encoded_data);

		let shard_size = PAYLOAD_OFFSET + payload_size;
		let prefix_size = if cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };
		let stride = prefix_size + shard_size;

		let nr_data_shards = packet_data_len.div_ceil(payload_size);
		let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
		let nr_blocks = nr_data_shards.div_ceil(data_shards_per_block).min(MAX_FEC_BLOCKS);
		let (shards_per_block, larger_blocks) = (nr_data_shards / nr_blocks, nr_data_shards % nr_blocks);
		let last_block_index = (nr_blocks as u8 - 1) << 6;

		let mut out = Vec::new();
		for block_index in 0..nr_blocks {
			let start = block_index * shards_per_block + block_index.min(larger_blocks);
			let end = start + shards_per_block + usize::from(block_index < larger_blocks);
			let block_data_shards = end - start;
			let (block_parity_shards, block_fec_pct) =
				fec_parameters(block_data_shards, fec_percentage, minimum_fec_packets);
			let total_shards = block_data_shards + block_parity_shards;

			let mut shards = vec![vec![0u8; shard_size]; total_shards];
			for (block_shard_index, data_shard_index) in (start..end).enumerate() {
				let shard = &mut shards[block_shard_index];
				shard[0] = 0x90;
				shard[1] = 0;
				shard[2..4].copy_from_slice(&(*sequence_number as u16).to_be_bytes());
				shard[4..8].copy_from_slice(&rtp_timestamp.to_be_bytes());
				shard[8..12].copy_from_slice(&0u32.to_be_bytes());

				let mut flags = RtpFlag::ContainsPicData as u8;
				if block_shard_index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if block_shard_index == block_data_shards - 1 {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
				nv[0..4].copy_from_slice(&(*sequence_number << 8).to_le_bytes());
				nv[4..8].copy_from_slice(&frame_number.to_le_bytes());
				nv[8] = flags;
				nv[9] = extra_flags;
				nv[10] = if record_starts.is_some_and(|starts| starts.get(data_shard_index) == Some(&true)) {
					MULTI_FEC_FLAGS | RECORD_START
				} else {
					MULTI_FEC_FLAGS
				};
				nv[11] = ((block_index as u8) << 4) | last_block_index;
				let fec_info = (block_shard_index << 12 | block_data_shards << 22 | block_fec_pct << 4) as u32;
				nv[12..16].copy_from_slice(&fec_info.to_le_bytes());

				let payload_start = data_shard_index * payload_size;
				let payload_end = (payload_start + payload_size).min(frame_stream.len());
				let len = payload_end - payload_start;
				shard[PAYLOAD_OFFSET..PAYLOAD_OFFSET + len].copy_from_slice(&frame_stream[payload_start..payload_end]);

				*sequence_number = sequence_number.wrapping_add(1);
			}

			if block_parity_shards > 0 {
				let encoder = ReedSolomon::new(block_data_shards, block_parity_shards).unwrap();
				encoder.encode(&mut shards).unwrap();
				for parity_idx in 0..block_parity_shards {
					let shard = &mut shards[block_data_shards + parity_idx];
					shard[0] = 0x90;
					shard[1] = 0;
					shard[2..4].copy_from_slice(&(*sequence_number as u16).to_be_bytes());
					let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
					nv[4..8].copy_from_slice(&frame_number.to_le_bytes());
					nv[11] = ((block_index as u8) << 4) | last_block_index;
					let fec_info =
						((block_data_shards + parity_idx) << 12 | block_data_shards << 22 | block_fec_pct << 4) as u32;
					nv[12..16].copy_from_slice(&fec_info.to_le_bytes());
					*sequence_number = sequence_number.wrapping_add(1);
				}
			}

			for mut shard in shards {
				if let Some(cipher) = cipher {
					let mut iv = [0u8; 12];
					iv[..8].copy_from_slice(&gcm_iv_counter.to_le_bytes());
					iv[11] = b'V';
					*gcm_iv_counter += 1;
					let nonce = Nonce::from_slice(&iv);
					let tag = cipher.encrypt_in_place_detached(nonce, b"", &mut shard).unwrap();
					out.extend_from_slice(&iv);
					out.extend_from_slice(&frame_number.to_le_bytes());
					out.extend_from_slice(&tag);
				}
				out.extend_from_slice(&shard);
			}
		}

		(out, stride)
	}

	#[test]
	fn wire_equivalence_plaintext_one_to_four_blocks_and_mixed_parity() {
		struct PlaintextCase {
			data: Vec<u8>,
			frame_type: FrameType,
			extra_flags: u8,
			pkt_size: usize,
			min_fec: u32,
			fec_pct: u8,
			frame_no: u32,
			ts: u32,
			latency: u16,
			record_starts: Option<Vec<bool>>,
		}

		let mut warmed = packetizer();
		warmed.warm_up(20, 2);
		assert_eq!(warmed.fec_encoders.len(), 252);

		let record_starts_300: Vec<bool> = (0..300).map(|i| i % 17 == 0).collect();

		let cases = [
			// 1-block with parity
			PlaintextCase {
				data: frame(50),
				frame_type: FrameType::Predicted,
				extra_flags: 0,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 1,
				ts: 1000,
				latency: 12,
				record_starts: None,
			},
			// 2-block with parity, LTR flag, and PyroWave record starts (multi-block phased path)
			PlaintextCase {
				data: frame(300),
				frame_type: FrameType::Key,
				extra_flags: EXTRA_FLAG_LTR_FRAME,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 2,
				ts: 2000,
				latency: 34,
				record_starts: Some(record_starts_300),
			},
			// 3-block with parity
			PlaintextCase {
				data: frame(600),
				frame_type: FrameType::Recovery,
				extra_flags: 0,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 3,
				ts: 3000,
				latency: 56,
				record_starts: None,
			},
			// 4-block with parity
			PlaintextCase {
				data: frame(900),
				frame_type: FrameType::Key,
				extra_flags: EXTRA_FLAG_LTR_FRAME,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 4,
				ts: 4000,
				latency: 78,
				record_starts: None,
			},
			// Mixed 0-parity + parity: [(253, 0), (252, 3), (252, 3), (252, 3)]
			PlaintextCase {
				data: frame(1009),
				frame_type: FrameType::Key,
				extra_flags: 0,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 5,
				ts: 5000,
				latency: 90,
				record_starts: None,
			},
			// 1-block 0-parity
			PlaintextCase {
				data: frame(50),
				frame_type: FrameType::Predicted,
				extra_flags: EXTRA_FLAG_LTR_FRAME,
				pkt_size: 80,
				min_fec: 0,
				fec_pct: 0,
				frame_no: 6,
				ts: 6000,
				latency: 11,
				record_starts: Some(vec![true, false, true]),
			},
			// 4-block 0-parity
			PlaintextCase {
				data: frame(1020),
				frame_type: FrameType::Key,
				extra_flags: 0,
				pkt_size: 80,
				min_fec: 0,
				fec_pct: 0,
				frame_no: 7,
				ts: 7000,
				latency: 22,
				record_starts: None,
			},
			// Undersized last shard across 2 parity blocks
			PlaintextCase {
				data: (0..19_001).map(|i| (i % 251) as u8).collect(),
				frame_type: FrameType::Recovery,
				extra_flags: 0,
				pkt_size: 80,
				min_fec: 2,
				fec_pct: 20,
				frame_no: 8,
				ts: 8000,
				latency: 33,
				record_starts: None,
			},
		];

		let mut cold = packetizer();
		let mut seq_cold = 100u32;
		let mut seq_warmed = 100u32;
		let mut seq_ref = 100u32;
		let mut iv_ref = 0u64;

		for (idx, case) in cases.iter().enumerate() {
			let batch_cold = cold
				.packetize(
					&case.data,
					case.frame_type,
					case.extra_flags,
					case.pkt_size,
					case.min_fec,
					case.fec_pct,
					case.frame_no,
					&mut seq_cold,
					case.ts,
					case.latency,
					case.record_starts.as_deref(),
				)
				.unwrap();
			let batch_warmed = warmed
				.packetize(
					&case.data,
					case.frame_type,
					case.extra_flags,
					case.pkt_size,
					case.min_fec,
					case.fec_pct,
					case.frame_no,
					&mut seq_warmed,
					case.ts,
					case.latency,
					case.record_starts.as_deref(),
				)
				.unwrap();
			let (ref_bytes, ref_stride) = reference_single_pass(
				&case.data,
				case.frame_type,
				case.extra_flags,
				case.pkt_size,
				case.min_fec,
				case.fec_pct,
				case.frame_no,
				&mut seq_ref,
				case.ts,
				case.latency,
				case.record_starts.as_deref(),
				None,
				&mut iv_ref,
			);

			assert_eq!(batch_cold.shard_size(), ref_stride, "case {idx} shard_size");
			assert_eq!(
				batch_cold.as_bytes(),
				ref_bytes.as_slice(),
				"case {idx} cold wire bytes"
			);
			assert_eq!(
				batch_warmed.as_bytes(),
				ref_bytes.as_slice(),
				"case {idx} warmed wire bytes"
			);
			assert_eq!(seq_cold, seq_ref, "case {idx} cold seq");
			assert_eq!(seq_warmed, seq_ref, "case {idx} warmed seq");
		}
	}

	#[test]
	fn wire_equivalence_encrypted_one_to_four_blocks_and_mixed_parity() {
		let key_bytes = [0xA5u8; 16];
		let cipher = Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(&key_bytes));
		let (mut pkt, _tx) = encrypted_packetizer(key_bytes, 1);

		let cases: &[(Vec<u8>, FrameType, u32)] = &[
			(frame(50), FrameType::Predicted, 10),
			(frame(300), FrameType::Key, 11),
			(frame(600), FrameType::Recovery, 12),
			(frame(900), FrameType::Key, 13),
			(frame(1009), FrameType::Key, 14),
			((0..19_001).map(|i| (i % 239) as u8).collect(), FrameType::Predicted, 15),
		];

		let mut seq = 500u32;
		let mut seq_ref = 500u32;
		let mut iv_ref = 0u64;
		let mut expected_iv = 0u64;

		for (idx, (data, frame_type, frame_no)) in cases.iter().enumerate() {
			let batch = pkt
				.packetize(
					data,
					*frame_type,
					0,
					80,
					2,
					20,
					*frame_no,
					&mut seq,
					*frame_no * 90,
					17,
					None,
				)
				.unwrap();
			let (ref_bytes, ref_stride) = reference_single_pass(
				data,
				*frame_type,
				0,
				80,
				2,
				20,
				*frame_no,
				&mut seq_ref,
				*frame_no * 90,
				17,
				None,
				Some(&cipher),
				&mut iv_ref,
			);

			assert_eq!(batch.shard_size(), ref_stride, "case {idx} encrypted shard_size");
			assert_eq!(
				batch.as_bytes(),
				ref_bytes.as_slice(),
				"case {idx} encrypted wire bytes"
			);
			assert_eq!(seq, seq_ref, "case {idx} seq");
			assert_eq!(pkt.gcm_iv_counter, iv_ref, "case {idx} gcm_iv_counter");

			// Independently decrypt every shard and compare against plaintext reference.
			let mut plain_seq = seq.wrapping_sub(batch.shard_count() as u32);
			let mut unused_iv = 0u64;
			let (plain_ref, plain_stride) = reference_single_pass(
				data,
				*frame_type,
				0,
				80,
				2,
				20,
				*frame_no,
				&mut plain_seq,
				*frame_no * 90,
				17,
				None,
				None,
				&mut unused_iv,
			);

			for (shard_idx, wire_shard) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
				let iv = &wire_shard[..12];
				assert_eq!(
					&iv[..8],
					&expected_iv.to_le_bytes(),
					"case {idx} shard {shard_idx} iv counter"
				);
				assert_eq!(iv[11], b'V', "case {idx} shard {shard_idx} iv marker");
				assert_eq!(
					&wire_shard[12..16],
					&frame_no.to_le_bytes(),
					"case {idx} shard {shard_idx} frame_number"
				);
				let tag = aes_gcm::Tag::from_slice(&wire_shard[16..32]);
				let mut decrypted = wire_shard[ENC_PREFIX_SIZE..].to_vec();
				cipher
					.decrypt_in_place_detached(Nonce::from_slice(iv), b"", &mut decrypted, tag)
					.unwrap();
				let expected_plain = &plain_ref[shard_idx * plain_stride..(shard_idx + 1) * plain_stride];
				assert_eq!(
					decrypted.as_slice(),
					expected_plain,
					"case {idx} shard {shard_idx} decrypted"
				);
				expected_iv += 1;
			}
		}
	}

	#[test]
	fn large_zero_parity_frame_stays_on_single_pass_and_matches_wire() {
		// 4.8 MB frame at 1392-byte MTU (~3489 data shards across 4 blocks of ~872 shards -> 0 parity).
		let data: Vec<u8> = (0..4_800_000usize).map(|i| (i % 251) as u8).collect();

		let mut seq = 1u32;
		let batch = packetizer()
			.packetize(&data, FrameType::Key, 0, 1392, 2, 20, 584, &mut seq, 90_000, 5, None)
			.unwrap();

		let mut seq_ref = 1u32;
		let mut iv_ref = 0u64;
		let (ref_bytes, ref_stride) = reference_single_pass(
			&data,
			FrameType::Key,
			0,
			1392,
			2,
			20,
			584,
			&mut seq_ref,
			90_000,
			5,
			None,
			None,
			&mut iv_ref,
		);

		assert_eq!(batch.shard_size(), ref_stride);
		assert_eq!(batch.as_bytes(), ref_bytes.as_slice());
		assert_eq!(seq, seq_ref);

		let frame_blocks = blocks(&batch);
		assert_eq!(frame_blocks.len(), MAX_FEC_BLOCKS);
		for block in &frame_blocks {
			let (nr_data, nr_parity) = counts(block[0]);
			assert_eq!(nr_parity, 0);
			assert_eq!(block.len(), nr_data);
		}
	}

	#[test]
	fn key_rotation_resets_iv_and_matches_single_pass() {
		let key1 = [0x11u8; 16];
		let key2 = [0x22u8; 16];
		let cipher1 = Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(&key1));
		let cipher2 = Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(&key2));

		let (mut pkt, tx) = encrypted_packetizer(key1, 1);
		let data = frame(300); // 2-block parity frame (phased path)

		let mut seq = 0u32;
		let mut seq_ref = 0u32;
		let mut iv_ref = 0u64;

		// Frame 1 and Frame 2 under key 1: IV counter advances monotonically.
		for frame_no in [1u32, 2u32] {
			let batch = pkt
				.packetize(
					&data,
					FrameType::Key,
					0,
					80,
					2,
					20,
					frame_no,
					&mut seq,
					frame_no * 10,
					1,
					None,
				)
				.unwrap();
			let (ref_bytes, _) = reference_single_pass(
				&data,
				FrameType::Key,
				0,
				80,
				2,
				20,
				frame_no,
				&mut seq_ref,
				frame_no * 10,
				1,
				None,
				Some(&cipher1),
				&mut iv_ref,
			);
			assert_eq!(batch.as_bytes(), ref_bytes.as_slice());
			assert_eq!(pkt.gcm_iv_counter, iv_ref);
		}
		assert!(pkt.gcm_iv_counter > 0);

		// Rotate key to key_id = 2: IV counter must reset to 0 before encrypting frame 3.
		tx.send(crate::session::SessionKeyData {
			remote_input_key: key2.to_vec(),
			remote_input_key_id: 2,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: Default::default(),
		})
		.unwrap();
		iv_ref = 0;

		let batch3 = pkt
			.packetize(&data, FrameType::Key, 0, 80, 2, 20, 3, &mut seq, 30, 1, None)
			.unwrap();
		let (ref_bytes3, _) = reference_single_pass(
			&data,
			FrameType::Key,
			0,
			80,
			2,
			20,
			3,
			&mut seq_ref,
			30,
			1,
			None,
			Some(&cipher2),
			&mut iv_ref,
		);
		assert_eq!(batch3.as_bytes(), ref_bytes3.as_slice());
		assert_eq!(pkt.gcm_iv_counter, batch3.shard_count() as u64);

		// First shard of frame 3 must start at IV 0 and fail decryption with key 1.
		let first_shard = &batch3.as_bytes()[..batch3.shard_size()];
		assert_eq!(&first_shard[..8], &0u64.to_le_bytes());
		let nonce = Nonce::from_slice(&first_shard[..12]);
		let tag = aes_gcm::Tag::from_slice(&first_shard[16..32]);
		let mut attempt = first_shard[ENC_PREFIX_SIZE..].to_vec();
		assert!(
			cipher1
				.decrypt_in_place_detached(nonce, b"", &mut attempt, tag)
				.is_err()
		);
		let mut valid = first_shard[ENC_PREFIX_SIZE..].to_vec();
		assert!(cipher2.decrypt_in_place_detached(nonce, b"", &mut valid, tag).is_ok());
	}

	#[test]
	fn oversized_frame_preserves_sequence_and_gcm_iv_counter() {
		let key = [0x33u8; 16];
		let (mut pkt, _tx) = encrypted_packetizer(key, 1);

		let mut seq = 77u32;
		let first = pkt
			.packetize(&frame(300), FrameType::Key, 0, 80, 2, 20, 1, &mut seq, 0, 0, None)
			.unwrap();
		let saved_seq = seq;
		let saved_iv = pkt.gcm_iv_counter;
		assert_eq!(saved_iv, first.shard_count() as u64);

		let err = pkt.packetize(&frame(4093), FrameType::Key, 0, 80, 2, 20, 2, &mut seq, 0, 0, None);
		assert!(err.is_err());
		assert_eq!(seq, saved_seq);
		assert_eq!(pkt.gcm_iv_counter, saved_iv);

		// Subsequent valid frame continues seamlessly from preserved sequence and IV state.
		let next = pkt
			.packetize(&frame(300), FrameType::Predicted, 0, 80, 2, 20, 3, &mut seq, 0, 0, None)
			.unwrap();
		assert_eq!(seq, saved_seq.wrapping_add(next.shard_count() as u32));
		assert_eq!(pkt.gcm_iv_counter, saved_iv + next.shard_count() as u64);
	}

	#[test]
	fn sequence_number_u16_and_u32_wraparound_matches_single_pass() {
		let data = frame(300); // 2-block parity frame (360 total shards)

		for start_seq in [u16::MAX as u32 - 10, u32::MAX - 10] {
			let mut seq = start_seq;
			let mut seq_ref = start_seq;
			let mut iv_ref = 0u64;

			let batch = packetizer()
				.packetize(&data, FrameType::Key, 0, 80, 2, 20, 42, &mut seq, 1234, 7, None)
				.unwrap();
			let (ref_bytes, _) = reference_single_pass(
				&data,
				FrameType::Key,
				0,
				80,
				2,
				20,
				42,
				&mut seq_ref,
				1234,
				7,
				None,
				None,
				&mut iv_ref,
			);

			assert_eq!(batch.as_bytes(), ref_bytes.as_slice(), "start_seq={start_seq:#x}");
			assert_eq!(seq, seq_ref, "start_seq={start_seq:#x}");
			assert_eq!(seq, start_seq.wrapping_add(batch.shard_count() as u32));

			// Verify RTP sequence number wraps from 0xFFFF -> 0x0000 at offset 10 -> 11.
			let shard_size = batch.shard_size();
			let s10 = &batch.as_bytes()[10 * shard_size..(10 + 1) * shard_size];
			let s11 = &batch.as_bytes()[11 * shard_size..(11 + 1) * shard_size];
			assert_eq!(u16::from_be_bytes([s10[2], s10[3]]), u16::MAX);
			assert_eq!(u16::from_be_bytes([s11[2], s11[3]]), 0);
		}
	}

	#[test]
	fn reed_solomon_full_parity_erasure_recovery_across_multi_block_frame() {
		for data_shards in [300usize, 600, 900, 1009] {
			let data = frame(data_shards);
			let batch = packetizer()
				.packetize(&data, FrameType::Key, 0, 80, 2, 20, 99, &mut 0, 0, 0, None)
				.unwrap();

			for (block_idx, block) in blocks(&batch).into_iter().enumerate() {
				let (nr_data, nr_parity) = counts(block[0]);
				if nr_parity == 0 {
					continue;
				}
				let decoder = ReedSolomon::new(nr_data, nr_parity).unwrap();

				// Erase full `nr_parity` data shards in two patterns: prefix and strided.
				for strided in [false, true] {
					let mut shards: Vec<Option<Vec<u8>>> =
						block.iter().map(|pkt| Some(pkt[PAYLOAD_OFFSET..].to_vec())).collect();
					let mut erased = Vec::with_capacity(nr_parity);
					let step = if strided { (nr_data / nr_parity).max(1) } else { 1 };
					for i in 0..nr_parity {
						let idx = (i * step) % nr_data;
						if shards[idx].is_some() {
							shards[idx] = None;
							erased.push(idx);
						}
					}
					// Fill up to exact `nr_parity` erasures if modulo collided.
					let mut cursor = 0;
					while erased.len() < nr_parity {
						if shards[cursor].is_some() {
							shards[cursor] = None;
							erased.push(cursor);
						}
						cursor += 1;
					}

					decoder.reconstruct(&mut shards).unwrap();
					for &idx in &erased {
						assert_eq!(
							shards[idx].as_deref().unwrap(),
							&block[idx][PAYLOAD_OFFSET..],
							"data_shards={data_shards} block={block_idx} strided={strided} shard={idx}"
						);
					}
				}
			}
		}
	}
}
