use quinn_udp::{Transmit, UdpSockRef, UdpSocketState};
use tokio::net::UdpSocket;

use super::shard_batch::ShardBatch;

/// Maximum payload of one UDP datagram (65535 minus IPv4/UDP headers).
/// A GSO batch is still one datagram: the kernel rejects anything larger
/// with EMSGSIZE before segmenting. IPv6 allows 20 more bytes; the IPv4
/// value is safe for both.
const MAX_UDP_PAYLOAD: usize = 65507;

/// Number of shards per GSO send: the kernel's segment-count cap or the
/// datagram-size cap, whichever binds first. Never zero, even for a shard
/// larger than a datagram (such a chunk fails at send time and falls back
/// to per-shard sends, which fail visibly instead of silently).
fn gso_segments_per_send(max_gso_segments: usize, shard_size: usize) -> usize {
	max_gso_segments
		.min(MAX_UDP_PAYLOAD.checked_div(shard_size).unwrap_or(0))
		.max(1)
}

/// The usable size of a send buffer whose `SO_SNDBUF` reads as `reported`:
/// the kernel reports double, keeping the other half for bookkeeping.
fn usable_send_buffer(reported: usize) -> usize {
	reported / 2
}

/// Readiness-aware raw-I/O primitives shared by `UdpSocket` in production and
/// `UnixDatagram` in deterministic backpressure tests.
trait WritableSocket {
	async fn writable(&self) -> std::io::Result<()>;
	fn try_io_writable<R>(&self, f: impl FnOnce() -> std::io::Result<R>) -> std::io::Result<R>;
}

impl WritableSocket for UdpSocket {
	async fn writable(&self) -> std::io::Result<()> {
		self.writable().await
	}

	fn try_io_writable<R>(&self, f: impl FnOnce() -> std::io::Result<R>) -> std::io::Result<R> {
		self.try_io(tokio::io::Interest::WRITABLE, f)
	}
}

/// Retry a raw non-blocking send until it completes or fails with a non-`WouldBlock` error.
///
/// Uses Tokio's readiness-aware raw-I/O primitives (`writable` + `try_io`): a GSO send can
/// return `WouldBlock` when the socket buffer is full, and `try_io` clears stale writable
/// readiness before awaiting `writable()` again. Simply awaiting `writable()` after a raw
/// `try_send` would spin on that flag.
async fn send_when_writable<S: WritableSocket, R>(
	socket: &S,
	mut try_send: impl FnMut() -> std::io::Result<R>,
) -> std::io::Result<R> {
	loop {
		socket.writable().await?;
		match socket.try_io_writable(&mut try_send) {
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
			other => return other,
		}
	}
}

/// UDP socket for the video stream, with Generic Segmentation Offload.
///
/// Wraps a `tokio::net::UdpSocket` and quinn-udp's `UdpSocketState` so shard
/// batches can be sent as GSO super-packets sized to the kernel's segment-count
/// and datagram-size caps. Batches exceeding a cap are split into chunks; chunks
/// the kernel rejects fall back to per-shard sends. Without GSO support, the
/// socket sends everything per-shard.
pub(crate) struct UdpGsoSocket {
	socket: UdpSocket,
	udp_state: UdpSocketState,
}

impl UdpGsoSocket {
	/// Bind a socket to `address:port` and initialize its GSO state.
	pub async fn new(address: &str, port: u16) -> Result<Self, ()> {
		let socket = UdpSocket::bind((address, port))
			.await
			.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;
		let udp_state = UdpSocketState::new(UdpSockRef::from(&socket))
			.map_err(|e| tracing::error!("Failed to initialize UDP socket state: {e}"))?;
		if udp_state.max_gso_segments() > 1 {
			tracing::debug!("GSO enabled, max segments: {}", udp_state.max_gso_segments());
		} else {
			tracing::debug!("GSO not available, using per-shard sends");
		}
		Ok(Self { socket, udp_state })
	}

