//! Real-time audio latency and quality measurement.
//!
//! Architecture: a generator thread emits a repeating "ping cycle" (chirp sweep +
//! pink-noise/tone body) into either a local output device or a network transport
//! (UDP or SRT). A capture thread records input audio into ring buffers. An analysis
//! thread cross-correlates the received sweep against the template to measure
//! round-trip latency, clock drift, and per-band signal quality. A TUI (ratatui)
//! displays live metrics including latency sparkline, SNR, and level meters.

use crate::devices;
use crate::transport::{NetRecvRing, OutputRing, TransportPair, CHUNK_FRAMES};
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, Paragraph, Sparkline},
    Terminal,
};
use realfft::{num_complex::Complex32, RealFftPlanner};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::io::{stdout, Read as IoRead, Write as IoWrite};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct LiveOpts {
    pub input: Option<String>,
    pub output_device: Option<String>,
    pub sample_rate: u32,
    pub ping_period: f32,
    pub source_channel: u16,
    pub dest_channel: u16,
    pub debug: bool,
    pub seconds: u32,
    pub allow_same_channel: bool,
    pub simulate_delay_ms: Option<f32>,
    pub transport: Option<String>,
}

const SWEEP_MS: f32 = 50.0;
const SWEEP_F1: f32 = 1_000.0;
const SWEEP_F2: f32 = 16_000.0;
const SILENCE_TAIL_MS: f32 = 100.0;
const HISTORY_LEN: usize = 240;
const TONE_FREQS: &[f32] = &[250.0, 500.0, 1_000.0, 2_000.0, 5_000.0];

#[derive(Default, Clone)]
struct Metrics {
    pings: u64,
    last_latency_ms: f32,
    avg_latency_ms: f32,
    min_latency_ms: f32,
    max_latency_ms: f32,
    drift_ppm: f32,
    src_peak_dbfs: f32,
    src_rms_dbfs: f32,
    dst_peak_dbfs: f32,
    dst_rms_dbfs: f32,
    src_snr_db: f32,
    dst_snr_db: f32,
    active_tone_hz: f32,
    sample_rate: u32,
    in_channels: u16,
    overruns: u64,
    history_latency: VecDeque<f32>, // for sparkline
    last_update: Option<Instant>,
}

struct PingCycle {
    cycle: Vec<f32>,        // mono, length = cycle_len
    sweep_template: Vec<f32>, // the sweep as a stand-alone signal for xcorr
    #[allow(dead_code)]
    sweep_len: usize,
    silence_tail_start: usize,
    silence_tail_len: usize,
    body_start: usize,
    body_len: usize,
}

fn build_ping_cycle(sample_rate: u32, period_secs: f32, tone_hz: f32) -> PingCycle {
    let sr = sample_rate as f32;
    let cycle_len = (period_secs * sr) as usize;
    let sweep_len = (SWEEP_MS / 1000.0 * sr) as usize;
    let silence_tail_len = (SILENCE_TAIL_MS / 1000.0 * sr) as usize;
    let body_start = sweep_len + (0.05 * sr) as usize; // 50ms gap after sweep
    let silence_tail_start = cycle_len.saturating_sub(silence_tail_len);
    let body_len = silence_tail_start.saturating_sub(body_start);

    // Build sweep template
    let mut sweep = vec![0.0_f32; sweep_len];
    let t_total = sweep_len as f32 / sr;
    let k = (SWEEP_F2 / SWEEP_F1).ln();
    let fade = (0.005 * sr) as usize;
    for i in 0..sweep_len {
        let t = i as f32 / sr;
        let phase = 2.0 * PI * SWEEP_F1 * t_total / k * ((t / t_total * k).exp() - 1.0);
        let mut s = phase.sin() * 0.7;
        if i < fade {
            s *= 0.5 * (1.0 - ((PI * i as f32) / fade as f32).cos());
        } else if i + fade > sweep_len {
            let j = sweep_len - i;
            s *= 0.5 * (1.0 - ((PI * j as f32) / fade as f32).cos());
        }
        sweep[i] = s;
    }

    let mut cycle = vec![0.0_f32; cycle_len];
    cycle[..sweep_len].copy_from_slice(&sweep);

    // Body: pink noise + sine tone, mixed
    let mut rng = 0x12345678_u32;
    let mut b0 = 0.0_f32; let mut b1 = 0.0_f32; let mut b2 = 0.0_f32;
    let tone_amp = 0.35;
    let pink_amp = 0.25;
    let body_fade = (0.01 * sr) as usize;
    for i in 0..body_len {
        rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5;
        let white = (rng as f32 / u32::MAX as f32) * 2.0 - 1.0;
        b0 = 0.99765 * b0 + white * 0.0990460;
        b1 = 0.96300 * b1 + white * 0.2965164;
        b2 = 0.57000 * b2 + white * 1.0526913;
        let pink = (b0 + b1 + b2 + white * 0.1848) * 0.11;
        let t = i as f32 / sr;
        let tone = (2.0 * PI * tone_hz * t).sin();
        let mut s = pink * pink_amp + tone * tone_amp;
        if i < body_fade {
            s *= i as f32 / body_fade as f32;
        } else if i + body_fade > body_len {
            s *= (body_len - i) as f32 / body_fade as f32;
        }
        cycle[body_start + i] = s;
    }
    // silence_tail is left as zeros

    PingCycle { cycle, sweep_template: sweep, sweep_len, silence_tail_start, silence_tail_len, body_start, body_len }
}

/// Per-channel ring buffers with a frame counter for absolute alignment.
struct CaptureRing {
    #[allow(dead_code)]
    sample_rate: u32,
    in_channels: u16,
    capacity_frames: usize,
    /// Per-channel stored samples (most-recent at the back), in capture order.
    bufs: Vec<VecDeque<f32>>,
    /// Total frames captured since stream start.
    total_frames: u64,
    overruns: u64,
}

impl CaptureRing {
    fn new(sample_rate: u32, in_channels: u16, capacity_secs: f32) -> Self {
        let cap = (capacity_secs * sample_rate as f32) as usize;
        let bufs = (0..in_channels).map(|_| VecDeque::with_capacity(cap)).collect();
        Self { sample_rate, in_channels, capacity_frames: cap, bufs, total_frames: 0, overruns: 0 }
    }

