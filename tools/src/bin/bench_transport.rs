use clap::{Parser, ValueEnum};
use moonshine::session::stream::video::transport_bench::{TransportBenchConfig, run_transport_benchmark};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Preset {
	#[value(name = "4k60")]
	FourK60,
	#[value(name = "1440p120")]
	Qhd120,
}

#[derive(Debug, Parser)]
#[command(
	name = "moonshine-bench-transport",
	about = "Deterministic CPU and loopback UDP benchmark for Moonshine's video packetizer and sender"
)]
struct Args {
	/// Stream preset defining default FPS and bitrate.
	#[arg(long, value_enum, default_value = "4k60")]
	preset: Preset,

	/// Steady-state frames to measure.
	#[arg(long, default_value_t = 300)]
	frames: u32,

	/// Unmeasured warmup frames before recording metrics.
	#[arg(long, default_value_t = 30)]
	warmup: u32,

	/// Override target FPS.
	#[arg(long)]
	fps: Option<u32>,

	/// Override target bitrate in Mbps.
	#[arg(long)]
	bitrate_mbps: Option<u32>,

	/// Client-requested packet size in bytes.
	#[arg(long, default_value_t = 1392)]
	packet_size: usize,

	/// Override FEC percentage (defaults to VideoStreamConfig::default().fec_percentage).
	#[arg(long)]
	fec_percentage: Option<u8>,

	/// Enable AES-128-GCM video stream encryption.
	#[arg(long)]
	encrypt: bool,

	/// Emit machine-readable JSON instead of a human summary.
	#[arg(long)]
	json: bool,
}

#[tokio::main]
async fn main() {
	let args = Args::parse();
	let mut cfg = match args.preset {
		Preset::FourK60 => TransportBenchConfig::preset_4k60(),
		Preset::Qhd120 => TransportBenchConfig::preset_1440p120(),
	};
	cfg.frames = args.frames;
	cfg.warmup_frames = args.warmup;
	cfg.packet_size = args.packet_size;
	cfg.encrypt = args.encrypt;
	if let Some(fps) = args.fps {
		cfg.fps = fps;
	}
	if let Some(bitrate_mbps) = args.bitrate_mbps {
		cfg.bitrate_mbps = bitrate_mbps;
	}
	if let Some(fec_percentage) = args.fec_percentage {
		cfg.fec_percentage = fec_percentage;
	}

	let report = match run_transport_benchmark(cfg).await {
		Ok(report) => report,
		Err(err) => {
			eprintln!("error: {err}");
			std::process::exit(1);
		},
	};

	if args.json {
		println!("{}", serde_json::to_string_pretty(&report).expect("serialize report"));
	} else {
		println!(
			"Transport bench: {} fps @ {} Mbps ({} B/frame), {} frames (+{} warmup), FEC {}%, encrypt={}",
			report.config.fps,
			report.config.bitrate_mbps,
			report.frame_bytes,
			report.config.frames,
			report.config.warmup_frames,
			report.config.fec_percentage,
			report.config.encrypt,
		);
		println!(
			"  packets: sent={} recv={} dropped={} wire_bytes={} gso_fallbacks={} fec_recovery={}",
			report.packets_sent,
			report.packets_received,
			report.packets_dropped,
			report.wire_bytes_total,
			report.gso_fallbacks,
			if report.fec_recovery_ok { "PASS" } else { "FAIL" },
		);
		println!(
			"  sender_cpu: {:.2} us/frame | minor_page_faults: {:.2}/frame",
			report.sender_cpu_us_per_frame, report.minor_page_faults_per_frame,
		);
		println!(
			"  packetize:  p50={:.2} us  p95={:.2} us  p99={:.2} us",
			report.packetize.p50_us, report.packetize.p95_us, report.packetize.p99_us,
		);
		println!(
			"  send:       p50={:.2} us  p95={:.2} us  p99={:.2} us",
			report.send.p50_us, report.send.p95_us, report.send.p99_us,
		);
		println!(
			"  ttfp:       p50={:.2} us  p95={:.2} us  p99={:.2} us",
			report.ttfp.p50_us, report.ttfp.p95_us, report.ttfp.p99_us,
		);
		println!(
			"  ttldp:      p50={:.2} us  p95={:.2} us  p99={:.2} us",
			report.ttldp.p50_us, report.ttldp.p95_us, report.ttldp.p99_us,
		);
	}

	if !report.fec_recovery_ok {
		std::process::exit(2);
	}
}
