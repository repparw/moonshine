use std::sync::{Arc, Mutex};

/// Maximum number of frame buffers retained in a [`ShardPool`].
pub(crate) const MAX_POOLED_BUFFERS: usize = 4;

/// Maximum capacity (in bytes) of a buffer eligible to be returned to a [`ShardPool`].
///
/// Multi-megabyte burst frames (e.g. 4.8 MiB 0-parity keyframes) exceed this cap
/// and are freed on drop rather than pinned in RSS.
pub(crate) const MAX_POOLED_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Bounded pool of reusable contiguous shard buffers.
///
/// Buffers are checked out by [`ShardBuf::from_pool`] and returned automatically
/// when the resulting [`ShardBuf`] or [`ShardBatch`] is dropped.
#[derive(Default)]
pub(crate) struct ShardPool {
	buffers: Mutex<Vec<Vec<u8>>>,
}

impl ShardPool {
	/// Create an empty shard buffer pool.
	pub fn new() -> Self {
		Self {
			buffers: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
		}
	}

	/// Check out a buffer with at least `required_bytes` initialized bytes.
	///
	/// Requests exceeding [`MAX_POOLED_BUFFER_BYTES`] bypass the pool and allocate
	/// directly so oversized bursts do not evict or reallocate warm pooled buffers.
	/// Previously initialized bytes beyond `required_bytes` are kept in `Vec::len`
	/// (not truncated), so frame-size oscillations do not trigger repeated zero-fills.
	fn checkout(&self, required_bytes: usize) -> Vec<u8> {
		if required_bytes > MAX_POOLED_BUFFER_BYTES {
			return vec![0u8; required_bytes];
		}
		let mut buf = {
			let mut buffers = self.buffers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
			buffers.pop().unwrap_or_default()
		};
		if buf.len() < required_bytes {
			buf.resize(required_bytes, 0);
		}
		buf
	}

	/// Return a buffer to the pool if it is non-empty, within the capacity cap,
	/// and the pool has room.
	fn checkin(&self, buf: Vec<u8>) {
		if buf.capacity() == 0 || buf.capacity() > MAX_POOLED_BUFFER_BYTES {
			return;
		}
		let mut buffers = self.buffers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if buffers.len() < MAX_POOLED_BUFFERS {
			buffers.push(buf);
		}
	}

	#[cfg(test)]
	pub(crate) fn len(&self) -> usize {
		self.buffers
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.len()
	}

	#[cfg(test)]
	pub(crate) fn seed_raw(&self, buf: Vec<u8>) {
		self.buffers
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.push(buf);
	}
}

/// A batch of equal-sized network shards stored in a single contiguous buffer.
///
/// Replaces `Vec<Vec<u8>>` to avoid one heap allocation per shard
/// (~50–100 per frame). All shards are packed into a single `Vec<u8>`
/// and accessed via `chunks_exact(shard_size)`.
pub(crate) struct ShardBatch {
	/// Contiguous buffer holding at least `len` initialized bytes.
	data: Vec<u8>,
	/// Active byte length (`shard_count * shard_size`), `<= data.len()`.
	len: usize,
	/// Size of each shard in bytes.
	shard_size: usize,
	/// Optional pool to return `data` to when this batch is dropped.
	pool: Option<Arc<ShardPool>>,
}

impl ShardBatch {
	/// Create an empty batch (no allocation).
	#[cfg(test)]
	pub fn empty() -> Self {
		Self {
			data: Vec::new(),
			len: 0,
			shard_size: 0,
			pool: None,
		}
	}

	/// Raw contiguous buffer for GSO sends.
	pub fn as_bytes(&self) -> &[u8] {
		&self.data[..self.len]
	}

	/// Size of each individual shard.
	pub fn shard_size(&self) -> usize {
		self.shard_size
	}

	/// Number of shards in this batch.
	pub fn shard_count(&self) -> usize {
		self.len.checked_div(self.shard_size).unwrap_or(0)
	}
}

impl Drop for ShardBatch {
	fn drop(&mut self) {
		if let Some(pool) = self.pool.take() {
			let data = std::mem::take(&mut self.data);
			pool.checkin(data);
		}
	}
}

