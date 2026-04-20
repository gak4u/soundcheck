//! Virtual audio device creation and management.
//!
//! On Linux, creates a PipeWire or PulseAudio virtual source that appears as a
//! real audio input device to other applications. On macOS, detects an installed
//! loopback driver (BlackHole, Loopback.app) or guides the user to install one.
//!
//! The virtual device is used by `soundcheck inject` to feed test signal into
//! a production pipeline (OBS, vMix, ffmpeg, etc.).

use anyhow::{anyhow, Result};
use std::process::Command;

/// Describes a virtual audio device that was created or found.
pub struct VirtualDevice {
    /// The device name as it appears to CPAL / the system audio API.
    pub device_name: String,
    /// How the device was obtained.
    pub method: VdevMethod,
    /// If we created a PipeWire/PulseAudio module, the module ID for cleanup.
    pub module_id: Option<u32>,
}

#[allow(dead_code)]
pub enum VdevMethod {
    /// We created a PipeWire virtual source.
    PipeWire,
    /// We created a PulseAudio null-sink + monitor.
    PulseAudio,
    /// Found an existing loopback driver on macOS.
    ExistingDriver,
}

impl Drop for VirtualDevice {
    fn drop(&mut self) {
        if let Some(id) = self.module_id {
            match self.method {
                VdevMethod::PulseAudio => {
                    let _ = Command::new("pactl")
                        .args(["unload-module", &id.to_string()])
                        .output();
                    eprintln!("[vdev] unloaded PulseAudio module {}", id);
                }
                VdevMethod::PipeWire => {
                    let _ = Command::new("pw-cli")
                        .args(["destroy", &id.to_string()])
                        .output();
                    eprintln!("[vdev] destroyed PipeWire node {}", id);
                }
                _ => {}
            }
        }
    }
}

#[allow(dead_code)]
const VDEV_NAME: &str = "Soundcheck Test Signal";

/// Create or find a virtual audio output device.
/// On Linux: creates a PipeWire or PulseAudio virtual source.
/// On macOS: looks for BlackHole or similar loopback drivers.
pub fn setup(_sample_rate: u32, _channels: u16) -> Result<VirtualDevice> {
    #[cfg(target_os = "linux")]
    {
        setup_linux(sample_rate, channels)
    }
    #[cfg(target_os = "macos")]
    {
        setup_macos()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (sample_rate, channels);
        Err(anyhow!("virtual device not supported on this platform"))
    }
}

#[cfg(target_os = "linux")]
fn setup_linux(sample_rate: u32, channels: u16) -> Result<VirtualDevice> {
    // Try PipeWire first (modern Linux), fall back to PulseAudio.
    if which("pw-loopback") {
        setup_pipewire(sample_rate, channels)
    } else if which("pactl") {
        setup_pulseaudio(sample_rate, channels)
    } else {
        Err(anyhow!(
            "neither PipeWire nor PulseAudio found. Install pipewire or pulseaudio."
        ))
    }
}

#[cfg(target_os = "linux")]
fn setup_pipewire(sample_rate: u32, channels: u16) -> Result<VirtualDevice> {
    // Create a PipeWire virtual source using pw-loopback.
    // This creates a device that appears as both a sink (we write to) and a source (apps read from).
    let output = Command::new("pw-cli")
        .args([
            "create-node",
            "adapter",
            &format!(
                "{{ factory.name=support.null-audio-sink \
                   node.name={} \
                   media.class=Audio/Source/Virtual \
                   object.linger=false \
                   audio.position=[FL FR] \
                   audio.rate={} \
                   audio.channels={} \
                   node.description=\"{}\" }}",
                VDEV_NAME.replace(' ', "_"),
                sample_rate,
                channels,
                VDEV_NAME,
            ),
        ])
        .output()
        .map_err(|e| anyhow!("failed to run pw-cli: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("pw-cli create-node failed: {}", stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let node_id: u32 = stdout
        .trim()
        .split_whitespace()
        .last()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    eprintln!("[vdev] created PipeWire virtual source '{}' (node {})", VDEV_NAME, node_id);

    Ok(VirtualDevice {
        device_name: VDEV_NAME.to_string(),
        method: VdevMethod::PipeWire,
        module_id: if node_id > 0 { Some(node_id) } else { None },
    })
}

#[cfg(target_os = "linux")]
fn setup_pulseaudio(sample_rate: u32, channels: u16) -> Result<VirtualDevice> {
    // Create a PulseAudio null-sink. Its .monitor source acts as a virtual input.
    let sink_name = VDEV_NAME.replace(' ', "_");
    let output = Command::new("pactl")
        .args([
            "load-module",
            "module-null-sink",
            &format!("sink_name={}", sink_name),
            &format!("sink_properties=device.description=\"{}\"", VDEV_NAME),
            &format!("rate={}", sample_rate),
            &format!("channels={}", channels),
            "format=float32le",
        ])
        .output()
        .map_err(|e| anyhow!("failed to run pactl: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("pactl load-module failed: {}", stderr));
    }

    let module_id: u32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);

    // The monitor source name is "<sink_name>.monitor"
    let monitor_name = format!("{}.monitor", sink_name);
    eprintln!(
        "[vdev] created PulseAudio null-sink '{}' (module {}, monitor: {})",
        VDEV_NAME, module_id, monitor_name
    );

    Ok(VirtualDevice {
        device_name: monitor_name,
        method: VdevMethod::PulseAudio,
        module_id: if module_id > 0 { Some(module_id) } else { None },
    })
}

#[cfg(target_os = "macos")]
fn setup_macos() -> Result<VirtualDevice> {
    // On macOS we can't create a virtual audio device from user-space without a HAL plugin.
    // Look for common loopback drivers and guide the user.
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::default_host();
    let loopback_names = ["BlackHole", "Loopback Audio", "Soundflower", "VB-Cable"];

    for device in host.output_devices()? {
        if let Ok(name) = device.name() {
            for &needle in &loopback_names {
                if name.to_lowercase().contains(&needle.to_lowercase()) {
                    eprintln!("[vdev] found existing loopback driver: '{}'", name);
                    eprintln!("[vdev] soundcheck will play the test signal to this device.");
                    eprintln!("[vdev] select '{}' as audio input in your streaming app.", name);
                    return Ok(VirtualDevice {
                        device_name: name,
                        method: VdevMethod::ExistingDriver,
                        module_id: None,
                    });
                }
            }
        }
    }

    Err(anyhow!(
        "no loopback audio driver found.\n\n\
         Install one of:\n\
         - BlackHole (free, open-source): brew install blackhole-2ch\n\
         - Loopback by Rogue Amoeba (paid)\n\
         - Soundflower (legacy)\n\n\
         After installing, re-run this command."
    ))
}

#[allow(dead_code)]
fn which(cmd: &str) -> bool {
    Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
