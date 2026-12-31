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
/// Buffers are checked out by [`ShardBatch::from_pool`] and returned automatically
/// when the resulting [`ShardBatch`] is dropped.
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
	/// Check out a buffer from `pool` sized for `shard_count` shards of `shard_size` bytes each.
	///
	/// Reused bytes in the returned buffer may contain stale data from previous
	/// frames; callers must overwrite all active header, padding, and payload bytes.
	pub fn from_pool(pool: Arc<ShardPool>, shard_count: usize, shard_size: usize) -> Self {
		let len = shard_count * shard_size;
		let data = pool.checkout(len);
		Self {
			data,
			len,
			shard_size,
			pool: Some(pool),
		}
	}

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
	/// Borrow one FEC block, including its parity slots, with block-local indices.
	pub fn block_mut(&mut self, offset: usize, count: usize, prefix_size: usize) -> ShardBuf<'_> {
		let stride = self.shard_size;
		ShardBuf {
			data: &mut self.data[..self.len][offset * stride..(offset + count) * stride],
			stride,
			prefix_size,
		}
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
///
/// Each shard slot in the buffer has the layout:
///   `[prefix (prefix_size bytes)] [data (data_size bytes)]`
///
/// The prefix region is reserved for per-shard metadata (e.g. encryption
/// headers) and is **not** included in FEC encoding.
pub(crate) struct ShardBuf<'a> {
	data: &'a mut [u8],
	/// Total bytes per shard slot (prefix_size + data_size).
	stride: usize,
	/// Bytes reserved before each shard for per-shard metadata.
	prefix_size: usize,
}

impl ShardBuf<'_> {
	/// Returns a mutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard_mut(&mut self, index: usize) -> &mut [u8] {
		let start = index * self.stride;
		&mut self.data[start + self.prefix_size..start + self.stride]
	}

	/// Returns a mutable reference to the prefix portion of the shard.
	pub fn prefix_mut(&mut self, index: usize) -> &mut [u8] {
		let start = index * self.stride;
		&mut self.data[start..start + self.prefix_size]
	}

	/// FEC covers the shard data only, excluding any encryption prefix.
	pub fn as_fec_slices(&mut self) -> Vec<&mut [u8]> {
		self.data
			.chunks_exact_mut(self.stride)
			.map(|slot| &mut slot[self.prefix_size..])
			.collect()
	}
}