    fn push_interleaved(&mut self, data: &[f32]) {
        let ch = self.in_channels as usize;
        let frames = data.len() / ch;
        for f in 0..frames {
            for c in 0..ch {
                let buf = &mut self.bufs[c];
                if buf.len() == self.capacity_frames {
                    buf.pop_front();
                    if c == 0 { self.overruns += 1; }
                }
                buf.push_back(data[f * ch + c]);
            }
        }
        self.total_frames += frames as u64;
    }

    #[allow(dead_code)]
    fn push_mono(&mut self, ch: u16, data: &[f32]) {
        let c = ch as usize;
        let buf = &mut self.bufs[c];
        for &s in data {
            if buf.len() == self.capacity_frames {
                buf.pop_front();
                self.overruns += 1;
            }
            buf.push_back(s);
        }
        self.total_frames = self.bufs.iter().map(|b| b.len()).min().unwrap_or(0) as u64
            + self.overruns;
    }

    fn snapshot(&self, ch: u16) -> (u64, Vec<f32>) {
        let ch = ch as usize;
        let buf = &self.bufs[ch];
        let start = self.total_frames.saturating_sub(buf.len() as u64);
        (start, buf.iter().copied().collect())
    }
}

/// Circular buffer indexed by wall-clock. Both channels share the same time axis so writes
/// at different wall-clock instants produce a measurable position offset (= RTT).
struct WallClockRing {
    ch0: Vec<f32>,
    ch1: Vec<f32>,
    capacity: usize,
    start: Instant,
    sample_rate: f64,
}

impl WallClockRing {
    fn new(sample_rate: u32, capacity_secs: f32) -> Self {
        let cap = (capacity_secs * sample_rate as f32) as usize;
        Self {
            ch0: vec![0.0; cap],
            ch1: vec![0.0; cap],
            capacity: cap,
            start: Instant::now(),
            sample_rate: sample_rate as f64,
        }
    }

    fn global_frame_now(&self) -> usize {
        (self.start.elapsed().as_secs_f64() * self.sample_rate) as usize
    }

    /// Write data to a channel, ending at the current wall-clock frame.
    fn write(&mut self, ch: usize, data: &[f32]) {
        let now = self.global_frame_now();
        let buf = if ch == 0 { &mut self.ch0 } else { &mut self.ch1 };
        let start_frame = now.saturating_sub(data.len());
        for (i, &s) in data.iter().enumerate() {
            buf[(start_frame + i) % self.capacity] = s;
        }
    }

    /// Read a contiguous window of the most recent `window_len` frames from a channel.
    fn read_window(&self, ch: usize, window_len: usize) -> Vec<f32> {
        let now = self.global_frame_now();
        let buf = if ch == 0 { &self.ch0 } else { &self.ch1 };
        let wl = window_len.min(self.capacity);
        let start = now.saturating_sub(wl);
        (0..wl).map(|i| buf[(start + i) % self.capacity]).collect()
    }
}

/// FFT-based normalized cross-correlation. Returns (best_lag_in_window, peak_value).
/// Lag is the offset within `window` where `template` best matches.
fn xcorr_peak(template: &[f32], window: &[f32], planner: &mut RealFftPlanner<f32>) -> (usize, f32) {
    if template.is_empty() || window.len() < template.len() {
        return (0, 0.0);
    }
    let n = (template.len() + window.len() - 1).next_power_of_two();
    let fft = planner.plan_fft_forward(n);
    let ifft = planner.plan_fft_inverse(n);

    let mut t_buf = vec![0.0_f32; n];
    let mut w_buf = vec![0.0_f32; n];
    t_buf[..template.len()].copy_from_slice(template);
    w_buf[..window.len()].copy_from_slice(window);

    let mut t_spec = fft.make_output_vec();
    let mut w_spec = fft.make_output_vec();
    fft.process(&mut t_buf, &mut t_spec).unwrap();
    fft.process(&mut w_buf, &mut w_spec).unwrap();

    // Cross-correlation = ifft(W * conj(T))
    let mut prod: Vec<Complex32> = w_spec.iter().zip(t_spec.iter())
        .map(|(w, t)| w * t.conj())
        .collect();
    let mut out = vec![0.0_f32; n];
    ifft.process(&mut prod, &mut out).unwrap();

    // Valid lags: 0 .. (window.len() - template.len())
    let valid = window.len().saturating_sub(template.len()) + 1;
    let mut best = 0usize;
    let mut best_val = f32::MIN;
    for i in 0..valid {
        if out[i] > best_val { best_val = out[i]; best = i; }
    }
    // Normalize by template energy + window energy at lag for a 0..1-ish quality
    let t_energy: f32 = template.iter().map(|x| x * x).sum::<f32>().sqrt();
    let w_slice = &window[best..best + template.len()];
    let w_energy: f32 = w_slice.iter().map(|x| x * x).sum::<f32>().sqrt();
    let denom = t_energy * w_energy + 1e-12;
    (best, best_val / (n as f32 * denom))
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() { return 0.0; }
    let s: f32 = samples.iter().map(|x| x * x).sum();
    (s / samples.len() as f32).sqrt()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().map(|x| x.abs()).fold(0.0_f32, f32::max)
}

fn db(x: f32) -> f32 {
    20.0 * (x.max(1e-9)).log10()
}

