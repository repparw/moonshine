//! Zero-copy DMA-BUF import into Vulkan images for video encoding.
//!
//! `DmaBufImporter` caches [`DmaBufImage`] imports per DMA-BUF file descriptor,
//! avoiding per-frame `vkCreateImage` + `vkAllocateMemory` (~0.5–1.5ms on NVIDIA).
//!
//! The cache is keyed by raw fd rather than `wl_buffer` ObjectId because the
//! NVIDIA Wayland WSI creates a new `wl_buffer` wrapper each frame while the
//! underlying DMA-BUF fd is stable.
//!
//! Kernel fd recycling is caught by a two-layer check on every cache hit:
//! 1. Import parameters (format, dimensions, modifier, plane layouts, and
//!    encoder generation) — catches genuine reconfigurations (e.g. PQ → scRGB
//!    HDR switch or encoder reconfigure).
//! 2. Buffer identity — catches a recycled fd number pointing at a new buffer
//!    whose parameters happen to be identical.
//!
//! The buffer identity check uses one of two methods. [`KcmpProbe`] picks the
//! method once per process:
//! - `kcmp(2)` (preferred). It checks whether two fds share one open file
//!   description, the kernel's `struct file`. All DMA-BUF fds in a session are
//!   dups of the exporter's single `struct file`, so this means "same buffer".
//! - Inode comparison (fallback). `fstat(2)` returns the device and inode
//!   number of the file behind an fd. Since Linux 5.3, each DMA-BUF has its own
//!   inode on the kernel's dmabuf pseudo-filesystem, so equal numbers mean the
//!   same buffer. Moonshine uses this method when a seccomp filter blocks
//!   `kcmp(2)` (Podman's default profile, Flatpak) or the kernel lacks it.
//!
//! Each cache entry holds a `dup` of its fd. The `dup` keeps the buffer alive,
//! so its inode stays in use and `kcmp(2)` has an fd to compare against.
//!
//! Entries are refcounted: the encoding loop holds an `Arc` while a frame it
//! submitted may still be read. Each entry owns a pixelforge [`DmaBufImage`],
//! which knows which frames read it; dropping the entry waits for them before
//! the image is destroyed.
//!
//! The startup healthcheck reports which method is in use. It warns, but does
//! not refuse startup, when `kcmp(2)` is unavailable.

use ash::vk;
use pixelforge::{DmaBuf, DmaBufImage, DmaBufPlane as PfDmaBufPlane, VideoContext};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::io::BorrowedFd;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, trace};

use super::encoder::StreamEncoder;

/// TTL before a cached import is evicted. 2s covers in-flight GPU work
/// (~16ms depth-2 at 120fps) while keeping VRAM under control.
const CACHE_TTL: Duration = Duration::from_secs(2);

/// Sweep for stale entries every N `import_or_reuse` calls.
const SWEEP_INTERVAL_CALLS: u32 = 60;

/// Maximum time to wait for the GPU to finish reading a submitted DMA-BUF
/// before returning control to the encoding loop. Prevents a wedged GPU from
/// hanging the pipeline thread indefinitely.
const RELEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-iteration poll slice for `vkWaitSemaphores` so session shutdown
/// interrupts a release wait within ~50ms.
const RELEASE_WAIT_POLL_SLICE: Duration = Duration::from_millis(50);

/// A single DMA-BUF plane descriptor.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DmaBufPlane {
	pub fd: RawFd,
	/// Offset within the DMA-BUF to the start of this plane.
	pub offset: u32,
	/// Row stride in bytes.
	pub stride: u32,
	/// DRM format modifier.
	pub modifier: u64,
}

/// Identifying parameters of a DMA-BUF import. A cached image may only be
/// reused when all of these match the new request; a mismatch on the same fd
/// means the fd number was recycled for a different buffer or the encoder was
/// reconfigured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImportParams {
	width: u32,
	height: u32,
	/// Explicit DRM fourcc (`u32`, since pixelforge 0.15 does not re-export `drm_format` at root).
	drm_fourcc: u32,
	modifier: u64,
	plane_count: usize,
	/// (offset, stride) per plane.
	plane_layouts: [(u32, u32); 4],
	/// Monotonic generation of the [`StreamEncoder`] that imported this buffer.
	encoder_generation: u64,
}

