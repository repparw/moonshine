use aes_gcm::{
	Aes128Gcm, Key, Nonce,
	aead::{AeadInPlace, KeyInit},
};
use fec_rs::ReedSolomon;
use std::collections::{HashMap, hash_map::Entry};
use std::time::Instant;

use crate::session::SessionKeysReceiver;

use crate::session::stream::video::gso_socket::gso_segments_per_send;
use crate::session::stream::video::shard_batch::{ShardBatch, ShardBuf};

/// Kernel GSO segment-count ceiling used when sizing incremental packetizer
/// chunks. For standard 1392-byte video packets (1408-byte unencrypted shards),
/// `MAX_UDP_PAYLOAD / 1408 = 46` binds before this cap.
const MAX_GSO_CHUNK_SEGMENTS: usize = 64;

/// Maximum allowed number of shards in the encoder (data + parity).
pub(crate) const MAX_SHARDS: usize = 255;

const NV_VIDEO_PACKET_SIZE: usize = 16;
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
///
/// When `percentage == 0`, FEC is explicitly disabled for this frame and
/// `minimum` is bypassed so zero parity shards are emitted and `fecPercentage`
/// is advertised as 0 in `fecInfo`.
fn fec_parameters(data_shards: usize, percentage: u8, minimum: u32) -> (usize, usize) {
	if percentage == 0 {
		return (0, 0);
	}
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
fn write_nv_video_packet(
	buf: &mut [u8],
	stream_packet_index: u32,
	frame_index: u32,
	flags: u8,
	multi_fec_blocks: u8,
	fec_info: u32,
) {
	buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
	buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
	buf[8] = flags;
	buf[9] = 0; // reserved
	buf[10] = 0x10; // multi_fec_flags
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

pub(crate) struct Packetizer {
	fec_encoders: HashMap<(usize, usize), ReedSolomon>,
	/// Watch channel for encryption keys — read eagerly per `packetize()` call.
	keys_rx: SessionKeysReceiver,
	/// Whether video encryption is enabled by the client.
	encrypt: bool,
	/// AES-128-GCM cipher for video encryption, `None` when disabled or uninitialized.
	cipher: Option<Aes128Gcm>,
	/// Last seen `remote_input_key_id` — used to detect key rotation.
	last_key_id: i64,
	/// Monotonically increasing IV counter (one increment per encrypted shard).
	gcm_iv_counter: u64,
}

impl Packetizer {
	pub fn new(encrypt: bool, keys_rx: SessionKeysReceiver) -> Self {
		Self {
			fec_encoders: HashMap::new(),
			keys_rx,
			encrypt,
			cipher: None,
			last_key_id: i64::MIN,
			gcm_iv_counter: 0,
		}
	}

	/// Update the cipher if the encryption key has rotated.
	/// Called eagerly at the start of each `packetize()` call.
	fn maybe_update_cipher(&mut self) {
		if !self.encrypt {
			return;
		}
		let keys = &*self.keys_rx.borrow();
		if keys.remote_input_key_id == self.last_key_id {
			return;
		}
		self.last_key_id = keys.remote_input_key_id;
		if keys.remote_input_key.len() != 16 {
			tracing::error!(
				"Video encryption key must be exactly 16 bytes, got {}",
				keys.remote_input_key.len()
			);
			self.cipher = None;
			return;
		}
		let key = Key::<Aes128Gcm>::from_slice(&keys.remote_input_key);
		self.cipher = Some(Aes128Gcm::new(key));
		self.gcm_iv_counter = 0;
		tracing::debug!("Video encryption cipher updated for key_id={}", self.last_key_id);
	}

	/// Pre-create FEC encoders for all possible block sizes at a single FEC
	/// percentage to avoid expensive ReedSolomon matrix construction during
	/// frame processing.
	#[allow(dead_code)]
	pub fn warm_up(&mut self, fec_percentage: u8, minimum_fec_packets: u32) {
		self.warm_up_ladder(&[fec_percentage], minimum_fec_packets);
	}

	/// Pre-create FEC encoders for all discrete percentages in the adaptive FEC
	/// ladder so step transitions never construct Reed-Solomon matrices on the
	/// hot path.
	pub fn warm_up_ladder(&mut self, fec_percentages: &[u8], minimum_fec_packets: u32) {
		self.warm_up_ladder_up_to(fec_percentages, minimum_fec_packets, MAX_SHARDS - 1);
	}

	fn warm_up_ladder_up_to(&mut self, fec_percentages: &[u8], minimum_fec_packets: u32, max_data_shards: usize) {
		let max_data_shards = max_data_shards.min(MAX_SHARDS - 1);
		let mut missing = Vec::new();
		let mut seen = std::collections::HashSet::new();
		for &fec_percentage in fec_percentages {
			if fec_percentage == 0 {
				continue;
			}
			for nr_data_shards in 1..=max_data_shards {
				let (nr_parity_shards, _) = fec_parameters(nr_data_shards, fec_percentage, minimum_fec_packets);
				let key = (nr_data_shards, nr_parity_shards);
				if nr_parity_shards > 0 && !self.fec_encoders.contains_key(&key) && seen.insert(key) {
					missing.push(key);
				}
			}
		}

		if !missing.is_empty() {
			let workers = std::thread::available_parallelism()
				.map(std::num::NonZeroUsize::get)
				.unwrap_or(1)
				.min(missing.len());
			if workers <= 1 {
				for (data, parity) in missing {
					if let Ok(enc) = ReedSolomon::new(data, parity) {
						self.fec_encoders.insert((data, parity), enc);
					}
				}
			} else {
				// Round-robin stripe across threads so heavy (large-matrix)
				// entries are balanced evenly across workers.
				let mut buckets: Vec<Vec<(usize, usize)>> = (0..workers).map(|_| Vec::new()).collect();
				for (i, pair) in missing.into_iter().enumerate() {
					buckets[i % workers].push(pair);
				}
				let built: Vec<Vec<((usize, usize), ReedSolomon)>> = std::thread::scope(|s| {
					let handles: Vec<_> = buckets
						.into_iter()
						.map(|bucket| {
							s.spawn(move || {
								bucket
									.into_iter()
									.filter_map(|(data, parity)| {
										ReedSolomon::new(data, parity).ok().map(|enc| ((data, parity), enc))
									})
									.collect::<Vec<_>>()
							})
						})
						.collect();
					handles.into_iter().filter_map(|h| h.join().ok()).collect()
				});
				for chunk in built {
					self.fec_encoders.extend(chunk);
				}
			}
		}

		tracing::debug!("FEC encoder cache warmed with {} entries.", self.fec_encoders.len());
	}

	/// Encrypt every shard in `shard_buf` in-place when video encryption is
	/// active, advancing `self.gcm_iv_counter` per shard.
	fn encrypt_shards(&mut self, shard_buf: &mut ShardBuf, shard_count: usize, frame_number: u32) -> Result<(), ()> {
		let Some(cipher) = &self.cipher else {
			return Ok(());
		};
		for shard_index in 0..shard_count {
			// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
			let mut iv = [0u8; 12];
			iv[..8].copy_from_slice(&self.gcm_iv_counter.to_le_bytes());
			iv[11] = b'V';
			self.gcm_iv_counter += 1;

			let nonce = Nonce::from_slice(&iv);

			// Encrypt the shard data in-place, returning a detached 16-byte tag.
			let shard_data = shard_buf.shard_mut(shard_index);
			let tag = cipher
				.encrypt_in_place_detached(nonce, b"", shard_data)
				.map_err(|e| tracing::warn!("Failed to encrypt video shard: {e}"))?;

			// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
			let prefix = shard_buf.prefix_mut(shard_index);
			prefix[..12].copy_from_slice(&iv);
			prefix[12..16].copy_from_slice(&frame_number.to_le_bytes());
			prefix[16..32].copy_from_slice(&tag);
		}
		Ok(())
	}

	/// Begin incremental packetization of an encoded frame.
	///
	/// For 0% FEC blocks (no Reed-Solomon parity), `FramePacketizer::next_chunk`
	/// flushes UDP GSO-sized chunks of up to `gso_segments_per_send(64, wire_shard_size)`
	/// shards (46 shards for 1392-byte unencrypted packets) as soon as each chunk
	/// is built and encrypted, avoiding TTFP regression on single-block 0% FEC
	/// frames. For non-zero FEC blocks, each FEC block is flushed as soon as its
	/// parity and encryption complete.
	#[allow(clippy::too_many_arguments)]
	pub fn begin_frame<'a>(
		&'a mut self,
		encoded_data: &'a [u8],
		is_key_frame: bool,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &'a mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
	) -> Result<FramePacketizer<'a>, ()> {
		// Eagerly read current encryption key and update cipher if rotated.
		self.maybe_update_cipher();

		tracing::trace!(
			"Packetizing frame {}, size={}, keyframe={}, fec={}%",
			frame_number,
			encoded_data.len(),
			is_key_frame,
			fec_percentage,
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
			frame_type: if is_key_frame { 2 } else { 1 },
			last_payload_len: last_shard_size as u32,
		};

		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		video_frame_header.serialize(&mut header_bytes);

		// The total size of a shard (RTP + padding + NvVideoPacket + payload).
		let requested_shard_size = PAYLOAD_OFFSET + requested_shard_payload_size;

		// When encryption is enabled, reserve space for the per-shard prefix.
		let prefix_size = if self.cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };
		let wire_shard_size = requested_shard_size + prefix_size;
		let chunk_shards = gso_segments_per_send(MAX_GSO_CHUNK_SEGMENTS, wire_shard_size);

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

		Ok(FramePacketizer {
			packetizer: self,
			encoded_data,
			header_bytes,
			packet_data_len,
			requested_shard_payload_size,
			requested_shard_size,
			prefix_size,
			chunk_shards,
			minimum_fec_packets,
			fec_percentage,
			frame_number,
			sequence_number,
			rtp_timestamp,
			nr_blocks,
			shards_per_block,
			larger_blocks,
			last_block_index,
			block_index: 0,
			block_shard_cursor: 0,
		})
	}

	/// Packetize an encoded frame into a single batch of network-ready shards.
	///
	/// Convenience wrapper over [`Self::begin_frame`] for callers that want the
	/// entire frame in one `ShardBatch`.
	#[allow(clippy::too_many_arguments)]
	#[allow(dead_code)]
	pub fn packetize(
		&mut self,
		encoded_data: &[u8],
		is_key_frame: bool,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
	) -> Result<ShardBatch, ()> {
		let mut chunks = self.begin_frame(
			encoded_data,
			is_key_frame,
			requested_packet_size,
			minimum_fec_packets,
			fec_percentage,
			frame_number,
			sequence_number,
			rtp_timestamp,
			frame_processing_latency,
		)?;
		let mut all_shards = ShardBatch::empty();
		while let Some(chunk) = chunks.next_chunk() {
			all_shards.extend(chunk?);
		}
		Ok(all_shards)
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

/// Incremental per-frame packetizer returned by [`Packetizer::begin_frame`].
///
/// Yields network-ready [`ShardBatch`] chunks so the video sender can flush
/// early UDP GSO chunks while remaining shards are still being built.
pub(crate) struct FramePacketizer<'a> {
	packetizer: &'a mut Packetizer,
	encoded_data: &'a [u8],
	header_bytes: [u8; VIDEO_FRAME_HEADER_SIZE],
	packet_data_len: usize,
	requested_shard_payload_size: usize,
	requested_shard_size: usize,
	prefix_size: usize,
	chunk_shards: usize,
	minimum_fec_packets: u32,
	fec_percentage: u8,
	frame_number: u32,
	sequence_number: &'a mut u32,
	rtp_timestamp: u32,
	nr_blocks: usize,
	shards_per_block: usize,
	larger_blocks: usize,
	last_block_index: u8,
	block_index: usize,
	block_shard_cursor: usize,
}

