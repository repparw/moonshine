//! Zero-copy DMA-BUF import into Vulkan images for video encoding.
//!
//! `DmaBufImporter` caches `pixelforge::DmaBufImage` handles per DMA-BUF file
//! descriptor, avoiding per-frame `Encoder::import` (`vkCreateImage` +
//! `vkAllocateMemory`) overhead.
//!
//! The cache is keyed by raw fd rather than `wl_buffer` ObjectId because the
//! NVIDIA Wayland WSI creates a new `wl_buffer` wrapper each frame while the
//! underlying DMA-BUF fd is stable.
//!
//! Kernel fd recycling is caught by a two-layer check on every cache hit:
//! 1. Import parameters (format, dimensions, modifier, plane layouts, and
//!    encoder generation) — catches genuine reconfigurations (e.g. PQ → scRGB
//!    HDR switch or conversion changes).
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
//! The inode method has one limitation. The kernel numbers these inodes with a
//! 32-bit counter (`get_next_ino`), shared with pipes, sockets and other
//! pseudo-files. After about 4 billion new inodes the counter wraps, and a new
//! buffer could get the inode number of a live entry. By accident, the risk is
//! negligible: an entry expires after `CACHE_TTL` (2 seconds), and a hit also
//! needs matching import parameters.
//!
//! A local process can force a collision on purpose. It can advance the
//! counter by creating pipes, then send a new buffer at the same fd number. The
//! result is only a stale frame from a buffer the session already provided.
//! The old buffer stays alive and the import parameters match, so memory
//! safety and confidentiality are not affected. `kcmp(2)` cannot be fooled
//! this way, which is why it is preferred.
//!
//! Entries are refcounted: the encoding loop holds an `Arc` while a frame it
//! submitted may still be read. Each entry holds a pixelforge [`DmaBufImage`],
//! which tracks which frames read it and waits for them on drop before
//! destroying the Vulkan image and memory.
//!
//! The startup healthcheck reports which method is in use. It warns, but does
//! not refuse startup, when `kcmp(2)` is unavailable.

use ash::vk;
use pixelforge::{DmaBuf, DmaBufImage, DmaBufPlane as PixelforgeDmaBufPlane, Encoder, VideoContext};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::io::BorrowedFd;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, trace};

/// TTL before a cached import is evicted. 2s covers in-flight GPU work
/// (~16ms depth-2 at 120fps) while keeping VRAM under control.
const CACHE_TTL: Duration = Duration::from_secs(2);

/// Sweep for stale entries every N `import_or_reuse` calls.
const SWEEP_INTERVAL_CALLS: u32 = 60;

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
/// reconfigured to a new source/conversion generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImportParams {
	width: u32,
	height: u32,
	format: vk::Format,
	modifier: u64,
	plane_count: usize,
	/// (offset, stride) per plane.
	plane_layouts: [(u32, u32); 4],
	/// Monotonic generation incremented when `Encoder::reconfigure` changes
	/// the encoder's source or conversion.
	encoder_generation: u64,
}

impl ImportParams {
	fn new(width: u32, height: u32, format: vk::Format, planes: &[DmaBufPlane], encoder_generation: u64) -> Self {
		let mut plane_layouts = [(0, 0); 4];
		for (i, p) in planes.iter().take(4).enumerate() {
			plane_layouts[i] = (p.offset, p.stride);
		}
		Self {
			width,
			height,
			format,
			modifier: planes.first().map_or(0, |p| p.modifier),
			plane_count: planes.len().min(4),
			plane_layouts,
			encoder_generation,
		}
	}
}

/// Cached entry in [`DmaBufCache`].
struct CacheEntry<T> {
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
		*self.last_used.lock().expect("CachedImport last_used mutex poisoned") = now;
	}

	/// Current TTL timestamp.
	fn last_used(&self) -> Instant {
		*self.last_used.lock().expect("CachedImport last_used mutex poisoned")
	}
}

