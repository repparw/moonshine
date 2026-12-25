//! Zero-copy DMA-BUF import into Vulkan images for video encoding.
//!
//! `DmaBufImporter` caches `VkImage`/`VkDeviceMemory` per DMA-BUF file descriptor,
//! avoiding per-frame `vkCreateImage` + `vkAllocateMemory` (~0.5–1.5ms on NVIDIA).
//!
//! The cache is keyed by raw fd rather than `wl_buffer` ObjectId because the
//! NVIDIA Wayland WSI creates a new `wl_buffer` wrapper each frame while the
//! underlying DMA-BUF fd is stable.
//!
//! Kernel fd recycling is caught by a two-layer check on every cache hit:
//! 1. Import parameters (format, dimensions, modifier) — catches genuine
//!    reconfigurations (e.g. PQ → scRGB HDR switch).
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
//! submitted may still be read. Each entry is also a pixelforge
//! [`SourceImage`], which knows which frames read it; dropping the entry waits
//! for them before the image is destroyed.
//!
//! The startup healthcheck reports which method is in use. It warns, but does
//! not refuse startup, when `kcmp(2)` is unavailable.

use ash::vk;
use pixelforge::{Handoff, SourceImage, VideoContext};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::io::{BorrowedFd, IntoRawFd};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, trace};

/// TTL before a cached import is evicted. 2s covers in-flight GPU work
/// (~16ms depth-2 at 120fps) while keeping VRAM under control.
const CACHE_TTL: Duration = Duration::from_secs(2);

/// Sweep for stale entries every N `import_or_reuse` calls.
const SWEEP_INTERVAL_CALLS: u32 = 60;

/// Maximum time to wait for the GPU to finish reading a submitted DMA-BUF
/// before returning control to the encoding loop. Prevents a wedged GPU from
/// hanging the pipeline thread indefinitely.
pub(crate) const RELEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-iteration poll slice for `vkWaitSemaphores` so session shutdown
/// interrupts a release wait within ~50ms.
pub(crate) const RELEASE_WAIT_POLL_SLICE: Duration = Duration::from_millis(50);

/// Per-buffer fallback wait applied **only** after `encoder.flush()` returns an
/// error on exit. `encoder.flush()` itself (PixelForge's `FreeSlots::wait_all`)
/// has no deadline. This timeout only bounds the post-failure semaphore check;
/// a timeout alone never establishes that the compositor can safely reuse a
/// buffer (unconfirmed buffers stay retained).
pub(crate) const FAILED_FLUSH_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Consecutive release timeouts before aborting the encode loop and triggering
/// session shutdown instead of pinning compositor buffers indefinitely.
pub(crate) const MAX_CONSECUTIVE_RELEASE_TIMEOUTS: usize = 3;

/// Hard limit on deferred (unreleased) compositor buffers retained in flight.
/// Once this many buffers are retained, the encode loop stops admitting work
/// while preserving ownership of all pending frames.
pub(crate) const MAX_DEFERRED_FRAMES: usize = 4;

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

/// Result of draining deferred buffers when the encode loop exits.
#[derive(Debug)]
pub(crate) enum DrainResult<F, I> {
	/// `encoder.flush()` succeeded; all deferred buffers were safely dropped.
	AllReleased,
	/// `encoder.flush()` failed, but every deferred buffer's release semaphore
	/// confirmed completion, so all buffers were safely dropped.
	FlushFailedAllConfirmed { flush_error: String },
	/// `encoder.flush()` failed and at least one deferred buffer could not be
	/// confirmed released. Those buffers are returned here so the caller does
	/// not drop them back to the compositor while the GPU may still read them.
	FlushFailedUnreleased {
		flush_error: String,
		unreleased: Vec<(F, I)>,
	},
}

