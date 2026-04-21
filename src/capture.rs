//! Standalone capture and analysis for the far end of a pipeline.
//!
//! Listens on an audio input device, detects the soundcheck test signal's
//! sweep pings, and reports latency (relative to the ping period), drift,
//! SNR, and quality metrics. This command works independently from the
//! source — it only needs to hear the test signal arriving.
//!
//! Because the capture side has no direct reference to the generator's clock,
//! it measures *relative* latency: the jitter of ping arrival times against
//! the expected period. For *absolute* end-to-end latency you would need
//! NTP-synced clocks or a two-way measurement (see `soundcheck live`).
//!
//! What it CAN tell you without clock sync:
//! - Ping detection rate (are pings arriving?)
//! - Inter-ping interval stability (drift / jitter)
//! - Signal level and SNR (quality degradation through the chain)
//! - Whether the signal survives the pipeline at all

use crate::devices;
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use crossbeam_channel::{bounded, Receiver, Sender};
use realfft::{num_complex::Complex32, RealFftPlanner};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::time::{Duration, Instant};

const SWEEP_MS: f32 = 50.0;
const SWEEP_F1: f32 = 1_000.0;
const SWEEP_F2: f32 = 16_000.0;

pub struct CaptureOpts {
    pub input: Option<String>,
    pub sample_rate: u32,
    pub ping_period: f32,
    pub channel: u16,
    pub seconds: u32,
}

