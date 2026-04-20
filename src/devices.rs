//! Audio device enumeration and selection helpers.
//!
//! Lists available CPAL input/output devices with their supported configurations
//! and provides lookup-by-name used by the `live` and `record` subcommands.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait};

pub fn list() -> Result<()> {
    let host = cpal::default_host();
    println!("host: {:?}", host.id());

    let default_in = host.default_input_device().and_then(|d| d.name().ok());
    let default_out = host.default_output_device().and_then(|d| d.name().ok());

    println!("\n== input devices ==");
    for d in host.input_devices()? {
        let name = d.name().unwrap_or_else(|_| "<unknown>".into());
        let marker = if Some(&name) == default_in.as_ref() { " (default)" } else { "" };
        println!("  {}{}", name, marker);
        if let Ok(cfg) = d.default_input_config() {
            println!("    default: {} ch @ {} Hz, {:?}",
                cfg.channels(), cfg.sample_rate().0, cfg.sample_format());
        }
        if let Ok(cfgs) = d.supported_input_configs() {
            for c in cfgs.take(6) {
                println!("    supported: {} ch, {}-{} Hz, {:?}",
                    c.channels(), c.min_sample_rate().0, c.max_sample_rate().0, c.sample_format());
            }
        }
    }

    println!("\n== output devices ==");
    for d in host.output_devices()? {
        let name = d.name().unwrap_or_else(|_| "<unknown>".into());
        let marker = if Some(&name) == default_out.as_ref() { " (default)" } else { "" };
        println!("  {}{}", name, marker);
        if let Ok(cfg) = d.default_output_config() {
            println!("    default: {} ch @ {} Hz, {:?}",
                cfg.channels(), cfg.sample_rate().0, cfg.sample_format());
        }
    }

    Ok(())
}

pub fn find_input(name_substr: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    if let Some(needle) = name_substr {
        let needle_lc = needle.to_lowercase();
        for d in host.input_devices()? {
            if d.name().map(|n| n.to_lowercase().contains(&needle_lc)).unwrap_or(false) {
                return Ok(d);
            }
        }
        anyhow::bail!("no input device matching '{}'", needle);
    }
    host.default_input_device().ok_or_else(|| anyhow::anyhow!("no default input device"))
}

pub fn find_output(name_substr: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    if let Some(needle) = name_substr {
        let needle_lc = needle.to_lowercase();
        for d in host.output_devices()? {
            if d.name().map(|n| n.to_lowercase().contains(&needle_lc)).unwrap_or(false) {
                return Ok(d);
            }
        }
        anyhow::bail!("no output device matching '{}'", needle);
    }
    host.default_output_device().ok_or_else(|| anyhow::anyhow!("no default output device"))
}
