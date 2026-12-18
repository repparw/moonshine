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
	about = "Loopback UDP benchmark for Moonshine's video transport path"
)]
struct Args {
	#[arg(long, value_enum, default_value = "4k60")]
	preset: Preset,
	#[arg(long, default_value_t = 300)]
	frames: u32,
	#[arg(long, default_value_t = 30)]
	warmup: u32,
	#[arg(long)]
	fps: Option<u32>,
	#[arg(long)]
	bitrate_mbps: Option<u32>,
	#[arg(long, default_value_t = 1392)]
	packet_size: usize,
	#[arg(long)]
	fec_percentage: Option<u8>,
	#[arg(long)]
	encrypt: bool,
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

	let report = run_transport_benchmark(cfg).await.unwrap_or_else(|err| {
		eprintln!("error: {err}");
		std::process::exit(1);
	});
	println!("{}", serde_json::to_string_pretty(&report).expect("serialize report"));
	if !report.fec_recovery_ok {
		std::process::exit(2);
	}
}