/// Wait for a set of timeline points using bounded poll slices so shutdown
/// preempts the wait and a stuck GPU cannot hang forever.
fn wait_points_with_slices<F, S>(
	timeout: Duration,
	poll_slice: Duration,
	is_shutdown: S,
	mut wait_slice: F,
) -> Result<ReleaseWaitOutcome, vk::Result>
where
	F: FnMut(Duration) -> vk::Result,
	S: Fn() -> bool,
{
	let deadline = Instant::now() + timeout;
	let slice = poll_slice.max(Duration::from_millis(1));

	loop {
		if is_shutdown() {
			return Ok(ReleaseWaitOutcome::Shutdown);
		}

		let now = Instant::now();
		if now >= deadline {
			return Ok(ReleaseWaitOutcome::TimedOut);
		}

		let remaining = deadline.saturating_duration_since(now);
		match wait_slice(remaining.min(slice)) {
			vk::Result::SUCCESS => return Ok(ReleaseWaitOutcome::Released),
			vk::Result::TIMEOUT => continue,
			err => return Err(err),
		}
	}
}

/// Tracks compositor buffers whose GPU release wait did not complete inline,
/// enforces a bounded shutdown policy on repeated timeouts, and prevents
/// returning unconfirmed buffers to the compositor if `encoder.flush()` fails.
pub(crate) struct DeferredReleaseTracker<F, I> {
	deferred: Vec<(F, I)>,
	consecutive_timeouts: usize,
	max_consecutive_timeouts: usize,
	max_deferred_frames: usize,
}

impl<F, I> DeferredReleaseTracker<F, I> {
	pub(crate) fn new() -> Self {
		Self::with_limits(MAX_CONSECUTIVE_RELEASE_TIMEOUTS, MAX_DEFERRED_FRAMES)
	}

	pub(crate) fn with_limits(max_consecutive_timeouts: usize, max_deferred_frames: usize) -> Self {
		Self {
			deferred: Vec::new(),
			consecutive_timeouts: 0,
			max_consecutive_timeouts: max_consecutive_timeouts.max(1),
			max_deferred_frames: max_deferred_frames.max(1),
		}
	}

	/// Whether another frame may be admitted without exceeding
	/// `max_deferred_frames`. Once `max_deferred_frames` buffers are retained,
	/// no further work is admitted until at least one is reclaimed.
	pub(crate) fn can_admit(&self) -> bool {
		self.deferred.len() < self.max_deferred_frames
	}

	/// Non-blockingly re-check deferred buffers and drop any whose GPU read
	/// has now completed.
	pub(crate) fn reclaim_ready<P>(&mut self, mut is_released: P) -> usize
	where
		P: FnMut(&I) -> Result<bool, vk::Result>,
	{
		let before = self.deferred.len();
		self.deferred
			.retain(|(_, import)| !matches!(is_released(import), Ok(true)));
		before - self.deferred.len()
	}

	/// Record the outcome of waiting for the GPU to finish reading `frame`.
	///
	/// - On `Released`: drops `frame` immediately and resets the timeout streak.
	/// - On `Shutdown`: pins `(frame, import)` until `drain_on_exit`.
	/// - On `TimedOut`: pins `(frame, import)` and returns `Err` once
	///   consecutive timeouts reach `max_consecutive_timeouts` or retained
	///   deferred buffers reach `max_deferred_frames` (stopping admission
	///   before a `(max_deferred_frames + 1)`-th buffer can be pinned).
	/// - On `Err(vk_err)`: pins `(frame, import)` and returns `Err` to stop
	///   the encode loop immediately.
	pub(crate) fn record_release(
		&mut self,
		frame: F,
		import: I,
		outcome: Result<ReleaseWaitOutcome, vk::Result>,
	) -> Result<(), String> {
		match outcome {
			Ok(ReleaseWaitOutcome::Released) => {
				self.consecutive_timeouts = 0;
				drop(frame);
				drop(import);
				Ok(())
			},
			Ok(ReleaseWaitOutcome::Shutdown) => {
				self.deferred.push((frame, import));
				Ok(())
			},
			Ok(ReleaseWaitOutcome::TimedOut) => {
				self.deferred.push((frame, import));
				self.consecutive_timeouts += 1;
				if self.consecutive_timeouts >= self.max_consecutive_timeouts {
					return Err(format!(
						"DMA-BUF release wait timed out {} consecutive times ({} deferred buffers); stopping video pipeline",
						self.consecutive_timeouts,
						self.deferred.len()
					));
				}
				if self.deferred.len() >= self.max_deferred_frames {
					return Err(format!(
						"Deferred unreleased DMA-BUF count ({}) reached limit ({}); stopping video pipeline",
						self.deferred.len(),
						self.max_deferred_frames
					));
				}
				Ok(())
			},
			Err(err) => {
				self.deferred.push((frame, import));
				Err(format!(
					"Failed to wait for the encoder to release a frame ({err}); stopping video pipeline"
				))
			},
		}
	}