pub fn run(opts: LiveOpts) -> Result<()> {
    if opts.transport.is_some() {
        return run_transport(opts);
    }
    let in_dev = devices::find_input(opts.input.as_deref())?;
    let out_dev = devices::find_output(opts.output_device.as_deref())?;
    let in_default = in_dev.default_input_config()?;
    let out_default = out_dev.default_output_config()?;

    let physical_in_channels = in_default.channels();
    let sim_delay_samples: Option<usize> = opts.simulate_delay_ms
        .map(|ms| (ms / 1000.0 * opts.sample_rate as f32).round() as usize);
    // When simulating, the ring buffer is forced to 2 channels regardless of physical input.
    let (in_channels, src_ch, dst_ch) = if sim_delay_samples.is_some() {
        (2u16, 0u16, 1u16)
    } else {
        if physical_in_channels <= opts.source_channel || physical_in_channels <= opts.dest_channel {
            return Err(anyhow!(
                "input device exposes only {} channel(s); need source ch {} and dest ch {}",
                physical_in_channels, opts.source_channel, opts.dest_channel
            ));
        }
        if opts.source_channel == opts.dest_channel && !opts.allow_same_channel {
            return Err(anyhow!(
                "source and destination channels are the same ({}). Pass --allow-same-channel for an acoustic-loopback sanity test.",
                opts.source_channel
            ));
        }
        (physical_in_channels, opts.source_channel, opts.dest_channel)
    };
    let in_format = in_default.sample_format();
    let out_format = out_default.sample_format();
    let in_cfg = StreamConfig {
        channels: physical_in_channels,
        sample_rate: cpal::SampleRate(opts.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };
    let out_channels = out_default.channels();
    let out_cfg = StreamConfig {
        channels: out_channels,
        sample_rate: cpal::SampleRate(opts.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let in_name = in_dev.name().unwrap_or_else(|_| "?".into());
    let out_name = out_dev.name().unwrap_or_else(|_| "?".into());

    // Shared state
    let ring = Arc::new(Mutex::new(CaptureRing::new(opts.sample_rate, in_channels, 6.0)));
    let metrics = Arc::new(Mutex::new(Metrics {
        sample_rate: opts.sample_rate,
        in_channels,
        min_latency_ms: f32::INFINITY,
        max_latency_ms: f32::NEG_INFINITY,
        ..Default::default()
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    let out_frame_counter = Arc::new(AtomicU64::new(0));
    let tone_index = Arc::new(AtomicU64::new(0));

    // Pre-build the cycle (tone freq starts at index 0; updated on cycle wrap)
    let cycle_len = (opts.ping_period * opts.sample_rate as f32) as usize;
    let cycles: Vec<PingCycle> = TONE_FREQS.iter()
        .map(|&f| build_ping_cycle(opts.sample_rate, opts.ping_period, f))
        .collect();
    let cycles = Arc::new(cycles);

    // Build streams
    let sim = sim_delay_samples.map(|d| Simulator::new(d, physical_in_channels));
    let in_stream = build_input_stream(&in_dev, &in_cfg, in_format, ring.clone(), sim)?;
    if let Some(d) = sim_delay_samples {
        let ms = d as f32 / opts.sample_rate as f32 * 1000.0;
        eprintln!("[sim] synthesizing 2-ch input from {}-ch mic; ch1 delayed by {} samples ({:.3} ms)",
            physical_in_channels, d, ms);
    }
    let out_stream = build_output_stream(
        &out_dev, &out_cfg, out_format,
        cycles.clone(), tone_index.clone(), out_frame_counter.clone(),
        out_channels, cycle_len,
    )?;
    in_stream.play()?;
    out_stream.play()?;

    // Analysis thread
    let analysis_shutdown = shutdown.clone();
    let analysis_metrics = metrics.clone();
    let analysis_ring = ring.clone();
    let analysis_cycles = cycles.clone();
    let analysis_tone_idx = tone_index.clone();
    let analysis_period = opts.ping_period;
    let analysis_sr = opts.sample_rate;
    let analysis_src_ch = src_ch;
    let analysis_dst_ch = dst_ch;
    let analysis = thread::spawn(move || {
        analysis_loop(
            analysis_shutdown, analysis_metrics, analysis_ring, analysis_cycles,
            analysis_tone_idx, analysis_period, analysis_sr, analysis_src_ch, analysis_dst_ch,
        );
    });

    // Front-end: TUI or debug printer
    let result = if opts.debug {
        run_debug(metrics.clone(), shutdown.clone(), &in_name, &out_name, opts.sample_rate, opts.seconds)
    } else {
        run_tui(metrics.clone(), shutdown.clone(), &in_name, &out_name)
    };

    // Shutdown
    shutdown.store(true, Ordering::SeqCst);
    drop(in_stream);
    drop(out_stream);
    let _ = analysis.join();

    result
}

fn run_debug(
    metrics: Arc<Mutex<Metrics>>,
    shutdown: Arc<AtomicBool>,
    in_name: &str,
    out_name: &str,
    sample_rate: u32,
    seconds: u32,
) -> Result<()> {
    println!("[debug] in='{}'  out='{}'  sr={} Hz", in_name, out_name, sample_rate);
    println!("[debug] {:>5} {:>10} {:>10} {:>10} {:>9} {:>8} {:>8} {:>8} {:>8}",
        "ping", "lat_ms", "avg_ms", "drift_ppm", "tone_hz",
        "src_pk", "dst_pk", "src_snr", "dst_snr");
    let started = Instant::now();
    let mut last_pings = 0u64;
    while !shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(250));
        let m = metrics.lock().unwrap().clone();
        if m.pings != last_pings {
            last_pings = m.pings;
            println!("[debug] {:>5} {:>10.3} {:>10.3} {:>+10.2} {:>9.0} {:>8.1} {:>8.1} {:>8.1} {:>8.1}",
                m.pings, m.last_latency_ms, m.avg_latency_ms, m.drift_ppm, m.active_tone_hz,
                m.src_peak_dbfs, m.dst_peak_dbfs, m.src_snr_db, m.dst_snr_db);
        }
        if seconds > 0 && started.elapsed().as_secs() >= seconds as u64 {
            shutdown.store(true, Ordering::SeqCst);
            break;
        }
    }
    Ok(())
}

fn run_transport(opts: LiveOpts) -> Result<()> {
    let transport_str = opts.transport.as_ref().unwrap().clone();
    let sr = opts.sample_rate;
    let cycle_len = (opts.ping_period * sr as f32) as usize;

    let cycles: Vec<PingCycle> = TONE_FREQS.iter()
        .map(|&f| build_ping_cycle(sr, opts.ping_period, f))
        .collect();
    let cycles = Arc::new(cycles);

    let wring = Arc::new(Mutex::new(WallClockRing::new(sr, 8.0)));
    let metrics = Arc::new(Mutex::new(Metrics {
        sample_rate: sr,
        in_channels: 2,
        min_latency_ms: f32::INFINITY,
        max_latency_ms: f32::NEG_INFINITY,
        ..Default::default()
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    let tone_index = Arc::new(AtomicU64::new(0));

    // Determine transport type and set up sender/receiver
    let is_srt = transport_str.starts_with("srt://");
    let (in_label, out_label, _children) = if is_srt {
        setup_srt_transport(&transport_str, sr, wring.clone(), cycles.clone(),
            tone_index.clone(), shutdown.clone(), cycle_len)?
    } else {
        setup_udp_transport(&transport_str, sr, wring.clone(), cycles.clone(),
            tone_index.clone(), shutdown.clone(), cycle_len)?
    };

    // Analysis thread
    let analysis_shutdown = shutdown.clone();
    let analysis_metrics = metrics.clone();
    let analysis_wring = wring.clone();
    let analysis_cycles = cycles.clone();
    let analysis_tone_idx = tone_index.clone();
    let analysis = thread::spawn(move || {
        transport_analysis_loop(
            analysis_shutdown, analysis_metrics, analysis_wring, analysis_cycles,
            analysis_tone_idx, opts.ping_period, sr,
        );
    });

    let result = if opts.debug {
        run_debug(metrics.clone(), shutdown.clone(), &in_label, &out_label, sr, opts.seconds)
    } else {
        run_tui(metrics.clone(), shutdown.clone(), &in_label, &out_label)
    };

    shutdown.store(true, Ordering::SeqCst);
    let _ = analysis.join();
    result
}

/// Holds child processes so they get killed on drop
struct ChildGuard(Vec<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        for c in &mut self.0 { let _ = c.kill(); }
    }
}

fn setup_udp_transport(
    transport_str: &str,
    sr: u32,
    wring: Arc<Mutex<WallClockRing>>,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    cycle_len: usize,
) -> Result<(String, String, ChildGuard)> {
    let addr_str = transport_str.strip_prefix("udp://").unwrap_or(transport_str);
    let addr: std::net::SocketAddr = addr_str.parse()
        .map_err(|e| anyhow!("invalid address '{}': {}", addr_str, e))?;

    let out_ring = Arc::new(Mutex::new(OutputRing::new(sr as usize * 4)));
    let recv_ring = Arc::new(Mutex::new(NetRecvRing::new(sr as usize * 4)));
    let _transport = TransportPair::new(addr, sr, out_ring.clone(), recv_ring.clone(), shutdown.clone())?;

    // Generator thread
    spawn_generator(sr, cycle_len, cycles, tone_index, shutdown.clone(), wring.clone(),
        GeneratorSink::UdpRing(out_ring));

    // Feeder thread
    let feed_sd = shutdown.clone();
    let feed_wr = wring.clone();
    thread::spawn(move || {
        while !feed_sd.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
            let data = {
                let mut rr = recv_ring.lock().unwrap();
                if rr.buf.is_empty() { continue; }
                rr.buf.drain(..).collect::<Vec<f32>>()
            };
            feed_wr.lock().unwrap().write(1, &data);
        }
    });

    Ok((format!("UDP ← {}", addr), format!("UDP → {}", addr), ChildGuard(vec![])))
}

fn setup_srt_transport(
    transport_str: &str,
    sr: u32,
    wring: Arc<Mutex<WallClockRing>>,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    cycle_len: usize,
) -> Result<(String, String, ChildGuard)> {
    // Parse srt://HOST:SEND_PORT[/RECV_PORT][?latency=MS]
    // Default recv port = send port + 1. Default SRT latency = 120ms.
    let stripped = transport_str.strip_prefix("srt://").unwrap_or(transport_str);
    let (addr_part, query) = stripped.split_once('?').unwrap_or((stripped, ""));
    let srt_latency_ms: u32 = query.split('&')
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            if k == "latency" { v.parse().ok() } else { None }
        })
        .unwrap_or(120);

    let parts: Vec<&str> = addr_part.splitn(3, ':').collect();
    let (host, send_port, recv_port) = match parts.len() {
        2 => {
            let p: u16 = parts[1].parse().map_err(|_| anyhow!("invalid port"))?;
            (parts[0], p, p + 1)
        }
        3 => {
            let p1: u16 = parts[1].parse().map_err(|_| anyhow!("invalid send port"))?;
            let p2: u16 = parts[2].parse().map_err(|_| anyhow!("invalid recv port"))?;
            (parts[0], p1, p2)
        }
        _ => return Err(anyhow!("expected srt://HOST:SEND_PORT[:RECV_PORT]")),
    };

    eprintln!("[srt] target={}  send_port={}  recv_port={}  srt_latency={}ms",
        host, send_port, recv_port, srt_latency_ms);

    // Sender: srt-live-transmit reads raw bytes from stdin → SRT
    // transtype=file allows arbitrary byte streams (not restricted to MPEG-TS)
    let send_url = format!("srt://{}:{}?mode=caller&transtype=file&latency={}",
        host, send_port, srt_latency_ms * 1000);
    eprintln!("[srt] sender: stdin → {}", send_url);
    let mut sender = Command::new("srt-live-transmit")
        .args(["file://con", &send_url])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to spawn srt-live-transmit sender: {}", e))?;

    // Start generator → pipe raw f32 bytes to sender's stdin
    let sender_stdin = sender.stdin.take().unwrap();
    spawn_generator(sr, cycle_len, cycles, tone_index, shutdown.clone(), wring.clone(),
        GeneratorSink::Pipe(Arc::new(Mutex::new(sender_stdin))));

    eprintln!("[srt] waiting for sender to connect...");
    thread::sleep(Duration::from_millis(2000));

    // Receiver: srt-live-transmit receives SRT → writes raw bytes to stdout
    let recv_url = format!("srt://{}:{}?mode=caller&transtype=file&latency={}",
        host, recv_port, srt_latency_ms * 1000);
    eprintln!("[srt] receiver: {} → stdout", recv_url);
    let mut receiver = Command::new("srt-live-transmit")
        .args([&recv_url, "file://con"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to spawn srt-live-transmit receiver: {}", e))?;

    // Feeder thread: reads ffmpeg receiver stdout → ch 1 of WallClockRing
    let receiver_stdout = receiver.stdout.take().unwrap();
    let feed_sd = shutdown.clone();
    let feed_wr = wring;
    thread::spawn(move || {
        let mut reader = receiver_stdout;
        let mut raw = vec![0u8; 32768];
        let mut total_fed: u64 = 0;
        eprintln!("[srt feed] feeder started, waiting for data...");
        while !feed_sd.load(Ordering::SeqCst) {
            match reader.read(&mut raw) {
                Ok(0) => {
                    eprintln!("[srt feed] EOF");
                    break;
                }
                Ok(n) => {
                    // Only process complete f32 samples
                    let usable = n - (n % 4);
                    let samples: Vec<f32> = raw[..usable].chunks_exact(4)
                        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .collect();
                    total_fed += samples.len() as u64;
                    if total_fed % (sr as u64 * 2) < samples.len() as u64 {
                        let pk = samples.iter().map(|x| x.abs()).fold(0.0_f32, f32::max);
                        eprintln!("[srt feed] {} samples total, chunk={}, peak={:.3}",
                            total_fed, samples.len(), pk);
                    }
                    feed_wr.lock().unwrap().write(1, &samples);
                }
                Err(e) => {
                    if !feed_sd.load(Ordering::SeqCst) {
                        eprintln!("[srt feed] read error: {}", e);
                    }
                    break;
                }
            }
        }
    });

    let in_label = format!("SRT ← {}:{}", host, recv_port);
    let out_label = format!("SRT → {}:{}", host, send_port);
    Ok((in_label, out_label, ChildGuard(vec![sender, receiver])))
}

enum GeneratorSink {
    UdpRing(Arc<Mutex<OutputRing>>),
    Pipe(Arc<Mutex<std::process::ChildStdin>>),
}

fn spawn_generator(
    sr: u32,
    cycle_len: usize,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    wring: Arc<Mutex<WallClockRing>>,
    sink: GeneratorSink,
) {
    thread::spawn(move || {
        let chunk = CHUNK_FRAMES;
        let chunk_dur = Duration::from_secs_f64(chunk as f64 / sr as f64);
        let mut frame: u64 = 0;
        while !shutdown.load(Ordering::SeqCst) {
            let cycle_id = frame / cycle_len as u64;
            tone_index.store(cycle_id, Ordering::Relaxed);
            let tone_idx = (cycle_id as usize) % cycles.len();
            let mut mono = Vec::with_capacity(chunk);
            for _ in 0..chunk {
                let pos = (frame % cycle_len as u64) as usize;
                mono.push(cycles[tone_idx].cycle[pos]);
                frame += 1;
            }
            wring.lock().unwrap().write(0, &mono);
            match &sink {
                GeneratorSink::UdpRing(r) => { r.lock().unwrap().push(&mono); }
                GeneratorSink::Pipe(p) => {
                    let bytes: Vec<u8> = mono.iter().flat_map(|s| s.to_le_bytes()).collect();
                    if let Err(_) = p.lock().unwrap().write_all(&bytes) {
                        if !shutdown.load(Ordering::SeqCst) {
                            eprintln!("[srt send] pipe write error");
                        }
                        break;
                    }
                }
            }
            thread::sleep(chunk_dur);
        }
    });
}

fn transport_analysis_loop(
    shutdown: Arc<AtomicBool>,
    metrics: Arc<Mutex<Metrics>>,
    wring: Arc<Mutex<WallClockRing>>,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    period_secs: f32,
    sample_rate: u32,
) {
    let mut planner = RealFftPlanner::<f32>::new();
    let cycle_len = (period_secs * sample_rate as f32) as usize;
    let template = &cycles[0].sweep_template;

    // Search window: 1.2 cycles — just enough to always contain exactly one sweep.
    // We read from an older region (with tail_margin of 1 cycle) so the body/tail
    // of any found sweep is also captured.
    let search_len = (1.2 * cycle_len as f32) as usize;
    let tail_margin = cycle_len;
    let total_read = search_len + tail_margin + template.len();

    let mut diff_history: VecDeque<(u64, i64)> = VecDeque::with_capacity(32);
    let mut last_processed_frame: i64 = -1;

    while !shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));

        let (src_full, dst_full) = {
            let r = wring.lock().unwrap();
            (r.read_window(0, total_read), r.read_window(1, total_read))
        };
        if src_full.len() < total_read { continue; }

        // xcorr region: oldest 'search_len + template' portion (skipping the tail margin)
        let xcorr_slice_len = (search_len + template.len() - 1).min(src_full.len() - tail_margin);
        let src_window = &src_full[..xcorr_slice_len];
        let dst_window = &dst_full[..xcorr_slice_len];

        let (src_lag, src_q) = xcorr_peak(template, src_window, &mut planner);
        let (dst_lag, dst_q) = xcorr_peak(template, dst_window, &mut planner);

        if src_q < 0.05 || dst_q < 0.05 { continue; }

        // Dedup by checking if src_lag maps to the same cycle as last time.
        // The global frame of this peak is approximately:
        let now_frame = {
            let r = wring.lock().unwrap();
            r.global_frame_now()
        };
        let src_global = now_frame.saturating_sub(total_read) + src_lag;
        let cycle_id = (src_global / cycle_len) as i64;
        if cycle_id == last_processed_frame { continue; }
        last_processed_frame = cycle_id;

        // Positive diff = echo arrived later in the wall-clock window → positive latency
        let mut diff = dst_lag as i64 - src_lag as i64;
        let cl = cycle_len as i64;
        while diff > cl / 2 { diff -= cl; }
        while diff < -cl / 2 { diff += cl; }
        let latency_ms = diff as f32 / sample_rate as f32 * 1000.0;

        diff_history.push_back((src_global as u64, diff));
        while diff_history.len() > 30 { diff_history.pop_front(); }
        let drift_ppm = compute_drift_ppm(&diff_history);

        let src_pk = peak(&src_full);
        let src_rm = rms(&src_full);
        let dst_pk = peak(&dst_full);
        let dst_rm = rms(&dst_full);

        let cyc = &cycles[0];
        let src_snr = compute_snr(&src_full, src_lag + cyc.body_start, cyc.body_len,
            src_lag + cyc.silence_tail_start, cyc.silence_tail_len);
        let dst_snr = compute_snr(&dst_full, dst_lag + cyc.body_start, cyc.body_len,
            dst_lag + cyc.silence_tail_start, cyc.silence_tail_len);

        let active_tone_idx = tone_index.load(Ordering::Relaxed) as usize % TONE_FREQS.len();

        let mut m = metrics.lock().unwrap();
        m.pings += 1;
        m.last_latency_ms = latency_ms;
        m.min_latency_ms = m.min_latency_ms.min(latency_ms);
        m.max_latency_ms = m.max_latency_ms.max(latency_ms);
        let n = m.pings as f32;
        m.avg_latency_ms += (latency_ms - m.avg_latency_ms) / n;
        m.drift_ppm = drift_ppm;
        m.src_peak_dbfs = db(src_pk);
        m.src_rms_dbfs = db(src_rm);
        m.dst_peak_dbfs = db(dst_pk);
        m.dst_rms_dbfs = db(dst_rm);
        m.src_snr_db = src_snr;
        m.dst_snr_db = dst_snr;
        m.active_tone_hz = TONE_FREQS[active_tone_idx];
        m.overruns = 0;
        m.history_latency.push_back(latency_ms);
        while m.history_latency.len() > HISTORY_LEN { m.history_latency.pop_front(); }
        m.last_update = Some(Instant::now());
    }
}

fn analysis_loop(
    shutdown: Arc<AtomicBool>,
    metrics: Arc<Mutex<Metrics>>,
    ring: Arc<Mutex<CaptureRing>>,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    period_secs: f32,
    sample_rate: u32,
    src_ch: u16,
    dst_ch: u16,
) {
    let mut planner = RealFftPlanner::<f32>::new();
    let cycle_len = (period_secs * sample_rate as f32) as usize;

    // Track diff history for drift slope
    let mut diff_history: VecDeque<(u64, i64)> = VecDeque::with_capacity(32); // (src_abs_frame, dst-src diff)
    let mut last_processed_cycle: i64 = -1;

    while !shutdown.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(150));

        // Snapshot rings
        let (start_frame_src, src_buf, _start_frame_dst, dst_buf, overruns) = {
            let r = ring.lock().unwrap();
            let (sf, sb) = r.snapshot(src_ch);
            let (df, db_) = r.snapshot(dst_ch);
            (sf, sb, df, db_, r.overruns)
        };

        // Use the shorter of the two channels so slicing is always safe.
        let buf_len = src_buf.len().min(dst_buf.len());
        if buf_len < cycle_len * 2 { continue; }

        let tail_margin = cycle_len;
        let search_len = (1.2 * cycle_len as f32) as usize;
        let template = &cycles[0].sweep_template;
        let needed = tail_margin + search_len + template.len();
        if buf_len < needed { continue; }

        let xcorr_end = buf_len - tail_margin;
        let xcorr_start = xcorr_end - search_len;
        let xcorr_slice_end = (xcorr_start + search_len + template.len() - 1).min(buf_len);
        let full_slice_end = (xcorr_start + search_len + tail_margin).min(buf_len);
        let src_window = &src_buf[xcorr_start..xcorr_slice_end];
        let dst_window = &dst_buf[xcorr_start..xcorr_slice_end];
        let src_full = &src_buf[xcorr_start..full_slice_end];
        let dst_full = &dst_buf[xcorr_start..full_slice_end];
        let src_search_start = xcorr_start;

        let (src_lag, src_q) = xcorr_peak(template, src_window, &mut planner);
        let (dst_lag, dst_q) = xcorr_peak(template, dst_window, &mut planner);

        // Quality threshold to reject noise spikes
        if src_q < 0.05 || dst_q < 0.05 { continue; }

        let src_abs = start_frame_src + src_search_start as u64 + src_lag as u64;
        let dst_abs = start_frame_src + src_search_start as u64 + dst_lag as u64;

        let cycle_id = (src_abs / cycle_len as u64) as i64;
        if cycle_id == last_processed_cycle { continue; }
        last_processed_cycle = cycle_id;

        // Wrap diff into [-cycle/2, +cycle/2] in case src and dst xcorr peaks landed on adjacent
        // cycles (routing latency is realistically << one cycle).
        let cl = cycle_len as i64;
        let mut diff = dst_abs as i64 - src_abs as i64;
        while diff > cl / 2 { diff -= cl; }
        while diff < -cl / 2 { diff += cl; }
        let latency_ms = diff as f32 / sample_rate as f32 * 1000.0;

        diff_history.push_back((src_abs, diff));
        while diff_history.len() > 30 { diff_history.pop_front(); }

        // Drift in ppm: linear fit of diff over src_abs frame index
        let drift_ppm = compute_drift_ppm(&diff_history);

        // Levels — measure over the last cycle worth in each channel
        let last_cycle_src = &src_buf[src_buf.len().saturating_sub(cycle_len)..];
        let last_cycle_dst = &dst_buf[dst_buf.len().saturating_sub(cycle_len)..];
        let src_pk = peak(last_cycle_src);
        let src_rm = rms(last_cycle_src);
        let dst_pk = peak(last_cycle_dst);
        let dst_rm = rms(last_cycle_dst);

        // SNR — use silence tail of the located cycle
        let cyc = &cycles[0];
        // tail is at end of cycle. Locate tail in src_buf:
        let src_tail_start = src_lag.checked_add(cyc.silence_tail_start).unwrap_or(0);
        let src_body_start = src_lag + cyc.body_start;
        let dst_tail_start = dst_lag.checked_add(cyc.silence_tail_start).unwrap_or(0);
        let dst_body_start = dst_lag + cyc.body_start;

        let src_snr = compute_snr(src_full, src_body_start, cyc.body_len, src_tail_start, cyc.silence_tail_len);
        let dst_snr = compute_snr(dst_full, dst_body_start, cyc.body_len, dst_tail_start, cyc.silence_tail_len);

        let active_tone_idx = tone_index.load(Ordering::Relaxed) as usize % TONE_FREQS.len();
        let active_tone = TONE_FREQS[active_tone_idx];

        let mut m = metrics.lock().unwrap();
        m.pings += 1;
        m.last_latency_ms = latency_ms;
        m.min_latency_ms = m.min_latency_ms.min(latency_ms);
        m.max_latency_ms = m.max_latency_ms.max(latency_ms);
        // Running mean
        let n = m.pings as f32;
        m.avg_latency_ms = m.avg_latency_ms + (latency_ms - m.avg_latency_ms) / n;
        m.drift_ppm = drift_ppm;
        m.src_peak_dbfs = db(src_pk);
        m.src_rms_dbfs = db(src_rm);
        m.dst_peak_dbfs = db(dst_pk);
        m.dst_rms_dbfs = db(dst_rm);
        m.src_snr_db = src_snr;
        m.dst_snr_db = dst_snr;
        m.active_tone_hz = active_tone;
        m.overruns = overruns;
        m.history_latency.push_back(latency_ms);
        while m.history_latency.len() > HISTORY_LEN { m.history_latency.pop_front(); }
        m.last_update = Some(Instant::now());
    }
}

