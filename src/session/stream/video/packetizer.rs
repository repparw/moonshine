use fec_rs::ReedSolomon;
use std::collections::{HashMap, hash_map::Entry};
use std::time::Instant;

use crate::session::SessionKeysReceiver;
use crate::session::stream::cipher::{Aead, Cipher};

use crate::session::stream::video::gf16;
use crate::session::stream::video::shard_batch::{PooledShardBuf, ShardBatch, ShardBuf, ShardSlice};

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

/// FEC overwrites the entire shard. Restore the wire headers on both packetization paths
/// so even a parity packet arriving first carries the frame's RTP timestamp.
fn write_parity_headers(
	shards: &mut ShardBuf<'_>,
	parity: std::ops::Range<usize>,
	sequence_number: &mut u32,
	rtp_timestamp: u32,
	frame_number: u32,
	multi_fec_blocks: u8,
	fec_percentage: usize,
) {
	let data_count = parity.start;
	for index in parity {
		let shard = shards.shard_mut(index);
		write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);
		let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
		nv[4..8].copy_from_slice(&frame_number.to_le_bytes());
		nv[11] = multi_fec_blocks;
		let fec_info = (index << 12 | data_count << 22 | fec_percentage << 4) as u32;
		nv[12..16].copy_from_slice(&fec_info.to_le_bytes());
		*sequence_number += 1;
	}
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

/// Destination for streaming shard slices produced by [`Packetizer::packetize_streaming`].
pub(crate) trait ShardSink {
	/// Transmit a contiguous slice of equal-sized wire shards (`shard_size` bytes each).
	///
	/// Returning `Err(())` aborts packetization of the current frame (for example,
	/// when session shutdown or a stream reset cancels transmission).
	async fn send_shards(&mut self, bytes: &[u8], shard_size: usize) -> Result<(), ()>;
}

fn encrypt_shard_range(
	cipher: &Aead,
	gcm_iv_counter: &mut u64,
	frame_number: u32,
	buf: &mut ShardBuf<'_>,
	range: std::ops::Range<usize>,
) -> Result<(), ()> {
	for shard_index in range {
		// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
		let mut iv = [0u8; 12];
		iv[..8].copy_from_slice(&gcm_iv_counter.to_le_bytes());
		iv[11] = b'V';
		*gcm_iv_counter += 1;

		// Encrypt the shard data in-place, returning a detached 16-byte tag.
		let shard_data = buf.shard_mut(shard_index);
		let tag = cipher
			.seal(&iv, b"", shard_data)
			.ok_or_else(|| tracing::warn!("Failed to encrypt video shard."))?;

		// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
		let prefix = buf.prefix_mut(shard_index);
		prefix[..12].copy_from_slice(&iv);
		prefix[12..16].copy_from_slice(&frame_number.to_le_bytes());
		prefix[16..32].copy_from_slice(&tag);
	}
	Ok(())
}