	/// Drain deferred buffers when the encode loop exits.
	///
	/// Calls `flush()` first. Note that `flush()` itself has no deadline (in
	/// production `encoder.flush()` delegates to PixelForge's
	/// `FreeSlots::wait_all`, which blocks until all slots return or an error
	/// occurs). If `flush()` succeeds, every in-flight GPU read has completed
	/// and all deferred buffers are dropped. Only after `flush()` returns `Err`
	/// does the fallback `confirm_release` check run per deferred buffer; only
	/// buffers explicitly confirmed (`Ok(true)`) are dropped, while any timed-out
	/// or unconfirmed buffers are returned in [`DrainResult::FlushFailedUnreleased`]
	/// because a timeout alone never establishes safe compositor reuse.
	pub(crate) fn drain_on_exit<Fl, E, C>(mut self, flush: Fl, mut confirm_release: C) -> DrainResult<F, I>
	where
		Fl: FnOnce() -> Result<(), E>,
		E: std::fmt::Display,
		C: FnMut(&I) -> Result<bool, vk::Result>,
	{
		match flush() {
			Ok(()) => {
				self.deferred.clear();
				DrainResult::AllReleased
			},
			Err(err) => {
				let flush_error = err.to_string();
				let mut unreleased = Vec::new();
				for (frame, import) in self.deferred.drain(..) {
					if matches!(confirm_release(&import), Ok(true)) {
						drop(frame);
						drop(import);
					} else {
						unreleased.push((frame, import));
					}
				}
				if unreleased.is_empty() {
					DrainResult::FlushFailedAllConfirmed { flush_error }
				} else {
					DrainResult::FlushFailedUnreleased {
						flush_error,
						unreleased,
					}
				}
			},
		}
	}

	#[cfg(test)]
	pub(crate) fn deferred_len(&self) -> usize {
		self.deferred.len()
	}

	#[cfg(test)]
	pub(crate) fn consecutive_timeouts(&self) -> usize {
		self.consecutive_timeouts
	}
}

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
/// means the fd number was recycled for a different buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImportParams {
	width: u32,
	height: u32,
	format: vk::Format,
	modifier: u64,
	plane_count: usize,
	/// (offset, stride) per plane.
	plane_layouts: [(u32, u32); 4],
}

impl ImportParams {
	fn new(width: u32, height: u32, format: vk::Format, planes: &[DmaBufPlane]) -> Self {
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
		}
	}
}

/// Cached Vulkan resources for a single compositor buffer slot.
pub(crate) struct CachedImport {
	/// The image as an encoder source. A DMA-BUF is written outside this
	/// device, so each frame acquires it from the foreign queue family and
	/// releases it back.
	source: SourceImage,
	image: vk::Image,
	memory: vk::DeviceMemory,
	params: ImportParams,
	/// Duplicate of the DMA-BUF fd. It keeps the buffer alive for identity checks.
	fd: OwnedFd,
	/// How a later hit checks that its fd still refers to this buffer.
	identity: Identity,
	/// TTL timestamp; `Mutex` lets a cache hit refresh it through a shared `Arc`.
	last_used: Mutex<Instant>,
	/// Own context clone so `Drop` can free resources after the importer is gone.
	context: VideoContext,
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

impl CachedImport {
	/// The imported image, to submit to the encoder.
	pub(crate) fn source(&self) -> &SourceImage {
		&self.source
	}

	/// The imported image, for work of our own while no frame reads it.
	pub(crate) fn image(&self) -> (vk::Image, vk::Format, (u32, u32)) {
		let ImportParams {
			width, height, format, ..
		} = self.params;
		(self.image, format, (width, height))
	}

	/// Wait (bounded and shutdown-preemptable) for every submitted frame reading
	/// this image to finish.
	pub(crate) fn wait_released(&self, is_shutdown: impl Fn() -> bool) -> Result<ReleaseWaitOutcome, vk::Result> {
		self.wait_released_with_timeout(RELEASE_WAIT_TIMEOUT, is_shutdown)
	}