pub fn run(opts: CaptureOpts) -> Result<()> {
    let dev = devices::find_input(opts.input.as_deref())?;
    let dev_name = dev.name().unwrap_or_else(|_| "?".into());
    let in_default = dev.default_input_config()?;
    let in_channels = in_default.channels();
    let in_format = in_default.sample_format();

    if opts.channel >= in_channels {
        return Err(anyhow!(
            "device '{}' has {} channels, but --channel {} requested",
            dev_name, in_channels, opts.channel
        ));
    }

    let cfg = StreamConfig {
        channels: in_channels,
        sample_rate: cpal::SampleRate(opts.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let sr = opts.sample_rate;
    let cycle_len = (opts.ping_period * sr as f32) as usize;

    // Build the sweep template (must match inject side).
    let template = build_sweep_template(sr);

    println!("capturing from '{}' ch {} @ {} Hz", dev_name, opts.channel, sr);
    println!("listening for {:.0} ms sweep pings, {:.1}s cycle period",
        SWEEP_MS, opts.ping_period);
    println!();

    // Audio callback → channel → analysis loop
    let (tx, rx): (Sender<Vec<f32>>, Receiver<Vec<f32>>) = bounded(256);
    let ch_idx = opts.channel;
    let ch_count = in_channels;
    let stream = build_input_stream(&dev, &cfg, in_format, tx, ch_idx, ch_count)?;
    stream.play()?;

    run_analysis(rx, &template, sr, cycle_len, opts.seconds)?;

    drop(stream);
    Ok(())
}

fn build_sweep_template(sr: u32) -> Vec<f32> {
    let srf = sr as f32;
    let sweep_len = (SWEEP_MS / 1000.0 * srf) as usize;
    let t_total = sweep_len as f32 / srf;
    let k = (SWEEP_F2 / SWEEP_F1).ln();
    let fade = (0.005 * srf) as usize;
    let mut sweep = vec![0.0_f32; sweep_len];
    for i in 0..sweep_len {
        let t = i as f32 / srf;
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
    sweep
}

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

    let mut prod: Vec<Complex32> = w_spec.iter().zip(t_spec.iter())
        .map(|(w, t)| w * t.conj())
        .collect();
    let mut out = vec![0.0_f32; n];
    ifft.process(&mut prod, &mut out).unwrap();

    let valid = window.len().saturating_sub(template.len()) + 1;
    let mut best = 0usize;
    let mut best_val = f32::MIN;
    for i in 0..valid {
        if out[i] > best_val { best_val = out[i]; best = i; }
    }
    let t_energy: f32 = template.iter().map(|x| x * x).sum::<f32>().sqrt();
    let w_slice = &window[best..best + template.len()];
    let w_energy: f32 = w_slice.iter().map(|x| x * x).sum::<f32>().sqrt();
    let denom = t_energy * w_energy + 1e-12;
    (best, best_val / (n as f32 * denom))
}

fn rms(s: &[f32]) -> f32 {
    if s.is_empty() { return 0.0; }
    (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt()
}

fn peak_abs(s: &[f32]) -> f32 {
    s.iter().map(|x| x.abs()).fold(0.0_f32, f32::max)
}

fn db(x: f32) -> f32 { 20.0 * x.max(1e-9).log10() }

fn run_analysis(
    rx: Receiver<Vec<f32>>,
    template: &[f32],
    sr: u32,
    cycle_len: usize,
    max_seconds: u32,
) -> Result<()> {
    let mut planner = RealFftPlanner::<f32>::new();
    let mut ring: VecDeque<f32> = VecDeque::with_capacity(sr as usize * 6);
    let capacity = sr as usize * 6;
    let search_len = (1.2 * cycle_len as f32) as usize;

    let mut ping_count = 0u64;
    let mut last_ping_wall: Option<Instant> = None;
    let mut interval_history: VecDeque<f32> = VecDeque::with_capacity(60);
    let mut last_peak_pos: Option<usize> = None;
    let started = Instant::now();

    println!("{:>6} {:>12} {:>12} {:>12} {:>10} {:>10}",
        "ping", "interval_ms", "jitter_ms", "drift_ppm", "peak_dBFS", "rms_dBFS");
    println!("{}", "-".repeat(72));

    let mut last_analysis = Instant::now();
    let analysis_interval = Duration::from_millis(200);

    loop {
        // Drain incoming audio into ring buffer.
        while let Ok(chunk) = rx.try_recv() {
            for &s in &chunk {
                if ring.len() >= capacity { ring.pop_front(); }
                ring.push_back(s);
            }
        }

        // Throttle analysis to run every ~500ms.
        if last_analysis.elapsed() < analysis_interval {
            std::thread::sleep(Duration::from_millis(20));
            if max_seconds > 0 && started.elapsed().as_secs() >= max_seconds as u64 { break; }
            continue;
        }
        last_analysis = Instant::now();

        if ring.len() < search_len + template.len() { continue; }

        // Search for sweep in the most recent search_len + template_len samples.
        let window_start = ring.len() - search_len - template.len() + 1;
        let window: Vec<f32> = ring.range(window_start..).copied().collect();
        let (lag, quality) = xcorr_peak(template, &window, &mut planner);

        if quality < 0.02 { continue; }

        // Absolute position in the ring.
        let abs_pos = window_start + lag;

        // Dedup: pings are expected ~cycle_len apart. Reject if too close to last.
        // Use 80% of cycle_len as the minimum gap to handle jitter.
        let min_gap = (cycle_len as f32 * 0.8) as usize;
        if last_peak_pos.map(|p| abs_pos.abs_diff(p) < min_gap).unwrap_or(false) {
            continue;
        }
        last_peak_pos = Some(abs_pos);
        ping_count += 1;

        let now = Instant::now();

        // Level measurement (over the search window).
        let pk = peak_abs(&window);
        let rm = rms(&window);

        // Inter-ping interval.
        let interval_ms = last_ping_wall
            .map(|prev| now.duration_since(prev).as_secs_f32() * 1000.0);
        last_ping_wall = Some(now);

        if let Some(iv) = interval_ms {
            interval_history.push_back(iv);
            while interval_history.len() > 30 { interval_history.pop_front(); }
        }

        // Jitter: stddev of interval.
        let jitter_ms = if interval_history.len() >= 3 {
            let mean = interval_history.iter().sum::<f32>() / interval_history.len() as f32;
            let var = interval_history.iter().map(|x| (x - mean).powi(2)).sum::<f32>()
                / interval_history.len() as f32;
            var.sqrt()
        } else { 0.0 };

        // Drift: (mean_interval - expected_interval) / expected_interval * 1e6.
        let expected_ms = cycle_len as f32 / sr as f32 * 1000.0;
        let drift_ppm = if interval_history.len() >= 3 {
            let mean = interval_history.iter().sum::<f32>() / interval_history.len() as f32;
            (mean - expected_ms) / expected_ms * 1_000_000.0
        } else { 0.0 };

        println!("{:>6} {:>12} {:>12} {:>12} {:>10} {:>10}",
            ping_count,
            interval_ms.map(|v| format!("{:.3}", v)).unwrap_or_else(|| "—".into()),
            if jitter_ms > 0.0 { format!("{:.3}", jitter_ms) } else { "—".into() },
            if drift_ppm.abs() > 0.0 { format!("{:+.2}", drift_ppm) } else { "—".into() },
            format!("{:.1}", db(pk)),
            format!("{:.1}", db(rm)),
        );

        if max_seconds > 0 && started.elapsed().as_secs() >= max_seconds as u64 {
            break;
        }
    }

    println!();
    println!("captured {} pings in {:.1}s", ping_count, started.elapsed().as_secs_f32());
    if interval_history.len() >= 3 {
        let mean = interval_history.iter().sum::<f32>() / interval_history.len() as f32;
        let jitter: f32 = {
            let var = interval_history.iter().map(|x| (x - mean).powi(2)).sum::<f32>()
                / interval_history.len() as f32;
            var.sqrt()
        };
        let expected_ms = cycle_len as f32 / sr as f32 * 1000.0;
        let drift = (mean - expected_ms) / expected_ms * 1_000_000.0;
        println!("  mean interval:  {:.3} ms (expected {:.1} ms)", mean, expected_ms);
        println!("  jitter (1-sigma): {:.3} ms", jitter);
        println!("  drift:          {:+.2} ppm", drift);
    }
    Ok(())
}

fn build_input_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    tx: Sender<Vec<f32>>,
    target_ch: u16,
    total_ch: u16,
) -> Result<cpal::Stream> {
    let err_fn = |e| eprintln!("input error: {}", e);
    let tc = target_ch as usize;
    let nc = total_ch as usize;

    // Extract just the target channel from interleaved input.
    macro_rules! make_cb {
        ($T:ty, $conv:expr) => {{
            let tx = tx.clone();
            move |data: &[$T], _| {
                let mono: Vec<f32> = data.chunks(nc)
                    .map(|frame| $conv(frame[tc]))
                    .collect();
                let _ = tx.send(mono);
            }
        }};
    }

    let stream = match fmt {
        SampleFormat::F32 => dev.build_input_stream(cfg,
            make_cb!(f32, |s: f32| s), err_fn, None)?,
        SampleFormat::I16 => dev.build_input_stream(cfg,
            make_cb!(i16, |s: i16| s as f32 / i16::MAX as f32), err_fn, None)?,
        SampleFormat::I32 => dev.build_input_stream(cfg,
            make_cb!(i32, |s: i32| s as f32 / i32::MAX as f32), err_fn, None)?,
        other => return Err(anyhow!("unsupported format: {:?}", other)),
    };
    Ok(stream)
}