/// A mutable view of equal-sized shards backed by a contiguous buffer.
///
/// Used during packetization to build data shards and run FEC encoding.
/// Can be converted into a `ShardBatch` when done.
///
/// Each shard slot in the buffer has the layout:
///   `[prefix (prefix_size bytes)] [data (data_size bytes)]`
///
/// The prefix region is reserved for per-shard metadata (e.g. encryption
/// headers) and is **not** included in FEC encoding.
pub(crate) struct ShardBuf {
	data: Vec<u8>,
	/// Active byte length (`shard_count * stride`), `<= data.len()`.
	len: usize,
	/// Total bytes per shard slot (prefix_size + data_size).
	stride: usize,
	/// Bytes reserved before each shard for per-shard metadata.
	prefix_size: usize,
	/// Bytes of actual shard data (RTP + padding + NvVideoPacket + payload).
	data_size: usize,
	shard_count: usize,
	/// Optional pool to return `data` to on drop if not converted into a [`ShardBatch`].
	pool: Option<Arc<ShardPool>>,
}

impl ShardBuf {
	/// Check out a buffer from `pool` sized for `shard_count` shards of `data_size`
	/// bytes each, with `prefix_size` bytes reserved before each shard.
	///
	/// Reused bytes in the returned buffer may contain stale data from previous
	/// frames; callers must overwrite all active header, padding, and payload bytes.
	pub fn from_pool(pool: Arc<ShardPool>, shard_count: usize, data_size: usize, prefix_size: usize) -> Self {
		let stride = prefix_size + data_size;
		let len = shard_count * stride;
		let data = pool.checkout(len);
		Self {
			data,
			len,
			stride,
			prefix_size,
			data_size,
			shard_count,
			pool: Some(pool),
		}
	}

	/// Returns a mutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard_mut(&mut self, index: usize) -> &mut [u8] {
		debug_assert!(index < self.shard_count);
		let start = index * self.stride + self.prefix_size;
		&mut self.data[start..start + self.data_size]
	}

	/// Returns a mutable reference to the prefix portion of the shard.
	pub fn prefix_mut(&mut self, index: usize) -> &mut [u8] {
		debug_assert!(index < self.shard_count);
		let start = index * self.stride;
		&mut self.data[start..start + self.prefix_size]
	}

	/// Provide mutable shard slices for a contiguous range of shards for FEC encoding.
	///
	/// Returns a `Vec` of `ShardSlice` wrappers that implement
	/// `AsRef<[u8]> + AsMut<[u8]>`, suitable for fec-rs.
	///
	/// Only the data portion of each shard is included; the prefix is excluded.
	pub fn as_fec_slices_range(&mut self, start_shard: usize, count: usize) -> Vec<ShardSlice<'_>> {
		assert!(
			start_shard
				.checked_add(count)
				.is_some_and(|end| end <= self.shard_count),
			"FEC slice range {start_shard}..+{count} out of bounds for {} shards",
			self.shard_count
		);
		let prefix_size = self.prefix_size;
		self.data[..self.len]
			.chunks_exact_mut(self.stride)
			.skip(start_shard)
			.take(count)
			.map(|chunk| ShardSlice(&mut chunk[prefix_size..]))
			.collect()
	}

	/// Convert into a ShardBatch for sending over the channel.
	///
	/// The batch shard size equals the full stride (prefix + data) so that
	/// both regions are transmitted in a single UDP send.
	pub fn into_batch(mut self) -> ShardBatch {
		let data = std::mem::take(&mut self.data);
		let pool = self.pool.take();
		ShardBatch {
			data,
			len: self.len,
			shard_size: self.stride,
			pool,
		}
	}
}

impl Drop for ShardBuf {
	fn drop(&mut self) {
		if let Some(pool) = self.pool.take() {
			let data = std::mem::take(&mut self.data);
			pool.checkin(data);
		}
	}
}

/// A mutable reference to one shard within a `ShardBuf`.
///
/// Implements `AsRef<[u8]> + AsMut<[u8]>` so it can be used with
/// fec-rs's `encode()` method.
pub(crate) struct ShardSlice<'a>(&'a mut [u8]);

impl AsRef<[u8]> for ShardSlice<'_> {
	fn as_ref(&self) -> &[u8] {
		self.0
	}
}

impl AsMut<[u8]> for ShardSlice<'_> {
	fn as_mut(&mut self) -> &mut [u8] {
		self.0
	}
}