	/// Wait with an explicit timeout for every submitted frame reading this
	/// image to finish.
	pub(crate) fn wait_released_with_timeout(
		&self,
		timeout: Duration,
		is_shutdown: impl Fn() -> bool,
	) -> Result<ReleaseWaitOutcome, vk::Result> {
		let points = self.source.released();
		if points.is_empty() {
			return Ok(ReleaseWaitOutcome::Released);
		}

		let semaphores: Vec<vk::Semaphore> = points.iter().map(|p| p.semaphore).collect();
		let values: Vec<u64> = points.iter().map(|p| p.value).collect();
		let wait_info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
		let device = self.context.device();

		wait_points_with_slices(timeout, RELEASE_WAIT_POLL_SLICE, is_shutdown, |slice| {
			let timeout_ns = u64::try_from(slice.as_nanos()).unwrap_or(u64::MAX);
			// SAFETY: `semaphores` and `values` live for the duration of the call and belong to `device`.
			match unsafe { device.wait_semaphores(&wait_info, timeout_ns) } {
				Ok(()) => vk::Result::SUCCESS,
				Err(err) => err,
			}
		})
	}

	/// Non-blocking poll checking whether all GPU reads of this image have
	/// finished (`timeout = 0`).
	pub(crate) fn try_poll_released(&self) -> Result<bool, vk::Result> {
		let points = self.source.released();
		if points.is_empty() {
			return Ok(true);
		}

		let semaphores: Vec<vk::Semaphore> = points.iter().map(|p| p.semaphore).collect();
		let values: Vec<u64> = points.iter().map(|p| p.value).collect();
		let wait_info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
		let device = self.context.device();

		// SAFETY: `semaphores` and `values` live for the duration of the call and belong to `device`.
		match unsafe { device.wait_semaphores(&wait_info, 0) } {
			Ok(()) => Ok(true),
			Err(vk::Result::TIMEOUT) => Ok(false),
			Err(err) => Err(err),
		}
	}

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

impl Drop for CachedImport {
	fn drop(&mut self) {
		// A frame submitted from it may still be reading it.
		let _ = self.source.wait_released();
		// SAFETY: runs when the last `Arc` drops, and the frames that read the
		// image are done with it, so nothing references the image.
		unsafe {
			let device = self.context.device();
			device.destroy_image(self.image, None);
			device.free_memory(self.memory, None);
		}
	}
}

/// Imports DMA-BUF fds into Vulkan images with a per-fd cache and TTL eviction.
///
/// Layout transitions and queue family transfers are done by the encoder, in
/// the submission that reads the image, so a first-time import costs no
/// separate GPU submission.
pub(crate) struct DmaBufImporter {
	context: VideoContext,
	external_memory_fd: ash::khr::external_memory_fd::Device,
	/// Buffer identity method, chosen once by [`KcmpProbe`].
	method: CompareMethod,
	/// Per-fd cache; `is_same_buffer` catches recycled fds. `Arc`s are shared
	/// with consumers that keep the image alive while caching a view of it.
	cache: HashMap<RawFd, Arc<CachedImport>>,
	/// Stale imports awaiting TTL expiry before the importer drops its `Arc`.
	retired: Vec<Arc<CachedImport>>,
	/// Calls since the last stale-entry sweep.
	calls_since_sweep: u32,
}

impl DmaBufImporter {
	/// Create a new DMA-BUF importer.
	pub fn new(context: VideoContext) -> Result<Self, String> {
		let external_memory_fd = ash::khr::external_memory_fd::Device::load(context.instance(), context.device());
		let method = KcmpProbe::get().method();
		debug!("DMA-BUF import cache identity method: {method:?}");

		Ok(Self {
			context,
			external_memory_fd,
			method,
			cache: HashMap::new(),
			retired: Vec::new(),
			calls_since_sweep: 0,
		})
	}

	/// Import a DMA-BUF, reusing a cached import on hit. The `Arc` pins the
	/// image to the caller.
	pub fn import_or_reuse(
		&mut self,
		fd: RawFd,
		width: u32,
		height: u32,
		format: vk::Format,
		planes: &[DmaBufPlane],
	) -> Result<Arc<CachedImport>, String> {
		self.calls_since_sweep += 1;
		if self.calls_since_sweep >= SWEEP_INTERVAL_CALLS {
			self.calls_since_sweep = 0;
			self.evict_stale();
		}

		let params = ImportParams::new(width, height, format, planes);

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
				"fd {fd} now refers to a different buffer (params {:?} -> {:?}); retiring stale import",
				stale.params, params
			);
			stale.touch(now);
			self.retired.push(stale);
		}

