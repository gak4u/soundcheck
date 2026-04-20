//! Soundcheck -- audio latency, drift, and quality measurement tool.
//!
//! Provides both real-time (TUI) and offline measurement workflows for
//! characterizing audio paths including local loopback, network transports
//! (UDP echo-server, SRT), and physical speaker-to-microphone chains.

mod analyze;
mod capture;
mod devices;
mod inject;
mod live;
mod record;
mod signal;
mod transport;
mod vdev;
mod wav;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "soundcheck", version, about = "Audio latency, drift, and quality measurement")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List available audio input/output devices
    Devices,

    /// Generate the reference test signal as a WAV file
    Generate {
        #[arg(short, long, default_value = "reference.wav")]
        output: PathBuf,
        #[arg(long, default_value_t = 48_000)]
        sample_rate: u32,
        #[arg(long, default_value_t = 5.0)]
        sweep_secs: f32,
        #[arg(long, default_value_t = 10.0)]
        pink_secs: f32,
        #[arg(long, default_value_t = 1.0)]
        tone_secs: f32,
    },

    /// Record from an input device while optionally playing the reference signal
    Record {
        #[arg(short, long)]
        play: Option<PathBuf>,
        #[arg(short, long, default_value = "capture.wav")]
        output: PathBuf,
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        output_device: Option<String>,
        #[arg(long)]
        duration: Option<f32>,
        #[arg(long)]
        sample_rate: Option<u32>,
    },

    /// Live latency / drift / quality monitor with TUI dashboard
    Live {
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        output_device: Option<String>,
        #[arg(long, default_value_t = 48_000)]
        sample_rate: u32,
        #[arg(long, default_value_t = 2.0)]
        ping_period: f32,
        #[arg(long, default_value_t = 0)]
        source_channel: u16,
        #[arg(long, default_value_t = 1)]
        dest_channel: u16,
        #[arg(long, default_value_t = false)]
        debug: bool,
        #[arg(long, default_value_t = 0u32)]
        seconds: u32,
        #[arg(long, default_value_t = false)]
        allow_same_channel: bool,
        #[arg(long)]
        simulate_delay_ms: Option<f32>,
        /// Send output audio over UDP and receive the echo as the destination channel.
        /// Format: udp://HOST:PORT  (HOST:PORT is the echo server / relay).
        /// Overrides --input / channel selection: source = local output copy, dest = network return.
        #[arg(long)]
        transport: Option<String>,
    },

    /// Inject test signal into a virtual audio device for pipeline testing.
    /// Other apps (OBS, vMix, ffmpeg) select this device as their audio input.
    Inject {
        /// Output device name (default: auto-create virtual device, or use system default)
        #[arg(long)]
        device: Option<String>,
        /// Sample rate
        #[arg(long, default_value_t = 48_000)]
        sample_rate: u32,
        /// Ping period in seconds
        #[arg(long, default_value_t = 2.0)]
        ping_period: f32,
        /// Output channels
        #[arg(long, default_value_t = 2)]
        channels: u16,
    },

    /// Capture and analyze test signal at the far end of a pipeline.
    /// Detects sweep pings, measures arrival interval, jitter, drift, and levels.
    Capture {
        /// Input device name (substring match)
        #[arg(long)]
        input: Option<String>,
        /// Sample rate
        #[arg(long, default_value_t = 48_000)]
        sample_rate: u32,
        /// Expected ping period (must match inject side)
        #[arg(long, default_value_t = 2.0)]
        ping_period: f32,
        /// Channel index to analyze (0-based)
        #[arg(long, default_value_t = 0)]
        channel: u16,
        /// Stop after N seconds (0 = run forever)
        #[arg(long, default_value_t = 0)]
        seconds: u32,
    },

    /// Run a UDP echo server that bounces audio packets back to the sender
    Serve {
        /// Address to listen on
        #[arg(short, long, default_value = "0.0.0.0:4010")]
        listen: String,
    },

    /// Analyze a captured WAV against the reference, write JSON + HTML report
    Analyze {
        #[arg(short, long)]
        reference: PathBuf,
        #[arg(short, long)]
        capture: PathBuf,
        #[arg(long, default_value_t = 0)]
        source_channel: u16,
        #[arg(long, default_value_t = 1)]
        dest_channel: u16,
        #[arg(short, long, default_value = "report")]
        out_dir: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Devices => devices::list(),
        Cmd::Generate { output, sample_rate, sweep_secs, pink_secs, tone_secs } => {
            signal::generate_reference(&output, sample_rate, sweep_secs, pink_secs, tone_secs)
        }
        Cmd::Record { play, output, input, output_device, duration, sample_rate } => {
            record::run(record::RecordOpts {
                play, output, input, output_device, duration, sample_rate,
            })
        }
        Cmd::Live { input, output_device, sample_rate, ping_period, source_channel, dest_channel, debug, seconds, allow_same_channel, simulate_delay_ms, transport } => {
            live::run(live::LiveOpts {
                input, output_device, sample_rate, ping_period, source_channel, dest_channel,
                debug, seconds, allow_same_channel, simulate_delay_ms, transport,
            })
        }
        Cmd::Inject { device, sample_rate, ping_period, channels } => {
            inject::run(inject::InjectOpts { device, sample_rate, ping_period, channels })
        }
        Cmd::Capture { input, sample_rate, ping_period, channel, seconds } => {
            capture::run(capture::CaptureOpts { input, sample_rate, ping_period, channel, seconds })
        }
        Cmd::Serve { listen } => transport::serve(&listen),
        Cmd::Analyze { reference, capture, source_channel, dest_channel, out_dir } => {
            analyze::run(&reference, &capture, source_channel, dest_channel, &out_dir)
        }
    }
}