	/// Local address the socket is bound to.
	pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
		self.socket.local_addr()
	}

	/// Apply QoS marking (IPv4 ToS) to sent packets.
	pub fn set_tos_v4(&self, tos: u32) -> std::io::Result<()> {
		self.socket.set_tos_v4(tos)
	}

	/// Grow the send buffer to `size` bytes if it is smaller, so a frame burst
	/// fits without the sender waiting for the socket to drain.
	///
	/// Best effort: a buffer the host already made larger is kept, and the
	/// kernel caps the request at `net.core.wmem_max`. Logs what it grants.
	pub fn grow_send_buffer(&self, size: usize) {
		let socket = socket2::SockRef::from(&self.socket);
		let current = match socket.send_buffer_size() {
			Ok(reported) => usable_send_buffer(reported),
			Err(e) => {
				tracing::warn!("Failed to read video socket send buffer size: {e}");
				return;
			},
		};
		if current >= size {
			tracing::debug!("Video socket send buffer: {} KiB", current / 1024);
			return;
		}
		self.set_send_buffer(size);
	}

	/// Set the send buffer to `size` bytes, even below the host's default.
	///
	/// Best effort: the kernel caps the request at `net.core.wmem_max`. Logs what
	/// it grants.
	pub fn set_send_buffer(&self, size: usize) {
		let socket = socket2::SockRef::from(&self.socket);
		if let Err(e) = socket.set_send_buffer_size(size) {
			tracing::warn!("Failed to set video socket send buffer size: {e}");
			return;
		}
		match socket.send_buffer_size().map(usable_send_buffer) {
			Ok(granted) if granted < size => tracing::info!(
				"Video socket send buffer capped at {} KiB (requested {} KiB); raise net.core.wmem_max so \
				 large frames don't wait for the socket to drain.",
				granted / 1024,
				size / 1024
			),
			Ok(granted) => tracing::debug!("Video socket send buffer: {} KiB", granted / 1024),
			Err(e) => tracing::warn!("Failed to read video socket send buffer size: {e}"),
		}
	}

	/// Receive a datagram (e.g. the client's `PING`).
	pub async fn recv_from(&self, buf: &mut [u8]) -> std::io::Result<(usize, std::net::SocketAddr)> {
		self.socket.recv_from(buf).await
	}

	/// Send a shard batch to `addr`.
	///
	/// Returns the number of chunks that fell back to per-shard sends because
	/// the kernel rejected the GSO send (0 on success).
	///
	/// GSO availability is re-checked on every call: quinn-udp disables it at
	/// runtime if the kernel or NIC rejects a segmented send.
	pub async fn send_batch(&self, batch: &ShardBatch, addr: std::net::SocketAddr) -> u32 {
		if self.udp_state.max_gso_segments() > 1 {
			self.send_batch_gso(batch, addr).await
		} else {
			self.send_shards(batch.as_bytes(), batch.shard_size(), addr).await;
			0
		}
	}

	/// Send a batch as GSO chunks sized to the kernel's segment and datagram
	/// caps; a frame's batch routinely exceeds both. Uses `try_send` because
	/// `send` masks every error except `WouldBlock` as success, silently
	/// discarding the batch.
	async fn send_batch_gso(&self, batch: &ShardBatch, addr: std::net::SocketAddr) -> u32 {
		let shard_size = batch.shard_size();
		if shard_size == 0 {
			return 0;
		}
		let segments_per_send = gso_segments_per_send(self.udp_state.max_gso_segments(), shard_size);

		let mut failed_chunks = 0u32;
		for chunk in batch.as_bytes().chunks(segments_per_send * shard_size) {
			let transmit = Transmit {
				destination: addr,
				ecn: None,
				contents: chunk,
				segment_size: Some(shard_size),
				src_ip: None,
			};
			let result = send_when_writable(&self.socket, || {
				self.udp_state.try_send(UdpSockRef::from(&self.socket), &transmit)
			})
			.await;
			if let Err(e) = result {
				failed_chunks += 1;
				tracing::debug!("GSO send failed ({e}), falling back to per-shard sends for this chunk");
				self.send_shards(chunk, shard_size, addr).await;
			}
		}
		failed_chunks
	}

	/// Send a contiguous buffer of equal-sized shards as individual UDP packets.
	async fn send_shards(&self, bytes: &[u8], shard_size: usize, addr: std::net::SocketAddr) {
		if shard_size == 0 {
			return;
		}
		for shard in bytes.chunks(shard_size) {
			if let Err(e) = self.socket.send_to(shard, addr).await {
				tracing::warn!("Failed to send packet to client: {e}");
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::io::ErrorKind;
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};

	use super::*;

	impl WritableSocket for tokio::net::UnixDatagram {
		async fn writable(&self) -> std::io::Result<()> {
			self.writable().await
		}

		fn try_io_writable<R>(&self, f: impl FnOnce() -> std::io::Result<R>) -> std::io::Result<R> {
			self.try_io(tokio::io::Interest::WRITABLE, f)
		}
	}

	fn usable_send_buffer_size(socket: &UdpGsoSocket) -> usize {
		usable_send_buffer(socket2::SockRef::from(&socket.socket).send_buffer_size().unwrap())
	}

	#[tokio::test]
	async fn grow_send_buffer_never_shrinks() {
		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let initial = usable_send_buffer_size(&socket);

		socket.grow_send_buffer(initial / 2);
		assert_eq!(usable_send_buffer_size(&socket), initial);

		// The kernel may cap the growth, but never below what we had.
		socket.grow_send_buffer(initial * 4);
		assert!(usable_send_buffer_size(&socket) >= initial);
	}

	#[tokio::test]
	async fn set_send_buffer_can_shrink() {
		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let initial = usable_send_buffer_size(&socket);

		socket.set_send_buffer(initial / 4);
		assert!(usable_send_buffer_size(&socket) < initial);
	}

	#[test]
	fn gso_segment_count_cap_binds() {
		// Payload cap (65507 / 100 = 655) is looser than the segment cap.
		assert_eq!(gso_segments_per_send(8, 100), 8);
	}

	#[test]
	fn gso_payload_cap_binds() {
		// 65507 / 2000 = 32, tighter than the kernel's 64-segment cap.
		assert_eq!(gso_segments_per_send(64, 2000), 32);
	}

	#[test]
	fn gso_boundary_shard_sizes() {
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD), 1);
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD - 1), 1);
		// A shard that cannot fit a datagram at all still yields 1, not 0.
		assert_eq!(gso_segments_per_send(64, MAX_UDP_PAYLOAD + 1), 1);
		assert_eq!(gso_segments_per_send(64, 0), 1);
	}

	#[test]
	fn gso_chunks_respect_kernel_limits() {
		// Shard counts chosen to force a partial final chunk.
		for (shard_count, shard_size) in [(250usize, 1404usize), (47, 1404), (100, 733)] {
			let segments = gso_segments_per_send(64, shard_size);
			let data = vec![0u8; shard_count * shard_size];
			for chunk in data.chunks(segments * shard_size) {
				assert_eq!(chunk.len() % shard_size, 0, "chunk must hold whole shards");
				assert!(chunk.len() <= MAX_UDP_PAYLOAD, "chunk must fit one datagram");
				assert!(chunk.len() / shard_size <= 64, "chunk must respect segment cap");
			}
		}
	}

	/// Exercises the production `UdpSocket` path of `send_when_writable` with a controlled
	/// first `WouldBlock` to verify `UdpSocket`'s `WritableSocket` impl clears stale
	/// writability and parks without spinning.
	#[tokio::test(flavor = "current_thread")]
	async fn send_when_writable_on_udp_socket_clears_stale_writability_without_spinning() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		// Prime Tokio's cached WRITABLE readiness flag.
		socket.writable().await.unwrap();

		let attempts = Arc::new(AtomicUsize::new(0));
		let would_blocks = Arc::new(AtomicUsize::new(0));
		let (first_wouldblock_tx, first_wouldblock_rx) = tokio::sync::oneshot::channel::<()>();

		let send_task = tokio::spawn({
			let attempts = Arc::clone(&attempts);
			let would_blocks = Arc::clone(&would_blocks);
			async move {
				let mut first_wouldblock_tx = Some(first_wouldblock_tx);
				send_when_writable(&socket, || {
					let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
					assert!(
						attempt <= 64,
						"send_when_writable spun on UdpSocket stale WRITABLE readiness ({attempt} attempts)"
					);
					if attempt == 1 {
						would_blocks.fetch_add(1, Ordering::SeqCst);
						if let Some(signal) = first_wouldblock_tx.take() {
							let _ = signal.send(());
						}
						Err(std::io::Error::from(ErrorKind::WouldBlock))
					} else {
						Ok(())
					}
				})
				.await
			}
		});

		first_wouldblock_rx.await.unwrap();
		tokio::task::yield_now().await;

		assert!(
			!send_task.is_finished(),
			"UdpSocket send task must park after clearing stale WRITABLE readiness"
		);
		assert_eq!(
			attempts.load(Ordering::SeqCst),
			1,
			"UdpSocket must attempt only once before parking on WouldBlock"
		);
		assert_eq!(
			would_blocks.load(Ordering::SeqCst),
			1,
			"UdpSocket must observe the controlled WouldBlock"
		);

		send_task.abort();
		let _ = send_task.await;
	}

	/// Verifies `send_when_writable` (the production GSO retry helper): a raw send bypassing
	/// Tokio leaves `WRITABLE` readiness stale, and `send_when_writable` must clear that stale
	/// readiness on `WouldBlock`, park without spinning, and deliver once writable.
	#[tokio::test(flavor = "current_thread")]
	async fn send_when_writable_clears_stale_writability_waits_without_spinning_and_delivers() {
		let (tx, rx) = tokio::net::UnixDatagram::pair().unwrap();
		socket2::SockRef::from(&tx).set_send_buffer_size(4096).unwrap();

		// Prime Tokio's cached WRITABLE readiness flag.
		tx.writable().await.unwrap();

		// Pre-fill the send buffer via raw socket2::SockRef::send (bypassing Tokio readiness
		// tracking, just like quinn_udp::UdpSocketState::try_send) until WouldBlock.
		let filler = [0xAAu8; 2048];
		let mut prefilled = 0usize;
		loop {
			match socket2::SockRef::from(&tx).send(&filler) {
				Ok(n) => {
					assert_eq!(n, filler.len());
					prefilled += 1;
				},
				Err(e) if e.kind() == ErrorKind::WouldBlock => break,
				Err(e) => panic!("unexpected error pre-filling socket buffer: {e}"),
			}
		}
		assert!(prefilled > 0, "must pre-fill at least one datagram");

		let target_payload = vec![0x5Au8; 1024];
		let attempts = Arc::new(AtomicUsize::new(0));
		let would_blocks = Arc::new(AtomicUsize::new(0));
		let (first_wouldblock_tx, first_wouldblock_rx) = tokio::sync::oneshot::channel::<()>();

		let send_task = tokio::spawn({
			let attempts = Arc::clone(&attempts);
			let would_blocks = Arc::clone(&would_blocks);
			let payload = target_payload.clone();
			async move {
				let mut first_wouldblock_tx = Some(first_wouldblock_tx);
				send_when_writable(&tx, || {
					let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
					assert!(
						attempt <= 64,
						"send_when_writable spun on stale WRITABLE readiness ({attempt} attempts)"
					);
					let result = socket2::SockRef::from(&tx).send(&payload);
					if matches!(&result, Err(e) if e.kind() == ErrorKind::WouldBlock) {
						would_blocks.fetch_add(1, Ordering::SeqCst);
						if let Some(signal) = first_wouldblock_tx.take() {
							let _ = signal.send(());
						}
					}
					result
				})
				.await
			}
		});

		// Wait deterministically for the sender to observe its first WouldBlock, then yield
		// once so any stale-readiness spin loop would re-enter while the peer has not drained.
		first_wouldblock_rx.await.unwrap();
		tokio::task::yield_now().await;
		assert!(
			!send_task.is_finished(),
			"send task must stay parked while buffer is full"
		);
		assert_eq!(
			attempts.load(Ordering::SeqCst),
			1,
			"stale writability must cause only a single attempt before parking"
		);
		assert_eq!(
			would_blocks.load(Ordering::SeqCst),
			1,
			"initial raw send must observe WouldBlock"
		);

		// Drain all pre-filled datagrams so the kernel signals writability.
		let mut recv_buf = vec![0u8; 4096];
		for _ in 0..prefilled {
			let len = rx.recv(&mut recv_buf).await.unwrap();
			assert_eq!(&recv_buf[..len], &filler[..]);
		}

		let sent = send_task.await.unwrap().unwrap();
		assert_eq!(sent, target_payload.len());

		let len = rx.recv(&mut recv_buf).await.unwrap();
		assert_eq!(&recv_buf[..len], &target_payload[..]);

		assert_eq!(
			attempts.load(Ordering::SeqCst),
			2,
			"send task should wake once writable and succeed on the second attempt"
		);
		assert_eq!(
			would_blocks.load(Ordering::SeqCst),
			1,
			"send task must not observe another WouldBlock after draining"
		);
	}

	/// Verifies that a multi-packet burst sent via `send_when_writable` recovers cleanly
	/// across repeated `WouldBlock` backpressure without spinning or deadlocking.
	#[tokio::test(flavor = "current_thread")]
	async fn send_when_writable_delivers_multi_packet_burst_under_repeated_backpressure() {
		const BURST_PACKETS: usize = 32;
		const PACKET_SIZE: usize = 2048;

		let (tx, rx) = tokio::net::UnixDatagram::pair().unwrap();
		socket2::SockRef::from(&tx).set_send_buffer_size(4096).unwrap();

		let attempts = Arc::new(AtomicUsize::new(0));
		let would_blocks = Arc::new(AtomicUsize::new(0));
		let (first_wouldblock_tx, first_wouldblock_rx) = tokio::sync::oneshot::channel::<()>();

		let send_task = tokio::spawn({
			let attempts = Arc::clone(&attempts);
			let would_blocks = Arc::clone(&would_blocks);
			async move {
				let mut first_wouldblock_tx = Some(first_wouldblock_tx);
				for seq in 0..BURST_PACKETS {
					let mut packet = vec![(seq & 0xFF) as u8; PACKET_SIZE];
					packet[..4].copy_from_slice(&(seq as u32).to_be_bytes());
					let sent = send_when_writable(&tx, || {
						let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
						assert!(
							attempt <= BURST_PACKETS * 4,
							"send_when_writable spun during burst ({attempt} attempts)"
						);
						let result = socket2::SockRef::from(&tx).send(&packet);
						if matches!(&result, Err(e) if e.kind() == ErrorKind::WouldBlock) {
							would_blocks.fetch_add(1, Ordering::SeqCst);
							if let Some(signal) = first_wouldblock_tx.take() {
								let _ = signal.send(());
							}
						}
						result
					})
					.await
					.unwrap();
					assert_eq!(sent, PACKET_SIZE);
				}
			}
		});

		// Wait once for the sender to hit WouldBlock before draining, then yield every 4
		// packets so the sender repeatedly encounters backpressure without deadlocking on
		// Linux AF_UNIX EPOLLOUT watermarks.
		first_wouldblock_rx.await.unwrap();

		let mut send_task = send_task;
		let mut send_done = false;
		let mut recv_buf = vec![0u8; PACKET_SIZE];
		for expected_seq in 0..BURST_PACKETS {
			let len = if send_done {
				rx.recv(&mut recv_buf).await.unwrap()
			} else {
				tokio::select! {
					res = rx.recv(&mut recv_buf) => res.unwrap(),
					join = &mut send_task => {
						join.unwrap();
						send_done = true;
						rx.recv(&mut recv_buf).await.unwrap()
					}
				}
			};
			assert_eq!(len, PACKET_SIZE);
			let seq = u32::from_be_bytes(recv_buf[..4].try_into().unwrap()) as usize;
			assert_eq!(seq, expected_seq, "burst packets must arrive in order");
			let fill = (expected_seq & 0xFF) as u8;
			assert!(recv_buf[4..len].iter().all(|&b| b == fill), "packet payload must match");
			if (expected_seq + 1) % 4 == 0 {
				tokio::task::yield_now().await;
			}
		}

		if !send_done {
			send_task.await.unwrap();
		}

		let total_attempts = attempts.load(Ordering::SeqCst);
		let total_would_blocks = would_blocks.load(Ordering::SeqCst);
		assert!(total_would_blocks > 0, "burst must encounter WouldBlock backpressure");
		assert_eq!(
			total_attempts,
			BURST_PACKETS + total_would_blocks,
			"every attempt must either send a packet or return WouldBlock"
		);
		assert!(
			total_would_blocks <= BURST_PACKETS * 2,
			"excessive WouldBlock count ({total_would_blocks}) indicates busy-spinning"
		);
	}
}