impl ImportParams {
	fn new(width: u32, height: u32, drm_fourcc: u32, encoder_generation: u64, planes: &[DmaBufPlane]) -> Self {
		let mut plane_layouts = [(0, 0); 4];
		for (i, p) in planes.iter().take(4).enumerate() {
			plane_layouts[i] = (p.offset, p.stride);
		}
		Self {
			width,
			height,
			drm_fourcc,
			modifier: planes.first().map_or(0, |p| p.modifier),
			plane_count: planes.len().min(4),
			plane_layouts,
			encoder_generation,
		}
	}
}

/// Outcome of a bounded, shutdown-aware release semaphore wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseWaitOutcome {
	/// Every submission reading the buffer finished.
	Released,
	/// Session shutdown was triggered before the buffer was released.
	Shutdown,
	/// The bounded timeout elapsed without the GPU signalling release.
	TimedOut,
}

/// Wait for a set of timeline points using bounded poll slices so shutdown
/// preempts the wait and a stuck GPU cannot hang forever.
fn wait_points_with_slices<F, S>(
	timeout: Duration,
	poll_slice: Duration,
	is_shutdown: S,
	mut wait_slice: F,
) -> Result<(ReleaseWaitOutcome, Duration), vk::Result>
where
	F: FnMut(Duration) -> vk::Result,
	S: Fn() -> bool,
{
	let started = Instant::now();
	let deadline = started + timeout;
	let slice = poll_slice.max(Duration::from_millis(1));

	loop {
		if is_shutdown() {
			return Ok((ReleaseWaitOutcome::Shutdown, started.elapsed()));
		}

		let now = Instant::now();
		if now >= deadline {
			return Ok((ReleaseWaitOutcome::TimedOut, started.elapsed()));
		}

		let remaining = deadline.saturating_duration_since(now);
		match wait_slice(remaining.min(slice)) {
			vk::Result::SUCCESS => return Ok((ReleaseWaitOutcome::Released, started.elapsed())),
			vk::Result::TIMEOUT => continue,
			err => return Err(err),
		}
	}
}

/// Cached entry for a single compositor buffer slot.
pub(crate) struct CacheEntry<T> {
	value: T,
	params: ImportParams,
	/// Duplicate of the DMA-BUF fd. It keeps the buffer alive for identity checks.
	fd: OwnedFd,
	/// How a later hit checks that its fd still refers to this buffer.
	identity: Identity,
	/// TTL timestamp; `Mutex` lets a cache hit refresh it through a shared `Arc`.
	last_used: Mutex<Instant>,
}

impl<T> CacheEntry<T> {
	/// Check whether `fd` refers to the same DMA-BUF this entry was imported from.
	fn is_same_buffer(&self, fd: BorrowedFd<'_>) -> bool {
		self.identity.matches(self.fd.as_fd(), fd)
	}

	/// Refresh the TTL timestamp.
	fn touch(&self, now: Instant) {
		*self.last_used.lock().expect("CacheEntry last_used mutex poisoned") = now;
	}

	/// Current TTL timestamp.
	fn last_used(&self) -> Instant {
		*self.last_used.lock().expect("CacheEntry last_used mutex poisoned")
	}
}

/// Cached Vulkan DMA-BUF image imported through pixelforge.
pub(crate) struct CachedImport {
	image: DmaBufImage,
	context: VideoContext,
}

impl CachedImport {
	/// The imported image, to submit via [`pixelforge::Frame::external`].
	pub(crate) fn image(&self) -> &DmaBufImage {
		&self.image
	}

	/// Wait (bounded and shutdown-preemptable) for every submitted frame reading
	/// this image to finish, returning the outcome and elapsed wait duration.
	pub(crate) fn wait_released(
		&self,
		is_shutdown: impl Fn() -> bool,
	) -> Result<(ReleaseWaitOutcome, Duration), vk::Result> {
		let points = self.image.released();
		if points.is_empty() {
			return Ok((ReleaseWaitOutcome::Released, Duration::ZERO));
		}

		let semaphores: Vec<vk::Semaphore> = points.iter().map(|p| p.semaphore).collect();
		let values: Vec<u64> = points.iter().map(|p| p.value).collect();
		let wait_info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
		let device = self.context.device();

		wait_points_with_slices(RELEASE_WAIT_TIMEOUT, RELEASE_WAIT_POLL_SLICE, is_shutdown, |slice| {
			let timeout_ns = u64::try_from(slice.as_nanos()).unwrap_or(u64::MAX);
			// SAFETY: `semaphores` and `values` live for the duration of the call and belong to `device`.
			match unsafe { device.wait_semaphores(&wait_info, timeout_ns) } {
				Ok(()) => vk::Result::SUCCESS,
				Err(err) => err,
			}
		})
	}
}

