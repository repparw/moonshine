/// A batch of equal-sized network shards stored in a single contiguous buffer.
///
/// Replaces `Vec<Vec<u8>>` to avoid one heap allocation per shard
/// (~50–100 per frame). All shards are packed into a single `Vec<u8>`
/// and accessed via `chunks_exact(shard_size)`.
#[allow(dead_code)]
pub(crate) struct ShardBatch {
	/// Contiguous buffer holding `shard_count * shard_size` bytes.
	data: Vec<u8>,
	/// Size of each shard in bytes.
	shard_size: usize,
}

#[allow(dead_code)]
impl ShardBatch {
	/// Allocate zeroed slots for all data and parity shards in a frame.
	pub fn new(shard_count: usize, shard_size: usize) -> Self {
		Self {
			data: vec![0; shard_count * shard_size],
			shard_size,
		}
	}

	#[cfg(test)]
	pub fn empty() -> Self {
		Self::new(0, 0)
	}

	/// Raw contiguous buffer for GSO sends.
	pub fn as_bytes(&self) -> &[u8] {
		&self.data
	}

	/// Size of each individual shard.
	pub fn shard_size(&self) -> usize {
		self.shard_size
	}

	/// Number of shards in this batch.
	pub fn shard_count(&self) -> usize {
		self.data.len().checked_div(self.shard_size).unwrap_or(0)
	}

	/// Borrow one FEC block, including its parity slots, with block-local indices.
	pub fn block_mut(&mut self, offset: usize, count: usize, prefix_size: usize) -> ShardBuf<'_> {
		let stride = self.shard_size;
		ShardBuf {
			data: &mut self.data[offset * stride..(offset + count) * stride],
			stride,
			prefix_size,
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

/// A reusable owned buffer of equal-sized shards for block-streaming packetization.
///
/// Reused across blocks and frames via [`PooledShardBuf::prepare`] to avoid
/// per-block heap allocations and minor page faults.
pub(crate) struct PooledShardBuf {
	data: Vec<u8>,
	/// Total bytes per shard slot (prefix_size + data_size).
	stride: usize,
	/// Bytes reserved before each shard for per-shard metadata.
	prefix_size: usize,
	/// Bytes of actual shard data (RTP + padding + NvVideoPacket + payload).
	data_size: usize,
	shard_count: usize,
}

impl PooledShardBuf {
	/// Create an empty reusable buffer without allocating.
	pub fn empty() -> Self {
		Self {
			data: Vec::new(),
			stride: 0,
			prefix_size: 0,
			data_size: 0,
			shard_count: 0,
		}
	}

	/// Prepare the buffer for `shard_count` shards of `data_size` bytes each,
	/// with `prefix_size` bytes reserved before each shard.
	///
	/// Reuses the existing allocation without zeroing previously written bytes;
	/// callers must overwrite or explicitly zero any padding/trailing regions
	/// they rely on being zero.
	pub fn prepare(&mut self, shard_count: usize, data_size: usize, prefix_size: usize) {
		let stride = prefix_size + data_size;
		let needed = shard_count * stride;
		if self.data.len() < needed {
			self.data.resize(needed, 0);
		}
		self.stride = stride;
		self.prefix_size = prefix_size;
		self.data_size = data_size;
		self.shard_count = shard_count;
	}

	/// Total byte stride of each shard slot (prefix + data).
	pub fn stride(&self) -> usize {
		self.stride
	}

	/// Returns an immutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard(&self, index: usize) -> &[u8] {
		debug_assert!(index < self.shard_count);
		let start = index * self.stride + self.prefix_size;
		&self.data[start..start + self.data_size]
	}

	/// Returns a mutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard_mut(&mut self, index: usize) -> &mut [u8] {
		debug_assert!(index < self.shard_count);
		let start = index * self.stride + self.prefix_size;
		&mut self.data[start..start + self.data_size]
	}

	/// Borrow the active shards as a [`ShardBuf`] view.
	pub fn as_buf_mut(&mut self) -> ShardBuf<'_> {
		let end = self.shard_count * self.stride;
		ShardBuf {
			data: &mut self.data[..end],
			stride: self.stride,
			prefix_size: self.prefix_size,
		}
	}

	/// Returns the contiguous wire bytes (prefix + data) for shards in `range`.
	pub fn range_bytes(&self, range: std::ops::Range<usize>) -> &[u8] {
		debug_assert!(range.start <= range.end && range.end <= self.shard_count);
		let start = range.start * self.stride;
		let end = range.end * self.stride;
		&self.data[start..end]
	}

	/// Populate a reusable `scratch` vector with mutable shard slices for FEC
	/// encoding and invoke `f` with them.
	///
	/// A drop guard clears `scratch` unconditionally when this function exits
	/// (including on error or unwind) so no raw slice pointers survive.
	pub fn with_fec_slices<R>(
		&mut self,
		scratch: &mut Vec<ShardSlice<'static>>,
		f: impl FnOnce(&mut [ShardSlice<'_>]) -> R,
	) -> R {
		struct ClearOnDrop<'a>(&'a mut Vec<ShardSlice<'static>>);
		impl Drop for ClearOnDrop<'_> {
			fn drop(&mut self) {
				self.0.clear();
			}
		}

		scratch.clear();
		scratch.reserve(self.shard_count);
		let guard = ClearOnDrop(scratch);

		let ptr = self.data.as_mut_ptr();
		let stride = self.stride;
		let prefix_size = self.prefix_size;
		let data_size = self.data_size;
		for i in 0..self.shard_count {
			// SAFETY: Each index `i < self.shard_count` points to a distinct,
			// non-overlapping region within `self.data[..self.shard_count * stride]`.
			// The `'static` lifetime is only stored transiently inside `guard.0`,
			// shortened to the local borrow before passing to `f`, and cleared
			// unconditionally by `ClearOnDrop` before `&mut self` is released.
			let slice = unsafe { std::slice::from_raw_parts_mut(ptr.add(i * stride + prefix_size), data_size) };
			guard.0.push(ShardSlice(slice));
		}

		// SAFETY: `ShardSlice` is `#[repr(transparent)]`, so shortening the
		// slice element lifetime from `'static` to the local borrow of `self`
		// is sound and prevents `f` from retaining references beyond this call.
		let slices: &mut [ShardSlice<'_>] =
			unsafe { std::mem::transmute::<&mut [ShardSlice<'static>], &mut [ShardSlice<'_>]>(guard.0.as_mut_slice()) };
		f(slices)
	}
}

/// A mutable reference to one shard within a `PooledShardBuf`.
///
/// Implements `AsRef<[u8]> + AsMut<[u8]>` so it can be used with
/// fec-rs's `encode()` method.
#[repr(transparent)]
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