		debug!(
			"First import for fd {fd}: {}x{}, format={:?}, stride={}, modifier={:#x}",
			width, height, format, planes[0].stride, planes[0].modifier
		);

		// Keep a dup so the buffer stays alive for identity checks.
		let owned_fd = borrowed_fd
			.try_clone_to_owned()
			.map_err(|e| format!("Failed to duplicate DMA-BUF FD for the import cache: {e}"))?;
		let identity = Identity::read(self.method, owned_fd.as_fd())
			.map_err(|e| format!("Failed to read DMA-BUF identity for the import cache: {e}"))?;

		let (image, memory) = self.import_internal(width, height, format, planes)?;
		let source = match SourceImage::new(&self.context, image, Handoff::External) {
			Ok(source) => source,
			Err(e) => {
				// SAFETY: the image was just made and nothing uses it yet.
				unsafe {
					self.context.device().destroy_image(image, None);
					self.context.device().free_memory(memory, None);
				}
				return Err(format!("Failed to register DMA-BUF import as an encoder source: {e}"));
			},
		};

		let cached = Arc::new(CachedImport {
			source,
			image,
			memory,
			params,
			fd: owned_fd,
			identity,
			last_used: Mutex::new(now),
			context: self.context.clone(),
		});
		self.cache.insert(fd, Arc::clone(&cached));
		Ok(cached)
	}

	/// Move TTL-expired entries to `retired` for one more `CACHE_TTL` before
	/// releasing the importer's `Arc` (consumers may still pin the image).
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

	/// Raw Vulkan DMA-BUF import. Returns `(VkImage, VkDeviceMemory)` in `UNDEFINED` layout.
	fn import_internal(
		&self,
		width: u32,
		height: u32,
		format: vk::Format,
		planes: &[DmaBufPlane],
	) -> Result<(vk::Image, vk::DeviceMemory), String> {
		if planes.is_empty() {
			return Err("At least one DMA-BUF plane is required".to_string());
		}

		let device = self.context.device();

		// Build DRM format modifier plane layouts for all planes.
		// AMD modifiers (e.g. tiled/DCC) may require multiple planes;
		// the layout count must match the modifier's expected plane count.
		let plane_layouts: Vec<vk::SubresourceLayout> = planes
			.iter()
			.map(|p| {
				vk::SubresourceLayout::default()
					.offset(p.offset as u64)
					.row_pitch(p.stride as u64)
			})
			.collect();

		let modifier = planes[0].modifier;
		let mut drm_format_modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
			.drm_format_modifier(modifier)
			.plane_layouts(&plane_layouts);

		let mut external_memory_info =
			vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
		external_memory_info.p_next =
			&mut drm_format_modifier_info as *mut vk::ImageDrmFormatModifierExplicitCreateInfoEXT as *mut _;

		let mut image_create_info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(format)
			.extent(vk::Extent3D {
				width,
				height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
			.usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED);
		image_create_info.p_next = &mut external_memory_info as *mut vk::ExternalMemoryImageCreateInfo as *mut _;

		let image = unsafe { device.create_image(&image_create_info, None) }
			.map_err(|e| format!("DMA-BUF image creation: {e}"))?;

		// Memory requirements.
		let mem_requirements = unsafe { device.get_image_memory_requirements(image) };

		// FD memory properties.
		let mut memory_fd_properties = vk::MemoryFdPropertiesKHR::default();
		unsafe {
			self.external_memory_fd.get_memory_fd_properties(
				vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
				planes[0].fd,
				&mut memory_fd_properties,
			)
		}
		.map_err(|e| format!("Failed to get memory FD properties: {e}"))?;

		// Duplicate the FD — vkAllocateMemory consumes it.
		let fd = unsafe { BorrowedFd::borrow_raw(planes[0].fd) }
			.try_clone_to_owned()
			.map_err(|e| format!("Failed to duplicate DMA-BUF FD: {e}"))?
			.into_raw_fd();

		let mut import_memory_fd_info = vk::ImportMemoryFdInfoKHR::default()
			.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
			.fd(fd);

		let memory_type_bits = mem_requirements.memory_type_bits & memory_fd_properties.memory_type_bits;

		debug!(
			"Memory allocation: size={}, image_type_bits={:#x}, fd_type_bits={:#x}, combined={:#x}",
			mem_requirements.size,
			mem_requirements.memory_type_bits,
			memory_fd_properties.memory_type_bits,
			memory_type_bits
		);

		let memory_type_index = self
			.context
			.find_memory_type(memory_type_bits, vk::MemoryPropertyFlags::empty())
			.ok_or_else(|| "No suitable memory type for DMA-BUF import".to_string())?;

		// Dedicated allocation (required by many drivers for external memory).
		let mut dedicated_alloc_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
		import_memory_fd_info.p_next = &mut dedicated_alloc_info as *mut vk::MemoryDedicatedAllocateInfo as *mut _;

		let mut alloc_info = vk::MemoryAllocateInfo::default()
			.allocation_size(mem_requirements.size)
			.memory_type_index(memory_type_index);
		alloc_info.p_next = &mut import_memory_fd_info as *mut vk::ImportMemoryFdInfoKHR as *mut _;

		let memory = unsafe { device.allocate_memory(&alloc_info, None) }.map_err(|e| {
			unsafe { device.destroy_image(image, None) };
			format!("DMA-BUF memory import: {e}")
		})?;

		if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
			unsafe {
				device.free_memory(memory, None);
				device.destroy_image(image, None);
			}
			return Err(format!("DMA-BUF memory bind: {e}"));
		}

		Ok((image, memory))
	}
}