/// How the cache checks that two fds refer to the same DMA-BUF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompareMethod {
	/// Compare open file descriptions with `kcmp(2)`.
	Kcmp,
	/// Compare device and inode numbers from `fstat(2)`.
	Inode,
}

/// Result of the one-time `kcmp(2)` probe.
///
/// The cache and the startup healthcheck read the same result, so the
/// healthcheck reports the method the cache really uses.
#[derive(Debug)]
pub(crate) enum KcmpProbe {
	/// `kcmp(2)` works.
	Available,
	/// `kcmp(2)` failed with this error.
	Unavailable(io::Error),
	/// The probe could not open `/dev/null` to test `kcmp(2)`.
	NoProbeFile(io::Error),
}

impl KcmpProbe {
	/// Probe `kcmp(2)` on first call and return the stored result after that.
	pub(crate) fn get() -> &'static Self {
		static PROBE: OnceLock<KcmpProbe> = OnceLock::new();
		PROBE.get_or_init(|| match File::open("/dev/null") {
			Ok(file) => match kcmp_file(file.as_fd(), file.as_fd()) {
				Ok(_) => Self::Available,
				Err(e) => Self::Unavailable(e),
			},
			Err(e) => Self::NoProbeFile(e),
		})
	}

	/// The comparison method this result selects. Any probe failure selects
	/// the inode method, so the cache always has a working method.
	pub(crate) fn method(&self) -> CompareMethod {
		match self {
			Self::Available => CompareMethod::Kcmp,
			Self::Unavailable(_) | Self::NoProbeFile(_) => CompareMethod::Inode,
		}
	}
}

/// Check with `kcmp(2)` whether two fds share one open file description.
fn kcmp_file(a: BorrowedFd<'_>, b: BorrowedFd<'_>) -> io::Result<bool> {
	/// `KCMP_FILE` — not exposed by `libc` or glibc.
	const KCMP_FILE: libc::c_int = 0;

	// The kernel reads the fds as `unsigned long`. A `BorrowedFd` is never negative.
	let [a, b] = [a, b].map(|fd| libc::c_ulong::from(fd.as_raw_fd().unsigned_abs()));

	// SAFETY: syscall with scalar arguments; fds are only compared, not accessed.
	let result = unsafe { libc::syscall(libc::SYS_kcmp, libc::getpid(), libc::getpid(), KCMP_FILE, a, b) };
	if result < 0 {
		return Err(io::Error::last_os_error());
	}

	// 0 = identical, 1/2 = ordering between distinct files.
	Ok(result == 0)
}

/// Identity of a DMA-BUF: the device and inode number of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BufferId {
	dev: u64,
	ino: u64,
}

impl BufferId {
	/// Read the identity of the file behind `fd` with `fstat(2)`.
	fn of(fd: BorrowedFd<'_>) -> io::Result<Self> {
		let stat = rustix::fs::fstat(fd)?;
		Ok(Self {
			dev: stat.st_dev as u64,
			ino: stat.st_ino as u64,
		})
	}
}

/// What a cache entry keeps to recognise its buffer on a later hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
	/// Compare the entry's fd with the new fd using `kcmp(2)`.
	OpenFile,
	/// Compare with the buffer's identity, read when the entry was created.
	Inode(BufferId),
}

impl Identity {
	/// Record the identity of the buffer behind `fd` for `method`.
	fn read(method: CompareMethod, fd: BorrowedFd<'_>) -> io::Result<Self> {
		match method {
			CompareMethod::Kcmp => Ok(Self::OpenFile),
			CompareMethod::Inode => BufferId::of(fd).map(Self::Inode),
		}
	}

	/// Check whether `fd` refers to the buffer behind `own`, the entry's fd.
	///
	/// An error counts as a different buffer. The cache then imports the
	/// buffer again instead of reusing an image that may be wrong.
	fn matches(self, own: BorrowedFd<'_>, fd: BorrowedFd<'_>) -> bool {
		match self {
			Self::OpenFile => kcmp_file(own, fd).unwrap_or(false),
			Self::Inode(id) => BufferId::of(fd).is_ok_and(|other| other == id),
		}
	}
}

