//! Signal generation for reference test files.
//!
//! Produces a composite WAV containing:
//! - A Farina-style logarithmic sine sweep (30 Hz -- 20 kHz) for impulse-response measurement.
//! - Paul Kellet pink noise for broadband SNR and spectral-balance analysis.
//! - Stepped sine tones at discrete frequencies for per-band gain and distortion checks.
//!
//! Each section is separated by silence and described in a companion `.meta.json` file
//! (`ReferenceMeta` / `Section`) which the offline analyzer can use to slice the capture.

use crate::wav;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::path::Path;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Section {
    pub kind: String,        // "silence" | "sweep" | "pink" | "tone"
    pub start_sample: usize,
    pub length: usize,
    pub freq_start: Option<f32>,
    pub freq_end: Option<f32>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ReferenceMeta {
    pub sample_rate: u32,
    pub total_samples: usize,
    pub sections: Vec<Section>,
}

const SWEEP_F1: f32 = 30.0;
const SWEEP_F2: f32 = 20_000.0;
const TONE_FREQS: &[f32] = &[100.0, 250.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0];
const PEAK: f32 = 0.7;
const SILENCE_SECS: f32 = 0.5;

pub fn generate_reference(
    path: &Path,
    sample_rate: u32,
    sweep_secs: f32,
    pink_secs: f32,
    tone_secs: f32,
) -> Result<()> {
    let sr = sample_rate as f32;
    let silence_n = (SILENCE_SECS * sr) as usize;
    let sweep_n = (sweep_secs * sr) as usize;
    let pink_n = (pink_secs * sr) as usize;
    let tone_n = (tone_secs * sr) as usize;

    let mut samples: Vec<f32> = Vec::new();
    let mut sections: Vec<Section> = Vec::new();

    push_silence(&mut samples, &mut sections, silence_n);
    push_sweep(&mut samples, &mut sections, sweep_n, sample_rate);
    push_silence(&mut samples, &mut sections, silence_n);
    push_pink(&mut samples, &mut sections, pink_n);
    push_silence(&mut samples, &mut sections, silence_n);
    for &f in TONE_FREQS {
        push_tone(&mut samples, &mut sections, tone_n, sample_rate, f);
    }
    push_silence(&mut samples, &mut sections, silence_n);

    wav::write_mono_24bit(path, sample_rate, &samples)?;

    let meta = ReferenceMeta {
        sample_rate,
        total_samples: samples.len(),
        sections,
    };
    let meta_path = path.with_extension("meta.json");
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;

    println!(
        "wrote {} ({:.2}s, {} samples) and {}",
        path.display(),
        samples.len() as f32 / sr,
        samples.len(),
        meta_path.display()
    );
    Ok(())
}

fn push_silence(out: &mut Vec<f32>, secs: &mut Vec<Section>, n: usize) {
    let start = out.len();
    out.extend(std::iter::repeat(0.0).take(n));
    secs.push(Section {
        kind: "silence".into(),
        start_sample: start,
        length: n,
        freq_start: None,
        freq_end: None,
    });
}

/// Farina-style logarithmic sine sweep, with raised-cosine fades to avoid clicks.
fn push_sweep(out: &mut Vec<f32>, secs: &mut Vec<Section>, n: usize, sr: u32) {
    let start = out.len();
    let t_total = n as f32 / sr as f32;
    let f1 = SWEEP_F1;
    let f2 = SWEEP_F2;
    let k = (f2 / f1).ln();
    let fade = (0.01 * sr as f32) as usize; // 10ms fade

    for i in 0..n {
        let t = i as f32 / sr as f32;
        let phase = 2.0 * PI * f1 * t_total / k * ((t / t_total * k).exp() - 1.0);
        let mut s = phase.sin() * PEAK;
        if i < fade {
            let w = 0.5 * (1.0 - ((PI * i as f32) / fade as f32).cos());
            s *= w;
        } else if i > n - fade {
            let j = n - i;
            let w = 0.5 * (1.0 - ((PI * j as f32) / fade as f32).cos());
            s *= w;
        }
        out.push(s);
    }

    secs.push(Section {
        kind: "sweep".into(),
        start_sample: start,
        length: n,
        freq_start: Some(f1),
        freq_end: Some(f2),
    });
}

/// Paul Kellet's economy pink-noise filter, normalized to ~PEAK.
fn push_pink(out: &mut Vec<f32>, secs: &mut Vec<Section>, n: usize) {
    let start = out.len();
    let mut rng = SimpleRng::new(0xC0FFEE);
    let mut b0 = 0.0_f32;
    let mut b1 = 0.0_f32;
    let mut b2 = 0.0_f32;
    for _ in 0..n {
        let white = rng.uniform();
        b0 = 0.99765 * b0 + white * 0.0990460;
        b1 = 0.96300 * b1 + white * 0.2965164;
        b2 = 0.57000 * b2 + white * 1.0526913;
        let pink = b0 + b1 + b2 + white * 0.1848;
        out.push((pink * 0.11) * PEAK);
    }
    secs.push(Section {
        kind: "pink".into(),
        start_sample: start,
        length: n,
        freq_start: None,
        freq_end: None,
    });
}

fn push_tone(out: &mut Vec<f32>, secs: &mut Vec<Section>, n: usize, sr: u32, freq: f32) {
    let start = out.len();
    let fade = (0.005 * sr as f32) as usize;
    for i in 0..n {
        let t = i as f32 / sr as f32;
        let mut s = (2.0 * PI * freq * t).sin() * PEAK;
        if i < fade {
            s *= i as f32 / fade as f32;
        } else if i > n - fade {
            s *= (n - i) as f32 / fade as f32;
        }
        out.push(s);
    }
    secs.push(Section {
        kind: "tone".into(),
        start_sample: start,
        length: n,
        freq_start: Some(freq),
        freq_end: Some(freq),
    });
}

/// Tiny xorshift32 — deterministic, good-enough white noise.
struct SimpleRng(u32);
impl SimpleRng {
    fn new(seed: u32) -> Self { Self(seed) }
    fn uniform(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13; x ^= x >> 17; x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

#[allow(dead_code)]
pub fn read_meta(reference_path: &Path) -> Result<ReferenceMeta> {
    let p = reference_path.with_extension("meta.json");
    let s = std::fs::read_to_string(&p)?;
    Ok(serde_json::from_str(&s)?)
}