impl Drop for DmaBufImporter {
	fn drop(&mut self) {
		// Releases only the importer's refs; `CachedImport::drop` frees the rest.
		self.cache.clear();
		self.retired.clear();
	}
}

#[cfg(test)]
mod tests {
	use super::{
		CompareMethod, DeferredReleaseTracker, DmaBufPlane, DrainResult, Identity, ImportParams, KcmpProbe,
		ReleaseWaitOutcome, wait_points_with_slices,
	};
	use ash::vk;
	use std::os::fd::{AsFd, OwnedFd};
	use std::sync::Arc;
	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
	use std::time::Duration;

	/// Test buffer whose `Drop` flips an atomic flag so ownership tests verify
	/// the exact point at which a compositor buffer is returned.
	#[derive(Debug)]
	struct TrackedBuffer {
		dropped: Arc<AtomicBool>,
	}

	impl TrackedBuffer {
		fn new() -> (Self, Arc<AtomicBool>) {
			let dropped = Arc::new(AtomicBool::new(false));
			(
				Self {
					dropped: Arc::clone(&dropped),
				},
				dropped,
			)
		}
	}

	impl Drop for TrackedBuffer {
		fn drop(&mut self) {
			self.dropped.store(true, Ordering::SeqCst);
		}
	}

	fn plane(offset: u32, stride: u32) -> DmaBufPlane {
		DmaBufPlane {
			fd: 42,
			offset,
			stride,
			modifier: 0xdead,
		}
	}