/// The most bytes of a frame that still get their FEC share with `packet_size` packets: four
/// blocks of data and parity. An eighth is kept free for PyroWave's padding records.
pub(crate) fn frame_capacity(packet_size: usize, fec_percentage: u8) -> usize {
	let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
	let bytes = MAX_FEC_BLOCKS * data_shards_per_block * packet_size.saturating_sub(NV_VIDEO_PACKET_SIZE);
	(bytes - bytes / 8).saturating_sub(VIDEO_FRAME_HEADER_SIZE)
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
	/// Reusable buffer for plaintext data shards and parity shards.
	shard_buf: PooledShardBuf,
	/// Reusable buffer for encrypted data shards when both encryption and FEC
	/// are active, keeping plaintext data shards intact in `shard_buf` for FEC.
	enc_data_buf: PooledShardBuf,
	/// Reusable scratch vector of shard slice views for `fec-rs`.
	fec_slices: Vec<ShardSlice<'static>>,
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
			shard_buf: PooledShardBuf::empty(),
			enc_data_buf: PooledShardBuf::empty(),
			fec_slices: Vec::new(),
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
	#[allow(clippy::too_many_arguments, dead_code)]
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

		// Count parity before allocating so each block can be written in its final position.
		let blocks = (0..nr_blocks).map(|block_index| {
			let start = block_index * shards_per_block + block_index.min(larger_blocks);
			let data = shards_per_block + usize::from(block_index < larger_blocks);
			let (parity, percentage) = fec_parameters(data, fec_percentage, minimum_fec_packets);
			(start..start + data, parity, percentage)
		});
		let total_parity: usize = blocks.clone().map(|(_, parity, _)| parity).sum();

		let t_alloc = Instant::now();
		let mut all_shards = ShardBatch::new(nr_data_shards + total_parity, prefix_size + requested_shard_size);
		let total_alloc_us = t_alloc.elapsed().as_micros();
		let mut total_data_write_us = 0u128;
		let mut total_fec_encoder_us = 0u128;
		let mut total_fec_compute_us = 0u128;
		let mut total_fec_headers_us = 0u128;

		let mut offset = 0;
		for (block_index, (data, nr_parity_shards, fec_percentage)) in blocks.enumerate() {
			let nr_data_shards = data.len();
			let total_shards = nr_data_shards + nr_parity_shards;
			let mut shard_buf = all_shards.block_mut(offset, total_shards, prefix_size);
			offset += total_shards;

			let t_fec_encoder = Instant::now();
			let encoder = if nr_parity_shards > 0 {
				Some(self.get_fec_encoder(nr_data_shards, nr_parity_shards)?)
			} else {
				None
			};
			total_fec_encoder_us += t_fec_encoder.elapsed().as_micros();

			tracing::trace!(
				"Sending block {block_index} with {nr_data_shards} data shards and {nr_parity_shards} parity shards."
			);

			let t_data_write = Instant::now();

			// Write data shards directly into the flat buffer.
			for (block_shard_index, data_shard_index) in data.enumerate() {
				let payload_start = data_shard_index * requested_shard_payload_size;
				let payload_len = requested_shard_payload_size.min(packet_data_len - payload_start);

				let shard = shard_buf.shard_mut(block_shard_index);

				// Write RTP header.
				write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);

				// Padding (4 bytes of zeros) is already zeroed.

				// Write NvVideoPacket header.
				let mut flags = RtpFlag::ContainsPicData as u8;
				if block_shard_index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if block_shard_index == nr_data_shards - 1 {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					*sequence_number << 8,
					frame_number,
					flags,
					extra_flags,
					// A PyroWave packet that starts with a block is marked for record framing.
					if record_starts.is_some_and(|starts| starts.get(data_shard_index) == Some(&true)) {
						MULTI_FEC_FLAGS | RECORD_START
					} else {
						MULTI_FEC_FLAGS
					},
					((block_index as u8) << 4) | last_block_index,
					(block_shard_index << 12 | nr_data_shards << 22 | fec_percentage << 4) as u32,
				);

				// Copy payload from [header ++ encoded_data].
				copy_header_and_data(
					&mut shard[PAYLOAD_OFFSET..],
					&header_bytes,
					encoded_data,
					payload_start,
					payload_len,
				);

				// Remaining bytes are already zero (padding for undersized last shard).

				*sequence_number += 1;
			}

			total_data_write_us += t_data_write.elapsed().as_micros();

			if let Some(encoder) = encoder {
				// Create FEC-compatible slice views into the flat buffer.
				let mut fec_slices = shard_buf.as_fec_slices();

				let t_fec_compute = Instant::now();

				encoder
					.encode(&mut fec_slices)
					.map_err(|e| tracing::warn!("Failed to encode packet as FEC shards: {e}"))?;

				total_fec_compute_us += t_fec_compute.elapsed().as_micros();

				let t_fec_headers = Instant::now();

				write_parity_headers(
					&mut shard_buf,
					nr_data_shards..total_shards,
					sequence_number,
					rtp_timestamp,
					frame_number,
					((block_index as u8) << 4) | last_block_index,
					fec_percentage,
				);

				total_fec_headers_us += t_fec_headers.elapsed().as_micros();
			}

			self.encrypt(&mut shard_buf, total_shards, frame_number)?;
		}

		tracing::trace!("Finished sending frame {frame_number}.");
		tracing::trace!(
			"Packetize breakdown: alloc_us={total_alloc_us} data_write_us={total_data_write_us} fec_encoder_us={total_fec_encoder_us} fec_compute_us={total_fec_compute_us} fec_headers_us={total_fec_headers_us}",
		);

		Ok(all_shards)
	}

	/// Packetize an encoded frame and stream each FEC block's data shards to
	/// `sink` before computing Reed-Solomon parity and emitting parity shards.
	///
	/// Reuses pooled internal buffers across blocks and frames to avoid
	/// per-block heap allocations and minor page faults.
	#[allow(clippy::too_many_arguments)]
	pub async fn packetize_streaming<S: ShardSink>(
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
		sink: &mut S,
	) -> Result<(), ()> {
		// Eagerly read current encryption key and update cipher if rotated.
		self.maybe_update_cipher();

		tracing::trace!(
			"Packetizing (streaming) frame {}, size={}, type={:?}",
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

		tracing::trace!("Streaming {nr_blocks} blocks of video data.");

		for block_index in 0..nr_blocks {
			let start = block_index * shards_per_block + block_index.min(larger_blocks);
			let end = start + shards_per_block + usize::from(block_index < larger_blocks);

			let nr_data_shards = end - start;
			assert!(nr_data_shards != 0);

			let (nr_parity_shards, fec_percentage) =
				fec_parameters(nr_data_shards, fec_percentage, minimum_fec_packets);

			if nr_parity_shards > 0 {
				let _ = self.get_fec_encoder(nr_data_shards, nr_parity_shards)?;
			}

			tracing::trace!(
				"Streaming block {block_index} with {nr_data_shards} data shards and {nr_parity_shards} parity shards."
			);

			let total_shards = nr_data_shards + nr_parity_shards;
			self.shard_buf.prepare(total_shards, requested_shard_size, prefix_size);

			// Write data shards directly into the pooled buffer.
			for (block_shard_index, data_shard_index) in (start..end).enumerate() {
				let payload_start = data_shard_index * requested_shard_payload_size;
				let payload_len = requested_shard_payload_size.min(packet_data_len - payload_start);

				let shard = self.shard_buf.shard_mut(block_shard_index);

				// Write RTP header.
				write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);

				// Zero the 4-byte RTP padding explicitly because `ShardBuf::prepare`
				// reuses memory without zeroing.
				shard[RTP_HEADER_SIZE..NV_PACKET_OFFSET].fill(0);

				// Write NvVideoPacket header.
				let mut flags = RtpFlag::ContainsPicData as u8;
				if block_shard_index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if block_shard_index == nr_data_shards - 1 {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					*sequence_number << 8,
					frame_number,
					flags,
					extra_flags,
					// A PyroWave packet that starts with a block is marked for record framing.
					if record_starts.is_some_and(|starts| starts.get(data_shard_index) == Some(&true)) {
						MULTI_FEC_FLAGS | RECORD_START
					} else {
						MULTI_FEC_FLAGS
					},
					((block_index as u8) << 4) | last_block_index,
					(block_shard_index << 12 | nr_data_shards << 22 | fec_percentage << 4) as u32,
				);

				// Copy payload from [header ++ encoded_data].
				copy_header_and_data(
					&mut shard[PAYLOAD_OFFSET..],
					&header_bytes,
					encoded_data,
					payload_start,
					payload_len,
				);

				// Explicitly zero trailing bytes on an undersized last shard.
				if payload_len < requested_shard_payload_size {
					shard[PAYLOAD_OFFSET + payload_len..].fill(0);
				}

				*sequence_number += 1;
			}

			// Emit data shards immediately before running Reed-Solomon FEC.
			if let Some(cipher) = &self.cipher {
				if nr_parity_shards > 0 {
					// Keep plaintext data shards intact in `shard_buf` for FEC by
					// copying and encrypting them in the pooled `enc_data_buf`.
					self.enc_data_buf
						.prepare(nr_data_shards, requested_shard_size, prefix_size);
					for shard_index in 0..nr_data_shards {
						self.enc_data_buf
							.shard_mut(shard_index)
							.copy_from_slice(self.shard_buf.shard(shard_index));
					}
					encrypt_shard_range(
						cipher,
						&mut self.gcm_iv_counter,
						frame_number,
						&mut self.enc_data_buf.as_buf_mut(),
						0..nr_data_shards,
					)?;
					sink.send_shards(
						self.enc_data_buf.range_bytes(0..nr_data_shards),
						self.enc_data_buf.stride(),
					)
					.await?;
				} else {
					encrypt_shard_range(
						cipher,
						&mut self.gcm_iv_counter,
						frame_number,
						&mut self.shard_buf.as_buf_mut(),
						0..nr_data_shards,
					)?;
					sink.send_shards(self.shard_buf.range_bytes(0..nr_data_shards), self.shard_buf.stride())
						.await?;
				}
			} else {
				sink.send_shards(self.shard_buf.range_bytes(0..nr_data_shards), self.shard_buf.stride())
					.await?;
			}

			if nr_parity_shards > 0 {
				let encoder = self
					.fec_encoders
					.get(&(nr_data_shards, nr_parity_shards))
					.expect("FEC encoder must exist after get_fec_encoder");

				self.shard_buf
					.with_fec_slices(&mut self.fec_slices, |slices| encoder.encode(slices))
					.map_err(|e| tracing::warn!("Failed to encode packet as FEC shards: {e}"))?;

				write_parity_headers(
					&mut self.shard_buf.as_buf_mut(),
					nr_data_shards..total_shards,
					sequence_number,
					rtp_timestamp,
					frame_number,
					((block_index as u8) << 4) | last_block_index,
					fec_percentage,
				);

				if let Some(cipher) = &self.cipher {
					encrypt_shard_range(
						cipher,
						&mut self.gcm_iv_counter,
						frame_number,
						&mut self.shard_buf.as_buf_mut(),
						nr_data_shards..total_shards,
					)?;
				}

				sink.send_shards(
					self.shard_buf.range_bytes(nr_data_shards..total_shards),
					self.shard_buf.stride(),
				)
				.await?;
			}

			tracing::trace!("Finished streaming block {block_index} of frame {frame_number}.");
		}

		Ok(())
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
	fn encrypt(&mut self, shard_buf: &mut ShardBuf<'_>, count: usize, frame_number: u32) -> Result<(), ()> {
		let Some(cipher) = &self.cipher else {
			return Ok(());
		};
		encrypt_shard_range(cipher, &mut self.gcm_iv_counter, frame_number, shard_buf, 0..count)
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

	#[tokio::test]
	async fn every_packet_carries_the_frame_timestamp() {
		// Above 2^24 ticks, or about three minutes, every byte of the timestamp is in use.
		let timestamp = 0x036f_6415;
		let gf8 = packetizer()
			.packetize(&frame(600), FrameType::Key, 0, 80, 2, 20, 1, &mut 0, timestamp, 0, None)
			.unwrap();
		let gf16 = packetizer()
			.packetize_gf16(&frame(600), FrameType::Key, 0, 88, 2, 20, 1, &mut 0, timestamp, 0)
			.unwrap();
		let mut streamed = CollectingSink::new();
		packetizer()
			.packetize_streaming(
				&frame(600),
				FrameType::Key,
				0,
				80,
				2,
				20,
				1,
				&mut 0,
				timestamp,
				0,
				None,
				&mut streamed,
			)
			.await
			.unwrap();
		assert_eq!(streamed.bytes, gf8.as_bytes());
		for batch in [gf8, gf16] {
			for (index, packet) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
				assert_eq!(packet[4..8], timestamp.to_be_bytes(), "packet {index}");
			}
		}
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

	struct CollectingSink {
		bytes: Vec<u8>,
		shard_size: usize,
		call_shard_counts: Vec<usize>,
	}

	impl CollectingSink {
		fn new() -> Self {
			Self {
				bytes: Vec::new(),
				shard_size: 0,
				call_shard_counts: Vec::new(),
			}
		}
	}

	impl ShardSink for CollectingSink {
		async fn send_shards(&mut self, bytes: &[u8], shard_size: usize) -> Result<(), ()> {
			assert!(shard_size > 0);
			assert_eq!(bytes.len() % shard_size, 0);
			if self.shard_size == 0 {
				self.shard_size = shard_size;
			} else {
				assert_eq!(self.shard_size, shard_size);
			}
			self.bytes.extend_from_slice(bytes);
			self.call_shard_counts.push(bytes.len() / shard_size);
			Ok(())
		}
	}

	fn make_packetizer_pair(
		encrypt: bool,
	) -> (
		tokio::sync::watch::Sender<crate::session::SessionKeyData>,
		Packetizer,
		Packetizer,
	) {
		let (tx, rx) = tokio::sync::watch::channel(crate::session::SessionKeyData::new(vec![0x42; 16], 1));
		let baseline = Packetizer::new(encrypt, rx.clone());
		let streaming = Packetizer::new(encrypt, rx);
		(tx, baseline, streaming)
	}

	fn pattern_payload(len: usize, seed: u8) -> Vec<u8> {
		(0..len).map(|i| ((i * 31 + 17) as u8).wrapping_add(seed)).collect()
	}

	#[tokio::test]
	async fn streaming_matches_baseline_bit_for_bit() {
		for encrypt in [false, true] {
			let (key_tx, mut baseline, mut streaming) = make_packetizer_pair(encrypt);
			let mut seq_base = 100u32;
			let mut seq_stream = 100u32;

			// Exercise single-block, multi-block, undersized last shards, zero-FEC,
			// large->small->large buffer reuse, key rotation, and all FrameType values
			// (Predicted = 1, Key = 2, Recovery = 5).
			let cases: &[(usize, FrameType, usize, u32, u8, bool)] = &[
				// (payload_len, frame_type, packet_size, min_fec, fec_pct, rotate_key)
				(1500, FrameType::Predicted, 1392, 2, 20, false), // single block, undersized last shard
				(312_500, FrameType::Recovery, 1392, 2, 20, false), // 4K60 recovery frame (type 5, multi-block)
				(137, FrameType::Key, 1392, 2, 20, false),        // tiny frame reusing large dirty ShardBuf
				(650_000, FrameType::Key, 1392, 2, 20, false),    // 4K60 IDR (multi-block)
				(312_500, FrameType::Predicted, 1392, 0, 0, false), // zero-FEC multi-block
				(1000, FrameType::Recovery, 1392, 0, 0, false),   // zero-FEC single-block recovery (type 5)
				(38_392, FrameType::Predicted, 80, 2, 20, true),  // 600 shards (3 blocks) after key rotation
				(57_592, FrameType::Key, 80, 2, 20, false),       // 900 shards (4 blocks)
				(64_568, FrameType::Recovery, 80, 2, 20, false),  // 1009 shards (4 blocks, mixed 0/3 parity)
			];

			for (idx, &(payload_len, frame_type, pkt_size, min_fec, fec_pct, rotate)) in cases.iter().enumerate() {
				if rotate {
					key_tx
						.send(crate::session::SessionKeyData::new(vec![0x99; 16], 2))
						.unwrap();
				}

				let payload = pattern_payload(payload_len, idx as u8);
				let frame_num = (idx + 1) as u32;
				let rtp_ts = frame_num * 1500;
				let latency = (idx * 7) as u16;
				let extra_flags = if idx % 2 == 1 { EXTRA_FLAG_LTR_FRAME } else { 0 };

				let base_batch = baseline
					.packetize(
						&payload,
						frame_type,
						extra_flags,
						pkt_size,
						min_fec,
						fec_pct,
						frame_num,
						&mut seq_base,
						rtp_ts,
						latency,
						None,
					)
					.unwrap();

				let mut sink = CollectingSink::new();
				streaming
					.packetize_streaming(
						&payload,
						frame_type,
						extra_flags,
						pkt_size,
						min_fec,
						fec_pct,
						frame_num,
						&mut seq_stream,
						rtp_ts,
						latency,
						None,
						&mut sink,
					)
					.await
					.unwrap();

				assert_eq!(seq_stream, seq_base, "encrypt={encrypt} case={idx}");
				assert_eq!(sink.shard_size, base_batch.shard_size(), "encrypt={encrypt} case={idx}");
				assert_eq!(sink.bytes, base_batch.as_bytes(), "encrypt={encrypt} case={idx}");

				// Verify data-first emission order, explicit RTP padding zeros, and wire frame_type
				// on unencrypted frames.
				if !encrypt {
					assert_eq!(
						sink.bytes[PAYLOAD_OFFSET + 3],
						frame_type as u8,
						"case={idx} wire frame_type"
					);
					let mut offset = 0usize;
					for &chunk_shards in &sink.call_shard_counts {
						let first = &sink.bytes[offset * sink.shard_size..(offset + 1) * sink.shard_size];
						let fec_info = u32::from_le_bytes(first[28..32].try_into().unwrap()) as usize;
						let shard_idx = (fec_info >> 12) & 0x3ff;
						let data_count = fec_info >> 22;
						if shard_idx == 0 {
							assert_eq!(chunk_shards, data_count, "data call must emit all data shards of block");
							// Every data shard must have zeroed 4-byte RTP padding.
							for s in 0..chunk_shards {
								let pkt =
									&sink.bytes[(offset + s) * sink.shard_size..(offset + s + 1) * sink.shard_size];
								assert_eq!(&pkt[RTP_HEADER_SIZE..NV_PACKET_OFFSET], &[0, 0, 0, 0]);
							}
						} else {
							assert_eq!(shard_idx, data_count, "parity call must start at nr_data_shards");
						}
						offset += chunk_shards;
					}
				}
			}
		}
	}

	#[tokio::test]
	async fn encrypted_streaming_decrypts_with_exact_headers_and_payload() {
		let key_bytes = [0x42u8; 16];
		let (_, _, mut streaming) = make_packetizer_pair(true);
		let cipher = Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(&key_bytes));

		let payload = pattern_payload(312_500, 3);
		let mut seq = 50u32;
		let mut sink = CollectingSink::new();
		streaming
			.packetize_streaming(
				&payload,
				FrameType::Recovery,
				0,
				1392,
				2,
				20,
				7,
				&mut seq,
				90000,
				42,
				None,
				&mut sink,
			)
			.await
			.unwrap();

		let stride = sink.shard_size;
		let mut recovered_stream = Vec::new();
		let mut expected_iv_counter = 0u64;
		let mut expected_seq = 50u16;

		for wire in sink.bytes.chunks_exact(stride) {
			let iv = &wire[..12];
			let frame_no = u32::from_le_bytes(wire[12..16].try_into().unwrap());
			let tag = &wire[16..32];
			assert_eq!(frame_no, 7);
			assert_eq!(&iv[..8], &expected_iv_counter.to_le_bytes());
			assert_eq!(iv[11], b'V');
			expected_iv_counter += 1;

			let mut plaintext = wire[ENC_PREFIX_SIZE..].to_vec();
			cipher
				.decrypt_in_place_detached(Nonce::from_slice(iv), b"", &mut plaintext, tag.into())
				.expect("AES-128-GCM tag verification failed");

			let pkt_seq = u16::from_be_bytes(plaintext[2..4].try_into().unwrap());
			assert_eq!(pkt_seq, expected_seq);
			assert_eq!(plaintext[4..8], 90000u32.to_be_bytes());
			expected_seq = expected_seq.wrapping_add(1);

			let fec_info = u32::from_le_bytes(plaintext[28..32].try_into().unwrap()) as usize;
			let shard_idx = (fec_info >> 12) & 0x3ff;
			let data_count = fec_info >> 22;
			if shard_idx < data_count {
				assert_eq!(&plaintext[RTP_HEADER_SIZE..NV_PACKET_OFFSET], &[0, 0, 0, 0]);
				recovered_stream.extend_from_slice(&plaintext[PAYLOAD_OFFSET..]);
			}
		}

		// Recovery frame type (5) must survive encrypted streaming intact.
		assert_eq!(recovered_stream[3], FrameType::Recovery as u8);
		assert_eq!(
			&recovered_stream[VIDEO_FRAME_HEADER_SIZE..VIDEO_FRAME_HEADER_SIZE + payload.len()],
			payload.as_slice()
		);
	}

	#[tokio::test]
	async fn fec_recovers_15_percent_data_loss_on_4k60_p_and_idr_frames() {
		let key_bytes = [0x42u8; 16];
		let cipher = Aes128Gcm::new(Key::<Aes128Gcm>::from_slice(&key_bytes));

		for encrypt in [false, true] {
			let (_, _, mut streaming) = make_packetizer_pair(encrypt);
			let mut seq = 1u32;

			for (frame_idx, (size, frame_type)) in [
				(312_500usize, FrameType::Predicted),
				(312_500usize, FrameType::Recovery),
				(650_000usize, FrameType::Key),
			]
			.into_iter()
			.enumerate()
			{
				let payload = pattern_payload(size, (frame_idx as u8).wrapping_mul(13));
				let mut sink = CollectingSink::new();
				streaming
					.packetize_streaming(
						&payload,
						frame_type,
						0,
						1392,
						2,
						20,
						(frame_idx + 1) as u32,
						&mut seq,
						(frame_idx as u32 + 1) * 1500,
						0,
						None,
						&mut sink,
					)
					.await
					.unwrap();

				// Decrypt (if encrypted) and group plaintext shards by FEC block index.
				let mut block_map: BTreeMap<u8, Vec<Vec<u8>>> = BTreeMap::new();
				for wire in sink.bytes.chunks_exact(sink.shard_size) {
					let plaintext = if encrypt {
						let iv = &wire[..12];
						let tag = &wire[16..32];
						let mut pt = wire[ENC_PREFIX_SIZE..].to_vec();
						cipher
							.decrypt_in_place_detached(Nonce::from_slice(iv), b"", &mut pt, tag.into())
							.unwrap();
						pt
					} else {
						wire.to_vec()
					};
					let block_id = (plaintext[27] >> 4) & 3;
					block_map.entry(block_id).or_default().push(plaintext);
				}

				let mut reconstructed_stream = Vec::new();
				for (_block_id, shards) in block_map {
					let (data_count, parity_count) = counts(&shards[0]);
					assert_eq!(shards.len(), data_count + parity_count);
					let drop_count = (data_count * 15) / 100;
					assert!(drop_count > 0 && drop_count <= parity_count);

					// Erase 15% of data shards (spread across the block) and reconstruct.
					let mut opt_shards: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
					for d in 0..drop_count {
						let drop_idx = (d * data_count) / drop_count;
						opt_shards[drop_idx] = None;
					}

					let rs = ReedSolomon::new(data_count, parity_count).unwrap();
					rs.reconstruct(&mut opt_shards).unwrap();

					for shard in opt_shards.into_iter().take(data_count) {
						let shard = shard.unwrap();
						reconstructed_stream.extend_from_slice(&shard[PAYLOAD_OFFSET..]);
					}
				}

				assert_eq!(
					reconstructed_stream[3], frame_type as u8,
					"encrypt={encrypt} size={size} frame_type={frame_type:?}"
				);
				assert_eq!(
					&reconstructed_stream[VIDEO_FRAME_HEADER_SIZE..VIDEO_FRAME_HEADER_SIZE + payload.len()],
					payload.as_slice(),
					"encrypt={encrypt} size={size} frame_type={frame_type:?}"
				);
			}
		}
	}

	#[tokio::test]
	async fn oversized_frame_streaming_does_not_consume_sequence_numbers() {
		let mut sequence = 77;
		let mut sink = CollectingSink::new();
		let result = packetizer()
			.packetize_streaming(
				&frame(4093),
				FrameType::Key,
				0,
				80,
				2,
				20,
				1,
				&mut sequence,
				0,
				0,
				None,
				&mut sink,
			)
			.await;
		assert!(result.is_err());
		assert_eq!(sequence, 77);
		assert!(sink.bytes.is_empty());
	}

	#[test]
	fn with_fec_slices_clears_scratch_on_unwind() {
		let mut buf = PooledShardBuf::empty();
		buf.prepare(4, 64, 0);
		let mut scratch = Vec::new();

		let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			buf.with_fec_slices(&mut scratch, |slices| {
				assert_eq!(slices.len(), 4);
				panic!("simulated fec error");
			});
		}));
		assert!(res.is_err());
		assert!(scratch.is_empty(), "scratch must be cleared after unwind");
	}
}
