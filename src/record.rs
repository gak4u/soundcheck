//! Simultaneous play-and-record for offline capture.
//!
//! Plays a reference WAV through the output device while recording the input
//! device to a multi-channel WAV file. The resulting capture can be analyzed
//! offline by the `analyze` module.

use crate::{devices, wav};
use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use crossbeam_channel::{bounded, Receiver, Sender};
use hound::{WavSpec, WavWriter};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct RecordOpts {
    pub play: Option<PathBuf>,
    pub output: PathBuf,
    pub input: Option<String>,
    pub output_device: Option<String>,
    pub duration: Option<f32>,
    pub sample_rate: Option<u32>,
}

pub fn run(opts: RecordOpts) -> Result<()> {
    let in_dev = devices::find_input(opts.input.as_deref())?;
    let in_default = in_dev.default_input_config()?;
    let in_name = in_dev.name().unwrap_or_else(|_| "?".into());

    let in_channels = in_default.channels();
    let in_sample_rate = opts.sample_rate.unwrap_or(in_default.sample_rate().0);
    let in_format = in_default.sample_format();
    let in_config = StreamConfig {
        channels: in_channels,
        sample_rate: cpal::SampleRate(in_sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    println!(
        "input: '{}' — {} ch @ {} Hz, {:?}",
        in_name, in_channels, in_sample_rate, in_format
    );

    // Load reference for playback (if any)
    let play_data = match &opts.play {
        Some(p) => Some(wav::read_wav(p)?),
        None => None,
    };

    // Compute duration: explicit > play length + 2s tail > error
    let duration_secs = match (opts.duration, &play_data) {
        (Some(d), _) => d,
        (None, Some(pd)) => pd.frames() as f32 / pd.sample_rate as f32 + 2.0,
        (None, None) => return Err(anyhow!("must supply --duration when not playing a reference")),
    };

    // Capture pipeline: callback → channel → writer thread
    let (tx, rx): (Sender<Vec<f32>>, Receiver<Vec<f32>>) = bounded(256);
    let in_stream = build_input_stream(&in_dev, &in_config, in_format, tx)?;

    // Writer thread: drains rx into multi-channel WAV
    let writer_path = opts.output.clone();
    let writer = thread::spawn(move || -> Result<usize> {
        let spec = WavSpec {
            channels: in_channels,
            sample_rate: in_sample_rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = WavWriter::create(&writer_path, spec)?;
        let scale = (1i32 << 23) as f32 - 1.0;
        let mut total = 0usize;
        for chunk in rx.iter() {
            for s in chunk {
                let c = s.clamp(-1.0, 1.0);
                w.write_sample((c * scale) as i32)?;
                total += 1;
            }
        }
        w.finalize()?;
        Ok(total)
    });

    // Optional output stream
    let _out_stream = if let Some(pd) = play_data {
        let out_dev = devices::find_output(opts.output_device.as_deref())?;
        let out_default = out_dev.default_output_config()?;
        let out_name = out_dev.name().unwrap_or_else(|_| "?".into());
        let out_channels = out_default.channels();
        let out_sr = out_default.sample_rate().0;
        let out_format = out_default.sample_format();
        let out_config = StreamConfig {
            channels: out_channels,
            sample_rate: cpal::SampleRate(out_sr),
            buffer_size: cpal::BufferSize::Default,
        };
        println!(
            "output: '{}' — {} ch @ {} Hz, {:?}",
            out_name, out_channels, out_sr, out_format
        );
        if pd.sample_rate != out_sr {
            eprintln!(
                "WARNING: reference is {} Hz but output device is {} Hz — playback will be pitch-shifted",
                pd.sample_rate, out_sr
            );
        }
        let stream = build_output_stream(&out_dev, &out_config, out_format, pd.samples, pd.channels, out_channels)?;
        Some(stream)
    } else {
        None
    };

    println!("recording for {:.2}s → {}", duration_secs, opts.output.display());
    in_stream.play()?;
    if let Some(s) = &_out_stream { s.play()?; }

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs_f32(duration_secs) {
        thread::sleep(Duration::from_millis(50));
    }

    drop(in_stream);
    drop(_out_stream);
    // Closing the input stream stops callbacks. tx is dropped when in_stream's callback closure is dropped.
    let total = writer.join().map_err(|_| anyhow!("writer panicked"))??;
    println!("captured {} samples ({:.2}s)", total, total as f32 / (in_sample_rate as f32 * in_channels as f32));
    Ok(())
}

fn build_input_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    tx: Sender<Vec<f32>>,
) -> Result<cpal::Stream> {
    let err_fn = |e| eprintln!("input stream error: {}", e);
    let stream = match fmt {
        SampleFormat::F32 => dev.build_input_stream(
            cfg,
            move |data: &[f32], _| { let _ = tx.send(data.to_vec()); },
            err_fn, None,
        )?,
        SampleFormat::I16 => dev.build_input_stream(
            cfg,
            move |data: &[i16], _| {
                let v: Vec<f32> = data.iter().map(|&s| s as f32 / i16::MAX as f32).collect();
                let _ = tx.send(v);
            },
            err_fn, None,
        )?,
        SampleFormat::I32 => dev.build_input_stream(
            cfg,
            move |data: &[i32], _| {
                let v: Vec<f32> = data.iter().map(|&s| s as f32 / i32::MAX as f32).collect();
                let _ = tx.send(v);
            },
            err_fn, None,
        )?,
        other => anyhow::bail!("unsupported input sample format: {:?}", other),
    };
    Ok(stream)
}

fn build_output_stream(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    fmt: SampleFormat,
    ref_samples: Vec<f32>, // mono
    ref_channels: u16,
    out_channels: u16,
) -> Result<cpal::Stream> {
    // We treat ref_samples as mono if ref_channels == 1; otherwise we mix to mono.
    let mono = if ref_channels == 1 {
        ref_samples
    } else {
        let n = ref_samples.len() / ref_channels as usize;
        let mut m = Vec::with_capacity(n);
        for i in 0..n {
            let mut acc = 0.0_f32;
            for c in 0..ref_channels as usize {
                acc += ref_samples[i * ref_channels as usize + c];
            }
            m.push(acc / ref_channels as f32);
        }
        m
    };
    let cursor = Arc::new(Mutex::new(0usize));
    let buf = Arc::new(mono);

    let err_fn = |e| eprintln!("output stream error: {}", e);
    let oc = out_channels as usize;
    macro_rules! make_cb {
        ($T:ty, $convert:expr) => {{
            let cursor = cursor.clone();
            let buf = buf.clone();
            move |data: &mut [$T], _: &cpal::OutputCallbackInfo| {
                let mut c = cursor.lock().unwrap();
                let frames = data.len() / oc;
                for f in 0..frames {
                    let s = if *c < buf.len() { buf[*c] } else { 0.0 };
                    *c += 1;
                    let v = $convert(s);
                    for ch in 0..oc {
                        data[f * oc + ch] = v;
                    }
                }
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