/// Cached `pixelforge::DmaBufImage` and release waiter for a single compositor buffer slot.
pub(crate) struct CachedImport {
	image: DmaBufImage,
	timeline: ash::khr::timeline_semaphore::Device,
}

impl CachedImport {
	/// The imported DMA-BUF image, to submit to the encoder via `Frame::external`.
	pub(crate) fn image(&self) -> &DmaBufImage {
		&self.image
	}

	/// Wait on the CPU until every encoder submission that read this DMA-BUF
	/// has finished reading it.
	pub(crate) fn wait_released(&self) -> Result<(), String> {
		let points = self.image.released();
		if points.is_empty() {
			return Ok(());
		}
		let semaphores: Vec<vk::Semaphore> = points.iter().map(|p| p.semaphore).collect();
		let values: Vec<u64> = points.iter().map(|p| p.value).collect();
		let info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
		// SAFETY: semaphores belong to the same Vulkan device as `self.timeline`
		// and stay valid for the lifetime of `VideoContext` held by `self.image`.
		unsafe { self.timeline.wait_semaphores(&info, u64::MAX) }.map_err(|e| format!("vkWaitSemaphores failed: {e}"))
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

/// Per-fd cache with `kcmp(2)`/`fstat(2)` fd-recycling detection, parameter
/// matching, and two-stage TTL eviction.
struct DmaBufCache<T> {
	/// Buffer identity method, chosen once by [`KcmpProbe`].
	method: CompareMethod,
	/// Per-fd cache; `is_same_buffer` catches recycled fds.
	cache: HashMap<RawFd, Arc<CacheEntry<Arc<T>>>>,
	/// Stale imports awaiting TTL expiry before the cache drops its `Arc`.
	retired: Vec<Arc<CacheEntry<Arc<T>>>>,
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

	/// Look up `fd` with `params` and buffer identity; on miss, invoke `import`
	/// with a freshly duplicated `OwnedFd` and cache the result.
	fn get_or_import(
		&mut self,
		fd: RawFd,
		params: ImportParams,
		import: impl FnOnce(OwnedFd) -> Result<T, String>,
	) -> Result<Arc<T>, String> {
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
			return Ok(Arc::clone(&cached.value));
		}

		// Miss: retire the stale entry for TTL-deferred release.
		if let Some(stale) = self.cache.remove(&fd) {
			debug!(
				"fd {fd} now refers to a different buffer or generation (params {:?} -> {:?}); retiring stale import",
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

		// Provide a separate dup to the importer (`pixelforge::DmaBuf` takes ownership).
		let import_fd = borrowed_fd
			.try_clone_to_owned()
			.map_err(|e| format!("Failed to duplicate DMA-BUF FD for encoder import: {e}"))?;

		let value = Arc::new(import(import_fd)?);
		let entry = Arc::new(CacheEntry {
			value: Arc::clone(&value),
			params,
			fd: owned_fd,
			identity,
			last_used: Mutex::new(now),
		});
		self.cache.insert(fd, entry);
		Ok(value)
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
				"DmaBufImporter: retired {moved} stale cache entries, dropped {dropped} from retired, {} live",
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

/// Imports DMA-BUF fds into `pixelforge::DmaBufImage` handles via `Encoder::import`
/// with a per-fd cache, fd-recycling safety checks, and TTL eviction.
pub(crate) struct DmaBufImporter {
	timeline: ash::khr::timeline_semaphore::Device,
	cache: DmaBufCache<CachedImport>,
}

impl DmaBufImporter {
	/// Create a new DMA-BUF importer.
	pub fn new(context: VideoContext) -> Result<Self, String> {
		let timeline = ash::khr::timeline_semaphore::Device::load(context.instance(), context.device());
		let method = KcmpProbe::get().method();
		debug!("DMA-BUF import cache identity method: {method:?}");

		Ok(Self {
			timeline,
			cache: DmaBufCache::new(method),
		})
	}

	/// Import a DMA-BUF into `encoder`, reusing a cached `DmaBufImage` on hit.
	/// The `Arc` pins the imported image to the caller.
	#[allow(clippy::too_many_arguments)]
	pub fn import_or_reuse(
		&mut self,
		encoder: &Encoder,
		encoder_generation: u64,
		fd: RawFd,
		width: u32,
		height: u32,
		drm_format: u32,
		vk_format: vk::Format,
		planes: &[DmaBufPlane],
	) -> Result<Arc<CachedImport>, String> {
		if planes.is_empty() {
			return Err("At least one DMA-BUF plane is required".to_string());
		}

		let params = ImportParams::new(width, height, vk_format, planes, encoder_generation);
		let timeline = self.timeline.clone();
		let modifier = planes[0].modifier;
		let stride0 = planes[0].stride;

		self.cache.get_or_import(fd, params, |import_fd| {
			let dmabuf = DmaBuf {
				fd: import_fd,
				width,
				height,
				format: drm_format,
				modifier,
				planes: planes
					.iter()
					.map(|p| PixelforgeDmaBufPlane {
						offset: u64::from(p.offset),
						stride: u64::from(p.stride),
					})
					.collect(),
			};

			let image = encoder
				.import(&dmabuf)
				.map_err(|e| format!("Failed to import DMA-BUF into encoder: {e}"))?;

			debug!(
				"First import for fd {fd}: {width}x{height}, drm_format={drm_format:#x}, format={vk_format:?}, \
				 stride={stride0}, modifier={modifier:#x}, zero_copy={}",
				image.is_zero_copy()
			);

			Ok(CachedImport { image, timeline })
		})
	}
}

#[cfg(test)]
mod tests {
	use super::{CompareMethod, DmaBufCache, DmaBufPlane, Identity, ImportParams, KcmpProbe};
	use ash::vk;
	use std::os::fd::{AsFd, AsRawFd, OwnedFd};
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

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
		let a = ImportParams::new(1920, 1080, vk::Format::A2B10G10R10_UNORM_PACK32, &[plane(0, 7680)], 0);
		let b = ImportParams::new(1920, 1080, vk::Format::A2B10G10R10_UNORM_PACK32, &[plane(0, 7680)], 0);
		assert_eq!(a, b);
	}

	#[test]
	fn import_params_detect_recycled_fd_after_format_switch() {
		// PQ → scRGB: format and stride differ, so the fd is a cache miss despite same fd number.
		let pq = ImportParams::new(1920, 1080, vk::Format::A2B10G10R10_UNORM_PACK32, &[plane(0, 7680)], 0);
		let scrgb = ImportParams::new(1920, 1080, vk::Format::R16G16B16A16_SFLOAT, &[plane(0, 15360)], 0);
		assert_ne!(pq, scrgb);
	}

	#[test]
	fn import_params_detect_stride_only_change() {
		let a = ImportParams::new(1920, 1080, vk::Format::R16G16B16A16_SFLOAT, &[plane(0, 15360)], 0);
		let b = ImportParams::new(1920, 1080, vk::Format::R16G16B16A16_SFLOAT, &[plane(0, 16384)], 0);
		assert_ne!(a, b);
	}

	#[test]
	fn import_params_detect_encoder_generation_change() {
		let a = ImportParams::new(1920, 1080, vk::Format::B8G8R8A8_UNORM, &[plane(0, 7680)], 0);
		let b = ImportParams::new(1920, 1080, vk::Format::B8G8R8A8_UNORM, &[plane(0, 7680)], 1);
		assert_ne!(a, b);
	}

	/// Create an anonymous in-memory file. Like a DMA-BUF, each memfd has its
	/// own inode on a kernel pseudo-filesystem and its own open file description.
	fn memfd() -> OwnedFd {
		rustix::fs::memfd_create("moonshine-test", rustix::fs::MemfdFlags::empty()).expect("memfd_create failed")
	}

	fn available_methods() -> Vec<CompareMethod> {
		// Some sandboxes block kcmp(2), e.g. Podman's default seccomp profile.
		// Test it only where the probe found it.
		let kcmp_available = KcmpProbe::get().method() == CompareMethod::Kcmp;
		if !kcmp_available {
			eprintln!(
				"kcmp(2) unavailable ({:?}); testing the inode method only",
				KcmpProbe::get()
			);
		}
		[CompareMethod::Kcmp, CompareMethod::Inode]
			.into_iter()
			.filter(|&method| method == CompareMethod::Inode || kcmp_available)
			.collect()
	}

	#[test]
	fn identity_methods_distinguish_buffers() {
		let buffer = memfd();
		// Same buffer: shares the open file description and the inode.
		let dup = buffer.try_clone().unwrap();
		// Different buffer: its own open file description and inode.
		let other = memfd();

		for method in available_methods() {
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
	fn cache_detects_recycled_fd_with_matching_parameters() {
		for method in available_methods() {
			let mut cache: DmaBufCache<usize> = DmaBufCache::new(method);
			let imports = AtomicUsize::new(0);
			let params = ImportParams::new(3840, 2160, vk::Format::A2B10G10R10_UNORM_PACK32, &[plane(0, 15360)], 0);

			let mut slot_fd = memfd();
			let raw_fd = slot_fd.as_raw_fd();

			// First import populates cache.
			let first = cache
				.get_or_import(raw_fd, params, |_fd| Ok(imports.fetch_add(1, Ordering::Relaxed) + 1))
				.unwrap();
			assert_eq!(*first, 1);

			// Second call with the same buffer and identical params is a cache hit.
			let hit = cache
				.get_or_import(raw_fd, params, |_fd| Ok(imports.fetch_add(1, Ordering::Relaxed) + 1))
				.unwrap();
			assert!(Arc::ptr_eq(&first, &hit), "{method:?}: expected cache hit");
			assert_eq!(imports.load(Ordering::Relaxed), 1);

			// Recycle the exact same raw fd number to point at a brand-new buffer
			// with identical ImportParams via dup2.
			let replacement = memfd();
			rustix::io::dup2(&replacement, &mut slot_fd).expect("dup2 failed");
			assert_eq!(slot_fd.as_raw_fd(), raw_fd);

			let second = cache
				.get_or_import(raw_fd, params, |_fd| Ok(imports.fetch_add(1, Ordering::Relaxed) + 1))
				.unwrap();
			assert_eq!(
				*second, 2,
				"{method:?}: recycled fd with matching params must trigger re-import"
			);
			assert!(!Arc::ptr_eq(&first, &second));
			assert_eq!(imports.load(Ordering::Relaxed), 2);
		}
	}

	#[test]
	fn cache_reimports_after_encoder_generation_change() {
		for method in available_methods() {
			let mut cache: DmaBufCache<usize> = DmaBufCache::new(method);
			let imports = AtomicUsize::new(0);
			let fd = memfd();
			let raw_fd = fd.as_raw_fd();

			let gen0 = ImportParams::new(1920, 1080, vk::Format::B8G8R8A8_UNORM, &[plane(0, 7680)], 0);
			let gen1 = ImportParams::new(1920, 1080, vk::Format::B8G8R8A8_UNORM, &[plane(0, 7680)], 1);

			let first = cache
				.get_or_import(raw_fd, gen0, |_fd| Ok(imports.fetch_add(1, Ordering::Relaxed) + 1))
				.unwrap();
			let second = cache
				.get_or_import(raw_fd, gen1, |_fd| Ok(imports.fetch_add(1, Ordering::Relaxed) + 1))
				.unwrap();

			assert_eq!(*first, 1);
			assert_eq!(*second, 2);
			assert!(!Arc::ptr_eq(&first, &second));
		}
	}
}