fn compute_snr(window: &[f32], body_start: usize, body_len: usize, tail_start: usize, tail_len: usize) -> f32 {
    let body_end = (body_start + body_len).min(window.len());
    let tail_end = (tail_start + tail_len).min(window.len());
    if body_start >= body_end || tail_start >= tail_end { return 0.0; }
    let sig = rms(&window[body_start..body_end]);
    let noi = rms(&window[tail_start..tail_end]);
    20.0 * ((sig / (noi + 1e-9)).max(1e-9)).log10()
}

fn compute_drift_ppm(history: &VecDeque<(u64, i64)>) -> f32 {
    if history.len() < 3 { return 0.0; }
    // Linear regression of diff vs src_abs (frame index)
    let n = history.len() as f64;
    let xs: Vec<f64> = history.iter().map(|(x, _)| *x as f64).collect();
    let ys: Vec<f64> = history.iter().map(|(_, y)| *y as f64).collect();
    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;
    let mut num = 0.0; let mut den = 0.0;
    for i in 0..xs.len() {
        let dx = xs[i] - mean_x;
        num += dx * (ys[i] - mean_y);
        den += dx * dx;
    }
    if den == 0.0 { return 0.0; }
    let slope = num / den; // samples of diff per sample of src time
    (slope * 1_000_000.0) as f32
}