	#[test]
	fn import_params_detect_recycled_fd_after_format_switch() {
		// PQ → scRGB: format and stride differ, so the fd is a cache miss despite same fd number.
		let pq = ImportParams::new(1920, 1080, vk::Format::A2B10G10R10_UNORM_PACK32, &[plane(0, 7680)]);
		let scrgb = ImportParams::new(1920, 1080, vk::Format::R16G16B16A16_SFLOAT, &[plane(0, 15360)]);
		assert_ne!(pq, scrgb);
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
	fn wait_points_with_slices_succeeds_after_retries() {
		let calls = AtomicUsize::new(0);
		let outcome = wait_points_with_slices(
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
		let outcome = wait_points_with_slices(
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
		let started = std::time::Instant::now();
		let outcome = wait_points_with_slices(
			Duration::from_millis(20),
			Duration::from_millis(5),
			|| false,
			|slice| {
				std::thread::sleep(slice);
				vk::Result::TIMEOUT
			},
		)
		.unwrap();
		let elapsed = started.elapsed();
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

	#[test]
	fn delayed_release_and_failed_flush_preserves_buffer_ownership() {
		let mut tracker = DeferredReleaseTracker::with_limits(3, 4);

		// Buffer 1: delayed release that still has NOT signaled when flush fails.
		let (buf_still_busy, busy_dropped) = TrackedBuffer::new();
		let busy_released = Arc::new(AtomicBool::new(false));
		tracker
			.record_release(
				buf_still_busy,
				Arc::clone(&busy_released),
				Ok(ReleaseWaitOutcome::TimedOut),
			)
			.unwrap();
		assert!(
			!busy_dropped.load(Ordering::SeqCst),
			"timed-out buffer must stay pinned"
		);

		// Buffer 2: delayed release that signals before the failed-flush fallback check.
		let (buf_late_done, late_done_dropped) = TrackedBuffer::new();
		let late_done_released = Arc::new(AtomicBool::new(false));
		tracker
			.record_release(
				buf_late_done,
				Arc::clone(&late_done_released),
				Ok(ReleaseWaitOutcome::TimedOut),
			)
			.unwrap();
		assert!(!late_done_dropped.load(Ordering::SeqCst));

		// Simulate GPU finishing buffer 2 before exit drain, while buffer 1 remains busy.
		late_done_released.store(true, Ordering::SeqCst);

		let drain = tracker.drain_on_exit(
			|| Err::<(), &str>("simulated encoder flush failure"),
			|released_flag| Ok(released_flag.load(Ordering::SeqCst)),
		);

		match drain {
			DrainResult::FlushFailedUnreleased {
				flush_error,
				unreleased,
			} => {
				assert!(flush_error.contains("simulated encoder flush failure"));
				assert_eq!(unreleased.len(), 1);
				assert!(
					late_done_dropped.load(Ordering::SeqCst),
					"buffer whose release was confirmed must be returned"
				);
				assert!(
					!busy_dropped.load(Ordering::SeqCst),
					"buffer whose GPU release was NOT confirmed after failed flush must not be dropped"
				);
				// Explicitly release in test after verifying ownership was preserved.
				drop(unreleased);
			},
			other => panic!("expected FlushFailedUnreleased, got {other:?}"),
		}
	}

	#[test]
	fn delayed_release_drops_buffers_after_successful_flush() {
		let mut tracker = DeferredReleaseTracker::with_limits(3, 4);
		let (buf, dropped) = TrackedBuffer::new();
		tracker
			.record_release(buf, (), Ok(ReleaseWaitOutcome::TimedOut))
			.unwrap();
		assert!(!dropped.load(Ordering::SeqCst));

		let drain = tracker.drain_on_exit(|| Ok::<(), &str>(()), |_| Ok(false));
		assert!(matches!(drain, DrainResult::AllReleased));
		assert!(
			dropped.load(Ordering::SeqCst),
			"successful flush establishes GPU completion so deferred buffer can be returned"
		);
	}

	#[test]
	fn repeated_release_timeouts_hit_bound_and_trigger_shutdown() {
		let mut tracker = DeferredReleaseTracker::with_limits(3, 4);
		let mut flags = Vec::new();

		for i in 0..2 {
			let (buf, dropped) = TrackedBuffer::new();
			flags.push(dropped);
			assert!(
				tracker.record_release(buf, i, Ok(ReleaseWaitOutcome::TimedOut)).is_ok(),
				"timeout {} should stay within bound",
				i + 1
			);
		}
		assert_eq!(tracker.deferred_len(), 2);
		assert_eq!(tracker.consecutive_timeouts(), 2);

		// 3rd consecutive timeout hits the bound and returns Err to stop the loop.
		let (buf3, dropped3) = TrackedBuffer::new();
		flags.push(dropped3);
		let err = tracker
			.record_release(buf3, 2, Ok(ReleaseWaitOutcome::TimedOut))
			.unwrap_err();
		assert!(err.contains("3 consecutive times"));
		assert_eq!(tracker.deferred_len(), 3);
		assert!(
			flags.iter().all(|f| !f.load(Ordering::SeqCst)),
			"all timed-out buffers must remain pinned until exit drain confirms release"
		);
	}

	#[test]
	fn transient_timeout_reclaims_buffer_when_release_signals_later() {
		let mut tracker = DeferredReleaseTracker::with_limits(3, 4);
		let (buf1, dropped1) = TrackedBuffer::new();
		let signaled1 = Arc::new(AtomicBool::new(false));

		tracker
			.record_release(buf1, Arc::clone(&signaled1), Ok(ReleaseWaitOutcome::TimedOut))
			.unwrap();
		assert!(!dropped1.load(Ordering::SeqCst));
		assert_eq!(tracker.reclaim_ready(|flag| Ok(flag.load(Ordering::SeqCst))), 0);
		assert!(!dropped1.load(Ordering::SeqCst));

		// GPU signals release before the next frame.
		signaled1.store(true, Ordering::SeqCst);
		assert_eq!(tracker.reclaim_ready(|flag| Ok(flag.load(Ordering::SeqCst))), 1);
		assert!(dropped1.load(Ordering::SeqCst));
		assert_eq!(tracker.deferred_len(), 0);

		// Next frame releases inline, resetting consecutive_timeouts.
		let (buf2, dropped2) = TrackedBuffer::new();
		tracker
			.record_release(buf2, Arc::new(AtomicBool::new(true)), Ok(ReleaseWaitOutcome::Released))
			.unwrap();
		assert!(dropped2.load(Ordering::SeqCst));
		assert_eq!(tracker.consecutive_timeouts(), 0);
	}

	#[test]
	fn interleaved_timeouts_and_releases_stop_at_four_deferred_buffers() {
		let mut tracker = DeferredReleaseTracker::with_limits(3, 4);
		let mut pending_flags = Vec::new();

		// Interleave TimedOut and Released without any successful reclaims.
		// Consecutive timeouts reset on each Released, so the first 3 TimedOut
		// frames stay below both bounds while accumulating 3 deferred buffers.
		for i in 0..3 {
			assert!(tracker.can_admit(), "should admit work while below 4 deferred buffers");
			assert_eq!(tracker.reclaim_ready(|_| Ok(false)), 0);

			let (timed_out_buf, timed_out_dropped) = TrackedBuffer::new();
			pending_flags.push(timed_out_dropped);
			assert!(
				tracker
					.record_release(timed_out_buf, i, Ok(ReleaseWaitOutcome::TimedOut))
					.is_ok(),
				"deferred buffer {} should stay below the hard limit of 4",
				i + 1
			);
			assert_eq!(tracker.deferred_len(), i + 1);
			assert!(tracker.can_admit());

			let (released_buf, released_dropped) = TrackedBuffer::new();
			assert!(
				tracker
					.record_release(released_buf, 100 + i, Ok(ReleaseWaitOutcome::Released))
					.is_ok()
			);
			assert!(released_dropped.load(Ordering::SeqCst));
			assert_eq!(tracker.consecutive_timeouts(), 0);
			assert_eq!(tracker.deferred_len(), i + 1);
		}

		// Retaining the 4th deferred buffer must trigger the hard-limit error
		// immediately and stop admitting further work rather than pinning a 5th.
		assert!(tracker.can_admit());
		let (buf4, dropped4) = TrackedBuffer::new();
		pending_flags.push(dropped4);
		let err = tracker
			.record_release(buf4, 3, Ok(ReleaseWaitOutcome::TimedOut))
			.unwrap_err();
		assert!(err.contains("reached limit (4)"), "unexpected error: {err}");
		assert_eq!(tracker.deferred_len(), 4);
		assert!(
			!tracker.can_admit(),
			"must stop admitting work once the 4th deferred buffer is retained"
		);
		assert!(
			pending_flags.iter().all(|f| !f.load(Ordering::SeqCst)),
			"all 4 pending frames must retain ownership until GPU release is confirmed"
		);

		// On a failed flush where release cannot be confirmed, ownership of all
		// 4 pending frames is still preserved.
		match tracker.drain_on_exit(|| Err::<(), &str>("simulated flush failure"), |_| Ok(false)) {
			DrainResult::FlushFailedUnreleased { unreleased, .. } => {
				assert_eq!(unreleased.len(), 4);
				assert!(pending_flags.iter().all(|f| !f.load(Ordering::SeqCst)));
				drop(unreleased);
			},
			other => panic!("expected FlushFailedUnreleased with 4 buffers, got {other:?}"),
		}
	}
}