/// Generic per-fd DMA-BUF cache with parameter matching, fd-recycling detection,
/// and two-stage TTL eviction.
struct DmaBufCache<T> {
	/// Buffer identity method, chosen once by [`KcmpProbe`].
	method: CompareMethod,
	/// Per-fd cache; `is_same_buffer` catches recycled fds.
	cache: HashMap<RawFd, Arc<CacheEntry<T>>>,
	/// Stale imports awaiting TTL expiry before the cache drops its `Arc`.
	retired: Vec<Arc<CacheEntry<T>>>,
	/// Calls since the last stale-entry sweep.
	calls_since_sweep: u32,
}

impl<T> DmaBufCache<T> {
	fn new(method: CompareMethod) -> Self {
		Self {
			method,
			cache: HashMap::new(),
			retired: Vec::new(),
			calls_since_sweep: 0,
		}
	}

	fn get_or_insert_with(
		&mut self,
		fd: RawFd,
		params: ImportParams,
		create: impl FnOnce(BorrowedFd<'_>) -> Result<T, String>,
	) -> Result<Arc<CacheEntry<T>>, String> {
		self.calls_since_sweep += 1;
		if self.calls_since_sweep >= SWEEP_INTERVAL_CALLS {
			self.calls_since_sweep = 0;
			self.evict_stale();
		}

		// SAFETY: the caller keeps `fd` open for the duration of this call.
		let borrowed_fd = unsafe { BorrowedFd::borrow_raw(fd) };

		let now = Instant::now();
		if let Some(cached) = self.cache.get(&fd)
			&& cached.params == params
			&& cached.is_same_buffer(borrowed_fd)
		{
			cached.touch(now);
			return Ok(Arc::clone(cached));
		}

		// Miss: retire the stale entry for TTL-deferred release.
		if let Some(stale) = self.cache.remove(&fd) {
			debug!(
				"fd {fd} now refers to a different buffer or encoder generation (params {:?} -> {:?}); retiring stale import",
				stale.params, params
			);
			stale.touch(now);
			self.retired.push(stale);
		}

		// Keep a dup so the buffer stays alive for identity checks.
		let owned_fd = borrowed_fd
			.try_clone_to_owned()
			.map_err(|e| format!("Failed to duplicate DMA-BUF FD for the import cache: {e}"))?;
		let identity = Identity::read(self.method, owned_fd.as_fd())
			.map_err(|e| format!("Failed to read DMA-BUF identity for the import cache: {e}"))?;

		let value = create(borrowed_fd)?;

		let entry = Arc::new(CacheEntry {
			value,
			params,
			fd: owned_fd,
			identity,
			last_used: Mutex::new(now),
		});
		self.cache.insert(fd, Arc::clone(&entry));
		Ok(entry)
	}

	/// Move TTL-expired entries to `retired` for one more `CACHE_TTL` before
	/// releasing the cache's `Arc` (consumers may still pin the image).
	fn evict_stale(&mut self) {
		let now = Instant::now();
		let cutoff = now - CACHE_TTL;

		let mut moved = 0usize;
		let mut expired = Vec::new();
		self.cache.retain(|_, v| {
			if v.last_used() < cutoff {
				v.touch(now);
				expired.push(Arc::clone(v));
				moved += 1;
				false
			} else {
				true
			}
		});
		self.retired.extend(expired);

		let before = self.retired.len();
		self.retired.retain(|v| v.last_used() >= cutoff);
		let dropped = before - self.retired.len();

		if moved > 0 || dropped > 0 {
			trace!(
				"DmaBufCache: retired {moved} stale cache entries, dropped {dropped} from retired, {} live",
				self.cache.len()
			);
		}
	}
}

impl<T> Drop for DmaBufCache<T> {
	fn drop(&mut self) {
		self.cache.clear();
		self.retired.clear();
	}
}

/// Imports DMA-BUF fds into pixelforge [`DmaBufImage`]s with a per-fd cache and TTL eviction.
pub(crate) struct DmaBufImporter {
	context: VideoContext,
	cache: DmaBufCache<Arc<CachedImport>>,
}

impl DmaBufImporter {
	/// Create a new DMA-BUF importer.
	pub fn new(context: VideoContext) -> Self {
		let method = KcmpProbe::get().method();
		debug!("DMA-BUF import cache identity method: {method:?}");

		Self {
			context,
			cache: DmaBufCache::new(method),
		}
	}