/// Synthesizes a 2-channel signal from a mono physical mic by inserting a delay on ch 1.
/// Used to validate the xcorr latency math without an aggregate device.
pub struct Simulator {
    delay: VecDeque<f32>,
    physical_channels: u16,
}

impl Simulator {
    fn new(delay_samples: usize, physical_channels: u16) -> Self {
        let delay = VecDeque::from(vec![0.0_f32; delay_samples]);
        Self { delay, physical_channels }
    }

    /// Convert physical interleaved input → synthesized 2-ch interleaved [src, dst].
    fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let pc = self.physical_channels as usize;
        let frames = input.len() / pc;
        let mut out = Vec::with_capacity(frames * 2);
        for f in 0..frames {
            // Use first physical channel as the source signal
            let s = input[f * pc];
            let delayed = self.delay.pop_front().unwrap_or(0.0);
            self.delay.push_back(s);
            out.push(s);       // ch 0 = source
            out.push(delayed); // ch 1 = delayed dest
        }
        out
    }
}

fn build_input_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    ring: Arc<Mutex<CaptureRing>>,
    sim: Option<Simulator>,
) -> Result<cpal::Stream> {
    let err_fn = |e| eprintln!("input stream error: {}", e);
    let sim = Arc::new(Mutex::new(sim));
    let push = move |samples: Vec<f32>, sim: &Arc<Mutex<Option<Simulator>>>, ring: &Arc<Mutex<CaptureRing>>| {
        let processed = match sim.lock().unwrap().as_mut() {
            Some(s) => s.process(&samples),
            None => samples,
        };
        ring.lock().unwrap().push_interleaved(&processed);
    };
    let stream = match fmt {
        SampleFormat::F32 => {
            let r = ring.clone();
            let s = sim.clone();
            let push = push.clone();
            dev.build_input_stream(cfg, move |data: &[f32], _| {
                push(data.to_vec(), &s, &r);
            }, err_fn, None)?
        }
        SampleFormat::I16 => {
            let r = ring.clone();
            let s = sim.clone();
            let push = push.clone();
            dev.build_input_stream(cfg, move |data: &[i16], _| {
                let v: Vec<f32> = data.iter().map(|&x| x as f32 / i16::MAX as f32).collect();
                push(v, &s, &r);
            }, err_fn, None)?
        }
        SampleFormat::I32 => {
            let r = ring.clone();
            let s = sim.clone();
            let push = push.clone();
            dev.build_input_stream(cfg, move |data: &[i32], _| {
                let v: Vec<f32> = data.iter().map(|&x| x as f32 / i32::MAX as f32).collect();
                push(v, &s, &r);
            }, err_fn, None)?
        }
        other => anyhow::bail!("unsupported input sample format: {:?}", other),
    };
    Ok(stream)
}

