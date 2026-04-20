//! Inject test signal into a virtual audio device.
//!
//! Creates (or finds) a virtual audio source on the system and continuously
//! plays the soundcheck test signal through it. Other applications (OBS, vMix,
//! ffmpeg, browsers) can select this virtual device as their audio input,
//! embedding the test signal into their production pipeline.
//!
//! At the far end of the pipeline, `soundcheck capture` detects the sweep
//! pings and measures end-to-end latency through the entire chain.

use crate::devices;
use crate::vdev;
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use std::f32::consts::PI;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const TONE_FREQS: &[f32] = &[250.0, 500.0, 1_000.0, 2_000.0, 5_000.0];
const SWEEP_MS: f32 = 50.0;
const SWEEP_F1: f32 = 1_000.0;
const SWEEP_F2: f32 = 16_000.0;
const SILENCE_TAIL_MS: f32 = 100.0;

pub struct InjectOpts {
    pub device: Option<String>,
    pub sample_rate: u32,
    pub ping_period: f32,
    pub channels: u16,
}

pub fn run(opts: InjectOpts) -> Result<()> {
    let (dev, _vdev) = if let Some(ref name) = opts.device {
        (devices::find_output(Some(name))?, None)
    } else {
        match vdev::setup(opts.sample_rate, opts.channels) {
            Ok(vd) => {
                let dev = devices::find_output(Some(&vd.device_name))?;
                (dev, Some(vd))
            }
            Err(e) => {
                eprintln!("[inject] virtual device: {}", e);
                eprintln!("[inject] using default output device instead.");
                (devices::find_output(None)?, None)
            }
        }
    };

    let dev_name = dev.name().unwrap_or_else(|_| "?".into());
    let out_default = dev.default_output_config()?;
    let out_channels = out_default.channels();
    let out_format = out_default.sample_format();
    let cfg = StreamConfig {
        channels: out_channels,
        sample_rate: cpal::SampleRate(opts.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let sr = opts.sample_rate;
    let cycle_len = (opts.ping_period * sr as f32) as usize;
    let cycles: Arc<Vec<Vec<f32>>> = Arc::new(
        TONE_FREQS.iter().map(|&f| build_cycle(sr, cycle_len, f)).collect()
    );

    let counter = Arc::new(AtomicU64::new(0));
    let stream = build_stream(&dev, &cfg, out_format, cycles, counter.clone(), out_channels, cycle_len)?;
    stream.play()?;

    println!("injecting test signal into '{}'", dev_name);
    println!("  {} ch @ {} Hz, {:.1}s ping cycle", out_channels, sr, opts.ping_period);
    println!("  sweep: {}–{} Hz, tones: {:?}", SWEEP_F1 as u32, SWEEP_F2 as u32, TONE_FREQS);
    println!();
    println!("select '{}' as audio input in your streaming/encoding app.", dev_name);
    println!("run 'soundcheck capture' on the receiving end to measure latency.");
    println!("press Ctrl-C to stop.");

    // Park the main thread. Ctrl-C terminates the process; the audio stream
    // stops when the cpal Stream is dropped. On Linux, the VirtualDevice Drop
    // impl unloads the PipeWire/PulseAudio module.
    loop {
        thread::sleep(Duration::from_secs(1));
        let frames = counter.load(Ordering::Relaxed);
        let secs = frames as f64 / sr as f64;
        eprint!("\r  {:.0}s elapsed, {} pings sent", secs, frames / cycle_len as u64);
    }
}

fn build_cycle(sr: u32, cycle_len: usize, tone_hz: f32) -> Vec<f32> {
    let srf = sr as f32;
    let sweep_len = (SWEEP_MS / 1000.0 * srf) as usize;
    let silence_tail_len = (SILENCE_TAIL_MS / 1000.0 * srf) as usize;
    let body_start = sweep_len + (0.05 * srf) as usize;
    let silence_tail_start = cycle_len.saturating_sub(silence_tail_len);
    let body_len = silence_tail_start.saturating_sub(body_start);

    let mut cycle = vec![0.0_f32; cycle_len];

    // Sweep (log chirp with raised-cosine fades)
    let t_total = sweep_len as f32 / srf;
    let k = (SWEEP_F2 / SWEEP_F1).ln();
    let fade = (0.005 * srf) as usize;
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
        cycle[i] = s;
    }

    // Body: pink noise + sine tone
    let mut rng = 0x12345678_u32;
    let (mut b0, mut b1, mut b2) = (0.0_f32, 0.0_f32, 0.0_f32);
    let body_fade = (0.01 * srf) as usize;
    for i in 0..body_len {
        rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5;
        let white = (rng as f32 / u32::MAX as f32) * 2.0 - 1.0;
        b0 = 0.99765 * b0 + white * 0.0990460;
        b1 = 0.96300 * b1 + white * 0.2965164;
        b2 = 0.57000 * b2 + white * 1.0526913;
        let pink = (b0 + b1 + b2 + white * 0.1848) * 0.11;
        let t = i as f32 / srf;
        let tone = (2.0 * PI * tone_hz * t).sin();
        let mut s = pink * 0.25 + tone * 0.35;
        if i < body_fade { s *= i as f32 / body_fade as f32; }
        else if i + body_fade > body_len { s *= (body_len - i) as f32 / body_fade as f32; }
        cycle[body_start + i] = s;
    }

    cycle
}

fn build_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    cycles: Arc<Vec<Vec<f32>>>,
    counter: Arc<AtomicU64>,
    out_channels: u16,
    cycle_len: usize,
) -> Result<cpal::Stream> {
    let oc = out_channels as usize;
    let err_fn = |e| eprintln!("output error: {}", e);

    macro_rules! make_cb {
        ($T:ty, $conv:expr) => {{
            let cycles = cycles.clone();
            let counter = counter.clone();
            move |data: &mut [$T], _: &cpal::OutputCallbackInfo| {
                let frames = data.len() / oc;
                let start = counter.load(Ordering::Relaxed);
                for f in 0..frames {
                    let abs = start + f as u64;
                    let cid = (abs / cycle_len as u64) as usize;
                    let pos = (abs % cycle_len as u64) as usize;
                    let s = cycles[cid % cycles.len()][pos];
                    let v = $conv(s);
                    for ch in 0..oc { data[f * oc + ch] = v; }
                }
                counter.fetch_add(frames as u64, Ordering::Relaxed);
            }
        }};
    }

    let stream = match fmt {
        SampleFormat::F32 => dev.build_output_stream(cfg, make_cb!(f32, |s: f32| s), err_fn, None)?,
        SampleFormat::I16 => dev.build_output_stream(cfg,
            make_cb!(i16, |s: f32| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16), err_fn, None)?,
        SampleFormat::I32 => dev.build_output_stream(cfg,
            make_cb!(i32, |s: f32| (s.clamp(-1.0, 1.0) * i32::MAX as f32) as i32), err_fn, None)?,
        other => return Err(anyhow!("unsupported format: {:?}", other)),
    };
    Ok(stream)
}