	/// Import a DMA-BUF through `encoder`, reusing a cached import on hit.
	/// The returned `Arc` pins the image to the caller.
	pub fn import_or_reuse(
		&mut self,
		encoder: &mut StreamEncoder,
		fd: RawFd,
		width: u32,
		height: u32,
		drm_fourcc: u32,
		planes: &[DmaBufPlane],
	) -> Result<Arc<CachedImport>, String> {
		if planes.is_empty() {
			return Err("At least one DMA-BUF plane is required".to_string());
		}

		let params = ImportParams::new(width, height, drm_fourcc, encoder.generation(), planes);
		let context = self.context.clone();
		let entry = self.cache.get_or_insert_with(fd, params, |borrowed_fd| {
			debug!(
				"First import for fd {fd}: {}x{}, fourcc=0x{drm_fourcc:08X}, stride={}, modifier={:#x}, gen={}",
				width, height, planes[0].stride, planes[0].modifier, params.encoder_generation
			);
			let dup_fd = borrowed_fd
				.try_clone_to_owned()
				.map_err(|e| format!("Failed to duplicate DMA-BUF FD for pixelforge import: {e}"))?;
			let dmabuf = DmaBuf {
				fd: dup_fd,
				width,
				height,
				format: drm_fourcc,
				modifier: planes[0].modifier,
				planes: planes
					.iter()
					.map(|p| PfDmaBufPlane {
						offset: u64::from(p.offset),
						stride: u64::from(p.stride),
					})
					.collect(),
			};
			let image = encoder
				.import(&dmabuf)
				.map_err(|e| format!("Failed to import DMA-BUF into pixelforge: {e}"))?;
			debug!(
				"Imported DMA-BUF fd {fd}: zero_copy={}, modifier={:#x}",
				image.is_zero_copy(),
				image.modifier()
			);
			Ok(Arc::new(CachedImport { image, context }))
		})?;
		Ok(Arc::clone(&entry.value))
	}
}

#[cfg(test)]
mod tests {
	use super::{
		CompareMethod, DmaBufCache, DmaBufPlane, Identity, ImportParams, KcmpProbe, ReleaseWaitOutcome,
		wait_points_with_slices,
	};
	use ash::vk;
	use std::os::fd::{AsFd, AsRawFd, OwnedFd};
	use std::sync::Arc;
	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
	use std::time::Duration;

	const ABGR2101010: u32 = 0x30334241;
	const ABGR16161616F: u32 = 0x48344241;

	fn plane(offset: u32, stride: u32) -> DmaBufPlane {
		DmaBufPlane {
			fd: 42,
			offset,
			stride,
			modifier: 0xdead,
		}
	}

	#[test]
	fn import_params_match_for_identical_buffer() {
		let a = ImportParams::new(1920, 1080, ABGR2101010, 0, &[plane(0, 7680)]);
		let b = ImportParams::new(1920, 1080, ABGR2101010, 0, &[plane(0, 7680)]);
		assert_eq!(a, b);
	}

	#[test]
	fn import_params_detect_recycled_fd_after_format_switch() {
		// PQ → scRGB: format and stride differ, so the fd is a cache miss despite same fd number.
		let pq = ImportParams::new(1920, 1080, ABGR2101010, 0, &[plane(0, 7680)]);
		let scrgb = ImportParams::new(1920, 1080, ABGR16161616F, 0, &[plane(0, 15360)]);
		assert_ne!(pq, scrgb);
	}

	#[test]
	fn import_params_detect_stride_only_change() {
		let a = ImportParams::new(1920, 1080, ABGR16161616F, 0, &[plane(0, 15360)]);
		let b = ImportParams::new(1920, 1080, ABGR16161616F, 0, &[plane(0, 16384)]);
		assert_ne!(a, b);
	}

	#[test]
	fn import_params_detect_encoder_generation_change() {
		let a = ImportParams::new(1920, 1080, ABGR2101010, 0, &[plane(0, 7680)]);
		let b = ImportParams::new(1920, 1080, ABGR2101010, 1, &[plane(0, 7680)]);
		assert_ne!(a, b);
	}

	/// Create an anonymous in-memory file. Like a DMA-BUF, each memfd has its
	/// own inode on a kernel pseudo-filesystem and its own open file description.
	fn memfd() -> OwnedFd {
		rustix::fs::memfd_create("moonshine-test", rustix::fs::MemfdFlags::empty()).expect("memfd_create failed")
	}