fn build_output_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    cycles: Arc<Vec<PingCycle>>,
    tone_index: Arc<AtomicU64>,
    out_frame_counter: Arc<AtomicU64>,
    out_channels: u16,
    cycle_len: usize,
) -> Result<cpal::Stream> {
    let err_fn = |e| eprintln!("output stream error: {}", e);
    let oc = out_channels as usize;

    macro_rules! make_cb {
        ($T:ty, $convert:expr) => {{
            let cycles = cycles.clone();
            let tone_index = tone_index.clone();
            let counter = out_frame_counter.clone();
            move |data: &mut [$T], _: &cpal::OutputCallbackInfo| {
                let frames = data.len() / oc;
                let start = counter.load(Ordering::Relaxed);
                for f in 0..frames {
                    let abs = start + f as u64;
                    let cycle_id = abs / cycle_len as u64;
                    let pos = (abs % cycle_len as u64) as usize;
                    if pos == 0 {
                        // advance tone selection at cycle start
                        tone_index.store(cycle_id, Ordering::Relaxed);
                    }
                    let tone_idx = (cycle_id as usize) % cycles.len();
                    let s = cycles[tone_idx].cycle[pos];
                    let v = $convert(s);
                    for ch in 0..oc {
                        data[f * oc + ch] = v;
                    }
                }
                counter.fetch_add(frames as u64, Ordering::Relaxed);
            }
        }};
    }

    let stream = match fmt {
        SampleFormat::F32 => dev.build_output_stream(cfg, make_cb!(f32, |s: f32| s), err_fn, None)?,
        SampleFormat::I16 => dev.build_output_stream(
            cfg,
            make_cb!(i16, |s: f32| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16),
            err_fn, None,
        )?,
        SampleFormat::I32 => dev.build_output_stream(
            cfg,
            make_cb!(i32, |s: f32| (s.clamp(-1.0, 1.0) * i32::MAX as f32) as i32),
            err_fn, None,
        )?,
        other => anyhow::bail!("unsupported output sample format: {:?}", other),
    };
    Ok(stream)
}

