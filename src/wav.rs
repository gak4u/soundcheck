//! WAV file reading and writing utilities.
//!
//! Provides 24-bit mono writing (for reference signal generation) and generic
//! multi-channel reading (for offline capture analysis).

use anyhow::{anyhow, Result};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use std::path::Path;

pub fn write_mono_24bit(path: &Path, sample_rate: u32, samples: &[f32]) -> Result<()> {
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 24,
        sample_format: SampleFormat::Int,
    };
    let mut w = WavWriter::create(path, spec)?;
    let scale = (1i32 << 23) as f32 - 1.0;
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        w.write_sample((clamped * scale) as i32)?;
    }
    w.finalize()?;
    Ok(())
}

pub struct WavData {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>, // interleaved
}

impl WavData {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels as usize
    }

    #[allow(dead_code)]
    pub fn channel(&self, idx: u16) -> Vec<f32> {
        let ch = self.channels as usize;
        let i = idx as usize;
        self.samples.iter().skip(i).step_by(ch).copied().collect()
    }
}

pub fn read_wav(path: &Path) -> Result<WavData> {
    let mut r = WavReader::open(path)?;
    let spec = r.spec();
    let samples: Vec<f32> = match spec.sample_format {
        SampleFormat::Float => r.samples::<f32>().collect::<Result<Vec<_>, _>>()?,
        SampleFormat::Int => {
            let max = ((1i64 << (spec.bits_per_sample - 1)) - 1) as f32;
            r.samples::<i32>()
                .map(|s| s.map(|v| v as f32 / max))
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    if samples.is_empty() {
        return Err(anyhow!("empty WAV: {}", path.display()));
    }
    Ok(WavData {
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        samples,
    })
}