	#[test]
	fn identity_methods_distinguish_buffers() {
		let buffer = memfd();
		// Same buffer: shares the open file description and the inode.
		let dup = buffer.try_clone().unwrap();
		// Different buffer: its own open file description and inode.
		let other = memfd();

		// Some sandboxes block kcmp(2), e.g. Podman's default seccomp profile.
		// Test it only where the probe found it.
		let kcmp_available = KcmpProbe::get().method() == CompareMethod::Kcmp;
		if !kcmp_available {
			eprintln!(
				"kcmp(2) unavailable ({:?}); testing the inode method only",
				KcmpProbe::get()
			);
		}
		let methods = [CompareMethod::Kcmp, CompareMethod::Inode]
			.into_iter()
			.filter(|&method| method == CompareMethod::Inode || kcmp_available);

		for method in methods {
			let identity = Identity::read(method, buffer.as_fd()).unwrap();
			assert!(
				identity.matches(buffer.as_fd(), dup.as_fd()),
				"{method:?}: dup must match"
			);
			assert!(
				!identity.matches(buffer.as_fd(), other.as_fd()),
				"{method:?}: other buffer must not match"
			);
		}
	}

	#[test]
	fn dmabuf_cache_reuses_same_buffer_and_invalidates_on_generation_change() {
		let mut cache = DmaBufCache::new(KcmpProbe::get().method());
		let buf = memfd();
		let fd = buf.as_raw_fd();
		let p0 = ImportParams::new(1920, 1080, ABGR2101010, 0, &[plane(0, 7680)]);
		let p1 = ImportParams::new(1920, 1080, ABGR2101010, 1, &[plane(0, 7680)]);
		let mut creates = 0usize;

		let first = cache
			.get_or_insert_with(fd, p0, |_| {
				creates += 1;
				Ok(creates)
			})
			.unwrap();
		let second = cache
			.get_or_insert_with(fd, p0, |_| {
				creates += 1;
				Ok(creates)
			})
			.unwrap();
		assert_eq!(creates, 1);
		assert!(Arc::ptr_eq(&first, &second));

		// Encoder generation change must invalidate the cached import and retire the old entry.
		let third = cache
			.get_or_insert_with(fd, p1, |_| {
				creates += 1;
				Ok(creates)
			})
			.unwrap();
		assert_eq!(creates, 2);
		assert!(!Arc::ptr_eq(&first, &third));
		assert_eq!(cache.retired.len(), 1);
	}

	#[test]
	fn wait_points_with_slices_succeeds_after_retries() {
		let calls = AtomicUsize::new(0);
		let (outcome, _elapsed) = wait_points_with_slices(
			Duration::from_secs(1),
			Duration::from_millis(5),
			|| false,
			|_| {
				if calls.fetch_add(1, Ordering::Relaxed) < 2 {
					vk::Result::TIMEOUT
				} else {
					vk::Result::SUCCESS
				}
			},
		)
		.unwrap();
		assert_eq!(outcome, ReleaseWaitOutcome::Released);
		assert_eq!(calls.load(Ordering::Relaxed), 3);
	}

	#[test]
	fn wait_points_with_slices_preempts_on_shutdown() {
		let shutdown = AtomicBool::new(false);
		let calls = AtomicUsize::new(0);
		let (outcome, _elapsed) = wait_points_with_slices(
			Duration::from_secs(2),
			Duration::from_millis(5),
			|| shutdown.load(Ordering::Relaxed),
			|_| {
				if calls.fetch_add(1, Ordering::Relaxed) >= 1 {
					shutdown.store(true, Ordering::Relaxed);
				}
				vk::Result::TIMEOUT
			},
		)
		.unwrap();
		assert_eq!(outcome, ReleaseWaitOutcome::Shutdown);
		assert_eq!(calls.load(Ordering::Relaxed), 2);
	}

	#[test]
	fn wait_points_with_slices_bounds_timeout() {
		let (outcome, elapsed) = wait_points_with_slices(
			Duration::from_millis(20),
			Duration::from_millis(5),
			|| false,
			|slice| {
				std::thread::sleep(slice);
				vk::Result::TIMEOUT
			},
		)
		.unwrap();
		assert_eq!(outcome, ReleaseWaitOutcome::TimedOut);
		assert!(elapsed >= Duration::from_millis(15));
		assert!(elapsed < Duration::from_secs(1));
	}

	#[test]
	fn wait_points_with_slices_propagates_vulkan_errors() {
		let err = wait_points_with_slices(
			Duration::from_secs(1),
			Duration::from_millis(5),
			|| false,
			|_| vk::Result::ERROR_DEVICE_LOST,
		)
		.unwrap_err();
		assert_eq!(err, vk::Result::ERROR_DEVICE_LOST);
	}
}