fn run_tui(
    metrics: Arc<Mutex<Metrics>>,
    shutdown: Arc<AtomicBool>,
    in_name: &str,
    out_name: &str,
) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let started = Instant::now();
    let result = tui_loop(&mut terminal, metrics, shutdown.clone(), in_name, out_name, started);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn tui_loop<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    metrics: Arc<Mutex<Metrics>>,
    shutdown: Arc<AtomicBool>,
    in_name: &str,
    out_name: &str,
    started: Instant,
) -> Result<()> {
    loop {
        if shutdown.load(Ordering::SeqCst) { break; }
        terminal.draw(|f| draw(f, &metrics, in_name, out_name, started))?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    match k.code {
                        KeyCode::Char('q') | KeyCode::Esc => {
                            shutdown.store(true, Ordering::SeqCst);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

fn draw(f: &mut ratatui::Frame, metrics: &Arc<Mutex<Metrics>>, in_name: &str, out_name: &str, started: Instant) {
    let m = metrics.lock().unwrap().clone();

    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),  // header
            Constraint::Length(9),  // metrics
            Constraint::Length(8),  // levels
            Constraint::Min(6),     // sparkline
            Constraint::Length(2),  // footer
        ])
        .split(area);

    let header_text = vec![
        Line::from(vec![Span::styled("soundcheck — live", Style::default().add_modifier(Modifier::BOLD))]),
        Line::from(vec![
            Span::raw("input:  "),
            Span::styled(in_name, Style::default().fg(Color::Cyan)),
            Span::raw(format!("   {} ch @ {} Hz", m.in_channels, m.sample_rate)),
        ]),
        Line::from(vec![
            Span::raw("output: "),
            Span::styled(out_name, Style::default().fg(Color::Cyan)),
            Span::raw(format!("   uptime {:>3}s   pings {}", started.elapsed().as_secs(), m.pings)),
        ]),
    ];
    f.render_widget(Paragraph::new(header_text).block(Block::default().borders(Borders::BOTTOM)), chunks[0]);

    let lat_text = if m.pings == 0 {
        vec![Line::from(Span::styled("waiting for first ping…", Style::default().fg(Color::Yellow)))]
    } else {
        vec![
            metric_line("latency (last)", format!("{:>8.3} ms", m.last_latency_ms), Color::Green),
            metric_line("latency (avg)", format!("{:>8.3} ms", m.avg_latency_ms), Color::Green),
            metric_line("latency (min/max)", format!("{:>8.3} / {:.3} ms", m.min_latency_ms, m.max_latency_ms), Color::Green),
            metric_line("drift", format!("{:>+8.2} ppm", m.drift_ppm), drift_color(m.drift_ppm)),
            metric_line("active tone", format!("{:>8.0} Hz", m.active_tone_hz), Color::Magenta),
            metric_line("ring overruns", format!("{:>8}", m.overruns), if m.overruns > 0 {Color::Red} else {Color::DarkGray}),
            metric_line("SNR src / dst", format!("{:>8.1} / {:.1} dB", m.src_snr_db, m.dst_snr_db), Color::Blue),
        ]
    };
    f.render_widget(
        Paragraph::new(lat_text).block(Block::default().title(" metrics ").borders(Borders::ALL)),
        chunks[1],
    );

    // Levels
    let lv = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Length(3)])
        .split(chunks[2]);
    f.render_widget(level_gauge("source (ch loopback)", m.src_peak_dbfs, m.src_rms_dbfs), lv[0]);
    f.render_widget(level_gauge("destination (ch return)", m.dst_peak_dbfs, m.dst_rms_dbfs), lv[1]);

    // Sparkline of latency
    let data: Vec<u64> = m.history_latency.iter().map(|v| ((*v).max(0.0) * 100.0) as u64).collect();
    f.render_widget(
        Sparkline::default()
            .block(Block::default().title(" latency history (×0.01ms) ").borders(Borders::ALL))
            .data(&data)
            .style(Style::default().fg(Color::Green)),
        chunks[3],
    );

    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("q", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::raw(" quit"),
        ])).block(Block::default().borders(Borders::TOP)),
        chunks[4],
    );
}

fn metric_line(label: &str, value: String, color: Color) -> Line<'_> {
    Line::from(vec![
        Span::raw(format!("  {:<20}", label)),
        Span::styled(value, Style::default().fg(color).add_modifier(Modifier::BOLD)),
    ])
}

fn drift_color(ppm: f32) -> Color {
    let a = ppm.abs();
    if a < 5.0 { Color::Green } else if a < 50.0 { Color::Yellow } else { Color::Red }
}

fn level_gauge<'a>(label: &'a str, peak_db: f32, rms_db: f32) -> Gauge<'a> {
    // Map dBFS [-60, 0] to [0, 100]
    let pct = (((peak_db + 60.0) / 60.0).clamp(0.0, 1.0) * 100.0) as u16;
    let color = if peak_db > -1.0 { Color::Red } else if peak_db > -6.0 { Color::Yellow } else { Color::Green };
    Gauge::default()
        .block(Block::default().title(format!(" {} ", label)).borders(Borders::ALL))
        .gauge_style(Style::default().fg(color))
        .percent(pct)
        .label(format!("peak {:>6.1} dBFS    rms {:>6.1} dBFS", peak_db, rms_db))
}