impl FramePacketizer<'_> {
	/// Whether more chunks remain to be produced for this frame.
	pub fn has_more(&self) -> bool {
		self.block_index < self.nr_blocks
	}

	/// Build and return the next network-ready [`ShardBatch`] chunk.
	pub fn next_chunk(&mut self) -> Option<Result<ShardBatch, ()>> {
		if self.block_index >= self.nr_blocks {
			return None;
		}

		let block_index = self.block_index;
		let start = block_index * self.shards_per_block + block_index.min(self.larger_blocks);
		let end = start + self.shards_per_block + usize::from(block_index < self.larger_blocks);
		let nr_data_shards = end - start;
		assert!(nr_data_shards != 0);

		let (nr_parity_shards, block_fec_percentage) =
			fec_parameters(nr_data_shards, self.fec_percentage, self.minimum_fec_packets);

		if nr_parity_shards == 0 {
			// Fast path (0% FEC): no Reed-Solomon encoding is needed, so flush
			// GSO-sized chunks incrementally to minimize TTFP on single-block
			// frames.
			let cursor = self.block_shard_cursor;
			let chunk_end = (cursor + self.chunk_shards).min(nr_data_shards);
			let chunk_len = chunk_end - cursor;

			let mut shard_buf = ShardBuf::new(chunk_len, self.requested_shard_size, self.prefix_size);
			self.write_data_shards(
				&mut shard_buf,
				block_index,
				start,
				nr_data_shards,
				cursor..chunk_end,
				block_fec_percentage,
			);

			if let Err(()) = self
				.packetizer
				.encrypt_shards(&mut shard_buf, chunk_len, self.frame_number)
			{
				self.block_index = self.nr_blocks;
				return Some(Err(()));
			}

			self.block_shard_cursor = chunk_end;
			if self.block_shard_cursor >= nr_data_shards {
				self.block_index += 1;
				self.block_shard_cursor = 0;
			}

			return Some(Ok(shard_buf.into_batch()));
		}

		// Non-zero FEC path: materialize the full FEC block, compute parity,
		// patch parity headers, encrypt, and flush the block immediately.
		let t_fec_encoder = Instant::now();
		let encoder = match self.packetizer.get_fec_encoder(nr_data_shards, nr_parity_shards) {
			Ok(encoder) => encoder,
			Err(()) => {
				self.block_index = self.nr_blocks;
				return Some(Err(()));
			},
		};
		let fec_encoder_us = t_fec_encoder.elapsed().as_micros();

		tracing::trace!(
			"Sending block {block_index} with {nr_data_shards} data shards and {nr_parity_shards} parity shards."
		);

		let total_shards = nr_data_shards + nr_parity_shards;
		let t_alloc = Instant::now();
		let mut shard_buf = ShardBuf::new(total_shards, self.requested_shard_size, self.prefix_size);
		let alloc_us = t_alloc.elapsed().as_micros();

		let t_data_write = Instant::now();
		// Inline data shard writes so `encoder` borrow is released right after encode.
		for block_shard_index in 0..nr_data_shards {
			let data_shard_index = start + block_shard_index;
			let payload_start = data_shard_index * self.requested_shard_payload_size;
			let payload_len = self
				.requested_shard_payload_size
				.min(self.packet_data_len - payload_start);

			let shard = shard_buf.shard_mut(block_shard_index);
			write_rtp_header(shard, *self.sequence_number as u16, self.rtp_timestamp);

			let mut flags = RtpFlag::ContainsPicData as u8;
			if block_shard_index == 0 {
				flags |= RtpFlag::StartOfFrame as u8;
			}
			if block_shard_index == nr_data_shards - 1 {
				flags |= RtpFlag::EndOfFrame as u8;
			}
			write_nv_video_packet(
				&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
				*self.sequence_number << 8,
				self.frame_number,
				flags,
				((block_index as u8) << 4) | self.last_block_index,
				(block_shard_index << 12 | nr_data_shards << 22 | block_fec_percentage << 4) as u32,
			);
			copy_header_and_data(
				&mut shard[PAYLOAD_OFFSET..],
				&self.header_bytes,
				self.encoded_data,
				payload_start,
				payload_len,
			);
			*self.sequence_number += 1;
		}
		let data_write_us = t_data_write.elapsed().as_micros();

		let mut fec_slices = shard_buf.as_fec_slices();
		let t_fec_compute = Instant::now();
		if let Err(e) = encoder.encode(&mut fec_slices) {
			tracing::warn!("Failed to encode packet as FEC shards: {e}");
			self.block_index = self.nr_blocks;
			return Some(Err(()));
		}
		let fec_compute_us = t_fec_compute.elapsed().as_micros();

		let t_fec_headers = Instant::now();
		// Write headers for parity shards. FEC overwrites the entire shard
		// content, so we patch the fields Moonlight needs afterward.
		for block_shard_index in 0..nr_parity_shards {
			let shard = shard_buf.shard_mut(nr_data_shards + block_shard_index);

			// RTP header.
			shard[0] = 0x90;
			shard[1] = 0; // packet_type
			shard[2..4].copy_from_slice(&(*self.sequence_number as u16).to_be_bytes());

			// NvVideoPacket fields that Moonlight needs.
			let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
			nv[4..8].copy_from_slice(&self.frame_number.to_le_bytes()); // frame_index
			nv[11] = ((block_index as u8) << 4) | self.last_block_index; // multi_fec_blocks
			let fec_info =
				((nr_data_shards + block_shard_index) << 12 | nr_data_shards << 22 | block_fec_percentage << 4) as u32;
			nv[12..16].copy_from_slice(&fec_info.to_le_bytes()); // fec_info

			*self.sequence_number += 1;
		}
		let fec_headers_us = t_fec_headers.elapsed().as_micros();

		if let Err(()) = self
			.packetizer
			.encrypt_shards(&mut shard_buf, total_shards, self.frame_number)
		{
			self.block_index = self.nr_blocks;
			return Some(Err(()));
		}

		tracing::trace!(
			"Packetize block {block_index} breakdown: alloc_us={alloc_us} data_write_us={data_write_us} fec_encoder_us={fec_encoder_us} fec_compute_us={fec_compute_us} fec_headers_us={fec_headers_us}",
		);

		self.block_index += 1;
		self.block_shard_cursor = 0;
		Some(Ok(shard_buf.into_batch()))
	}

	fn write_data_shards(
		&mut self,
		shard_buf: &mut ShardBuf,
		block_index: usize,
		block_start: usize,
		nr_data_shards: usize,
		block_shard_range: std::ops::Range<usize>,
		block_fec_percentage: usize,
	) {
		for (local_index, block_shard_index) in block_shard_range.enumerate() {
			let data_shard_index = block_start + block_shard_index;
			let payload_start = data_shard_index * self.requested_shard_payload_size;
			let payload_len = self
				.requested_shard_payload_size
				.min(self.packet_data_len - payload_start);

			let shard = shard_buf.shard_mut(local_index);

			// Write RTP header.
			write_rtp_header(shard, *self.sequence_number as u16, self.rtp_timestamp);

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
				*self.sequence_number << 8,
				self.frame_number,
				flags,
				((block_index as u8) << 4) | self.last_block_index,
				(block_shard_index << 12 | nr_data_shards << 22 | block_fec_percentage << 4) as u32,
			);

			// Copy payload from [header ++ encoded_data].
			copy_header_and_data(
				&mut shard[PAYLOAD_OFFSET..],
				&self.header_bytes,
				self.encoded_data,
				payload_start,
				payload_len,
			);

			*self.sequence_number += 1;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::collections::BTreeMap;

	fn packetizer() -> Packetizer {
		let (_, keys) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: vec![0x42; 16],
			remote_input_key_id: 1,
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
			let batch = packetizer().packetize(&data, true, 80, 2, 20, 1, &mut 0, 0, 0).unwrap();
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
	fn oversized_frame_does_not_consume_sequence_numbers() {
		let mut sequence = 77;
		let result = packetizer().packetize(&frame(4093), true, 80, 2, 20, 1, &mut sequence, 0, 0);
		assert!(result.is_err());
		assert_eq!(sequence, 77);
	}

	#[test]
	fn parity_matches_the_advertised_percentage() {
		for (data_shards, percentage, minimum) in
			[(213, 20, 0), (1, 20, 2), (40, 0, 2), (40, 20, u32::MAX), (600, 100, 2)]
		{
			let batch = packetizer()
				.packetize(&frame(data_shards), true, 80, minimum, percentage, 1, &mut 0, 0, 0)
				.unwrap();
			for block in blocks(&batch) {
				let (data, parity) = counts(block[0]);
				assert_eq!(
					block.len(),
					data + parity,
					"{data_shards} data packets, minimum {minimum}"
				);
				if percentage == 0 {
					assert_eq!(parity, 0, "{data_shards} data packets, minimum {minimum}");
				} else {
					assert!(parity > 0, "{data_shards} data packets, minimum {minimum}");
				}
			}
		}
	}

	#[test]
	fn zero_fec_bypasses_minimum_fec_packets() {
		assert_eq!(fec_parameters(228, 0, 2), (0, 0));
		assert_eq!(fec_parameters(1, 0, 4), (0, 0));
		assert_eq!(fec_parameters(100, 0, u32::MAX), (0, 0));

		// Verify wire headers advertise fecPercentage == 0 and emit zero parity shards.
		let data = vec![0xABu8; 312_500];
		let mut seq = 1;
		let batch = packetizer()
			.packetize(&data, false, 1392, 2, 0, 1, &mut seq, 90_000, 0)
			.unwrap();
		let expected_data_shards = (data.len() + VIDEO_FRAME_HEADER_SIZE).div_ceil(1392 - NV_VIDEO_PACKET_SIZE);
		assert_eq!(batch.shard_count(), expected_data_shards);
		assert_eq!(seq, 1 + expected_data_shards as u32);
		for packet in batch.as_bytes().chunks_exact(batch.shard_size()) {
			let fec_info = u32::from_le_bytes(packet[28..32].try_into().unwrap());
			let advertised_pct = (fec_info >> 4) & 0xff;
			assert_eq!(advertised_pct, 0);
		}
	}

	#[test]
	fn zero_fec_flushes_in_gso_sized_chunks() {
		let data = vec![0x5Au8; 312_500]; // 228 shards at 1392-byte packet size
		let mut p = packetizer();
		let mut seq = 1;
		let mut chunks = p.begin_frame(&data, false, 1392, 2, 0, 1, &mut seq, 90_000, 0).unwrap();
		let mut chunk_counts = Vec::new();
		while let Some(chunk) = chunks.next_chunk() {
			chunk_counts.push(chunk.unwrap().shard_count());
		}
		assert!(!chunks.has_more());
		// 228 shards split into 46-shard GSO chunks: 46 * 4 + 44 = 228.
		assert_eq!(chunk_counts, vec![46, 46, 46, 46, 44]);
	}

	#[test]
	fn warm_up_ladder_populates_all_nonzero_steps() {
		let mut p = packetizer();
		p.warm_up_ladder_up_to(&[20, 10, 5, 0], 2, 32);
		for pct in [20u8, 10, 5] {
			let (parity, _) = fec_parameters(30, pct, 2);
			assert!(
				p.fec_encoders.contains_key(&(30, parity)),
				"missing pre-warmed encoder for {pct}% (30, {parity})"
			);
		}
		// 0% never creates any zero-parity encoder entries.
		assert!(!p.fec_encoders.keys().any(|&(_, parity)| parity == 0));
	}

	#[test]
	fn encrypted_zero_fec_streaming_matches_single_batch() {
		let (_, keys1) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: vec![0x42; 16],
			remote_input_key_id: 1,
		});
		let (_, keys2) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: vec![0x42; 16],
			remote_input_key_id: 1,
		});
		let mut p_stream = Packetizer::new(true, keys1);
		let mut p_batch = Packetizer::new(true, keys2);

		let data = vec![0x7Cu8; 312_500];
		let mut seq_stream = 1;
		let mut chunks = p_stream
			.begin_frame(&data, false, 1392, 2, 0, 1, &mut seq_stream, 90_000, 0)
			.unwrap();
		let mut streamed = ShardBatch::empty();
		let mut chunk_counts = Vec::new();
		while let Some(chunk) = chunks.next_chunk() {
			let c = chunk.unwrap();
			chunk_counts.push(c.shard_count());
			streamed.extend(c);
		}
		// Encrypted shard size is 1440 bytes -> 65507 / 1440 = 45 shards per GSO chunk.
		assert_eq!(chunk_counts, vec![45, 45, 45, 45, 45, 3]);

		let mut seq_batch = 1;
		let single = p_batch
			.packetize(&data, false, 1392, 2, 0, 1, &mut seq_batch, 90_000, 0)
			.unwrap();
		assert_eq!(seq_stream, seq_batch);
		assert_eq!(streamed.shard_size(), single.shard_size());
		assert_eq!(streamed.as_bytes(), single.as_bytes());
	}
}
