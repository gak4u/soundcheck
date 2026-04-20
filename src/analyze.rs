//! Offline analysis of recorded captures against the reference signal.
//!
//! This is a stub for future implementation. The intended workflow is:
//! generate a reference signal, record it through the system under test with
//! the `record` subcommand, then run this analyzer to extract latency,
//! frequency response, distortion, and SNR metrics.

use anyhow::Result;
use std::path::Path;

pub fn run(
    _reference: &Path,
    _capture: &Path,
    _source_channel: u16,
    _dest_channel: u16,
    _out_dir: &Path,
) -> Result<()> {
    anyhow::bail!("offline analyze not yet implemented — see `live` mode")
}
