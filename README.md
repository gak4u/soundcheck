# soundcheck

**Real-time audio latency, drift, and quality measurement.**

Soundcheck is a single-binary CLI tool that measures how audio changes as it travels through a signal path — whether that's a local loopback cable, a broadcast IP transport (SRT, UDP), an analog chain, or anything in between.

It works by playing a carefully designed test signal, capturing what comes back, and using FFT-based cross-correlation to extract sample-accurate latency, clock drift, signal-to-noise ratio, and level metrics — all displayed live in a terminal dashboard.

```
┌────────────────────────────────────────────────────────────────┐
│ soundcheck — live                                              │
│ input:  Aggregate Device   2 ch @ 48000 Hz                     │
│ output: USB Audio Interface   uptime  47s   pings 23           │
├─ metrics ──────────────────────────────────────────────────────┤
│  latency (last)          25.021 ms                             │
│  latency (avg)           25.018 ms                             │
│  latency (min/max)       24.979 / 25.062 ms                   │
│  drift                     +0.12 ppm                           │
│  active tone               1000 Hz                             │
│  ring overruns                0                                │
│  SNR src / dst            68.2 / 41.7 dB                       │
├────────────────────────────────────────────────────────────────┤
│ ┌ source (ch loopback) ────────────────────────────────────┐   │
│ │███████████████████░░░░░ peak -3.1 dBFS  rms -12.4 dBFS  │   │
│ └──────────────────────────────────────────────────────────┘   │
│ ┌ destination (ch return) ─────────────────────────────────┐   │
│ │█████████████░░░░░░░░░░░ peak -8.3 dBFS  rms -18.1 dBFS  │   │
│ └──────────────────────────────────────────────────────────┘   │
│ ┌ latency history (×0.01ms) ──────────────────────────────┐   │
│ │▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂▂▃▂ │   │
│ └──────────────────────────────────────────────────────────┘   │
├────────────────────────────────────────────────────────────────┤
│ q quit                                                         │
└────────────────────────────────────────────────────────────────┘
```

## Why this exists

Broadcast engineers, AoIP integrators, and audio developers need to answer questions like:

- "What's the end-to-end latency of our SRT contribution link?"
- "Is there clock drift between our AES67 sender and receiver?"
- "How much quality do we lose through this codec chain?"
- "Did that firmware update change our device's round-trip latency?"

Existing tools are either expensive rack-mount boxes, Windows-only GUIs, or require complex measurement rigs. Soundcheck is a free, open-source, single binary that runs on macOS and Linux, measures over the terminal, and works with any audio interface or network transport.

## Features

- **Sample-accurate latency** via FFT cross-correlation of a log-sine sweep (20.8 µs resolution at 48 kHz)
- **Clock drift detection** via linear regression over successive pings (resolves ~0.1 ppm)
- **Live TUI dashboard** with latency sparkline, per-channel level meters, SNR readout
- **Network transport testing** — built-in UDP echo server and SRT support via `srt-live-transmit`
- **Simulated delay** mode for validating measurements without external hardware
- **Pipeline testing** — `inject` embeds the test signal as a virtual audio source; `capture` detects it at the far end of any production chain (OBS, SRT, RTMP, WebRTC, etc.)
- **Virtual audio device** — auto-creates a PipeWire/PulseAudio source on Linux; detects BlackHole/Loopback on macOS
- **Reference signal generator** — log sweep + pink noise + stepped sine tones as a 24-bit WAV
- **Cross-platform** — macOS (CoreAudio) and Linux (ALSA)

## Quick start

```bash
# Build from source
git clone https://github.com/AniruddhaGawali/soundcheck.git
cd soundcheck
cargo build --release
cp target/release/soundcheck /usr/local/bin/

# List audio devices
soundcheck devices

# Validate the measurement engine (no hardware needed)
soundcheck live --simulate-delay-ms 25 --debug --seconds 10
# → should print "25.000 ms" on every ping

# Measure network round-trip via UDP
soundcheck serve --listen 0.0.0.0:4010          # on the remote host
soundcheck live --transport udp://REMOTE:4010    # on your machine

# Test an entire production pipeline (OBS → RTMP → player)
soundcheck inject                                # source: creates virtual audio device
soundcheck capture --seconds 30                  # far end: detects pings, reports stats
```

## How it works

### The test signal

Soundcheck generates a repeating 2-second "ping cycle":

```
 ┌─────────┐ ┌──────────────────────────────────────────┐ ┌───────┐
 │  sweep   │ │  pink noise + sine tone (rotating freq)  │ │silence│
 │  50 ms   │ │              ~1.8 s                      │ │100 ms │
 └─────────┘ └──────────────────────────────────────────┘ └───────┘
 ◄────────────────── 2.0 s (configurable) ──────────────────────────►
```

**Sweep** — A 50 ms logarithmic chirp from 1 kHz to 16 kHz. This is the "sync marker." Cross-correlating it with the captured signal gives a sharp peak whose position is the latency, accurate to one sample (20.8 µs at 48 kHz).

**Body** — Pink noise mixed with a pure sine tone. The tone frequency rotates through 250, 500, 1k, 2k, 5k Hz across successive cycles, enabling per-band quality assessment. Pink noise provides broadband SNR measurement.

**Silence tail** — 100 ms of silence at the end of each cycle for noise-floor measurement.

### Measurement architecture

```
                    ┌─────────────┐
                    │  Generator   │ produces ping cycles
                    └──────┬──────┘
                           │
              ┌────────────┴────────────┐
              │                         │
    ┌─────────▼─────────┐   ┌──────────▼──────────┐
    │  Output device /   │   │  Ring buffer ch 0    │
    │  UDP sender /      │   │  (source reference)  │
    │  SRT transmit      │   │                      │
    └─────────┬──────────┘   └──────────┬───────────┘
              │                         │
        [routing path]                  │
        analog / IP / etc               │
              │                         │
    ┌─────────▼──────────┐              │
    │  Input device /    │              │
    │  UDP receiver /    │              │
    │  SRT receive       │              │
    └─────────┬──────────┘              │
              │                         │
    ┌─────────▼──────────┐   ┌──────────▼───────────┐
    │  Ring buffer ch 1   │   │  Analysis thread     │
    │  (destination)      │──►│  • FFT cross-corr    │
    │                     │   │  • drift regression   │
    └─────────────────────┘   │  • SNR, levels       │
                              └──────────┬───────────┘
                                         │
                              ┌──────────▼───────────┐
                              │  TUI dashboard       │
                              │  or --debug stdout   │
                              └──────────────────────┘
```

### Cross-correlation

The sweep template (known) is cross-correlated against the captured audio using real-valued FFT:

```
R[k] = IFFT( FFT(captured_window) × conj(FFT(sweep_template)) )
latency_samples = argmax(R)
latency_ms = latency_samples / sample_rate × 1000
```

The analysis runs every 200 ms. Each iteration searches a 1.2-cycle window for the most recent sweep peak in both the source and destination channels. The difference in peak positions is the routing-path latency.

### Drift measurement

Over successive pings, the latency-difference history is fit with linear regression:

```
drift_ppm = slope(diff vs. src_frame_index) × 1,000,000
```

If the destination clock runs 1 ppm fast, it gains 1 sample per million source samples — visible as a steady increase in the diff. With 30 pings over 60 seconds, drift down to ~0.1 ppm is detectable.

## Usage

### `soundcheck devices`

Lists all audio input and output devices with their channel counts, sample rates, and formats.

```
$ soundcheck devices
host: CoreAudio

== input devices ==
  USB Audio Interface (default)
    default: 2 ch @ 48000 Hz, F32
    supported: 2 ch, 44100-96000 Hz, F32
  MacBook Pro Microphone
    default: 1 ch @ 48000 Hz, F32

== output devices ==
  USB Audio Interface (default)
    default: 2 ch @ 48000 Hz, F32
```

### `soundcheck live`

The main measurement mode. Opens a TUI dashboard (or `--debug` for line-by-line output).

**Local loopback with an aggregate device:**
```bash
# macOS: create an Aggregate Device in Audio MIDI Setup combining
# your output loopback (e.g. BlackHole) and your input return.
soundcheck live --input "Aggregate" --source-channel 0 --dest-channel 1
```

**Network round-trip via UDP echo:**
```bash
# On the remote machine:
soundcheck serve --listen 0.0.0.0:4010

# On your machine:
soundcheck live --transport udp://192.168.1.100:4010
```

**Network round-trip via SRT:**
```bash
# On the remote machine (requires srt-live-transmit):
srt-live-transmit \
  'srt://:4020?mode=listener&transtype=file&latency=120000' \
  'srt://:4021?mode=listener&transtype=file&latency=120000'

# On your machine (requires srt-live-transmit):
soundcheck live --transport "srt://REMOTE:4020:4021?latency=120"
```

**Validate the measurement math (no hardware):**
```bash
soundcheck live --simulate-delay-ms 42 --debug --seconds 10
```

**All options:**
```
soundcheck live [OPTIONS]

Options:
    --input <NAME>            Input device (substring match)
    --output-device <NAME>    Output device (substring match)
    --sample-rate <HZ>        Sample rate [default: 48000]
    --ping-period <SECS>      Seconds per measurement cycle [default: 2.0]
    --source-channel <N>      Input channel for source loopback [default: 0]
    --dest-channel <N>        Input channel for destination return [default: 1]
    --transport <URL>         Network transport: udp://HOST:PORT or srt://HOST:SEND:RECV
    --simulate-delay-ms <MS>  Synthesize delayed ch1 from mono mic (test mode)
    --allow-same-channel      Allow source == dest channel (acoustic loopback)
    --debug                   Print to stdout instead of TUI
    --seconds <N>             Exit after N seconds (debug mode)
```

### `soundcheck inject` + `soundcheck capture`

**End-to-end pipeline testing.** Inject embeds the test signal into your production chain; capture detects it at the far end.

```
┌──────────────┐    ┌───────────┐    ┌─────────┐    ┌─────────────────┐
│  soundcheck  │    │  OBS /    │    │  RTMP /  │    │  soundcheck     │
│  inject      │───►│  vMix /   │───►│  SRT /   │───►│  capture        │
│  (virtual    │    │  ffmpeg   │    │  HLS /   │    │  (detects pings │
│   audio src) │    │           │    │  WebRTC  │    │   reports stats)│
└──────────────┘    └───────────┘    └─────────┘    └─────────────────┘
```

**Source side:**
```bash
# Creates a virtual audio device (Linux) or uses a loopback driver (macOS).
# Select "Soundcheck Test Signal" as audio input in OBS/vMix/ffmpeg.
soundcheck inject

# Or target a specific output device:
soundcheck inject --device "BlackHole 2ch"
```

**Receiving side (can be a different machine):**
```bash
# Listens on the default input, detects sweep pings, reports stats.
soundcheck capture --seconds 30

# Example output:
#   ping  interval_ms    jitter_ms    drift_ppm  peak_dBFS   rms_dBFS
#   ---------------------------------------------------------------
#      1            —            —            —      -12.3      -24.1
#      2     2000.142            —            —      -12.1      -23.8
#      3     1999.876            —            —      -12.2      -23.9
#      4     2000.284        0.168       +71.00      -12.1      -24.0
#
#   captured 4 pings in 8.0s
#     mean interval:  2000.101 ms (expected 2000.0 ms)
#     jitter (1-sigma): 0.168 ms
#     drift:          +50.33 ppm
```

**What capture measures (without clock sync):**
- Ping arrival rate and detection reliability
- Inter-ping interval stability (jitter)
- Clock drift between source and destination
- Signal level degradation through the chain
- Whether the test signal survives encoding/transport/decoding

**Virtual device support:**
- **Linux**: automatically creates a PipeWire or PulseAudio virtual source
- **macOS**: detects BlackHole, Loopback, or Soundflower (`brew install blackhole-2ch`)

### `soundcheck generate`

Produces a reference WAV file for offline workflows:

```bash
soundcheck generate -o reference.wav --sample-rate 48000
# Writes reference.wav (24-bit, mono) and reference.meta.json
```

The generated signal contains:
- 0.5 s silence
- 5 s logarithmic sweep (30 Hz — 20 kHz)
- 0.5 s silence
- 10 s pink noise
- 0.5 s silence
- 7 × 1 s stepped sine tones (100, 250, 500, 1k, 2k, 5k, 10k Hz)
- 0.5 s silence

### `soundcheck serve`

A minimal UDP echo server — receives audio packets and bounces them back:

```bash
soundcheck serve --listen 0.0.0.0:4010
```

Deploy this on any remote machine to test round-trip latency. The binary is statically linked — just `scp` it over and run.

### `soundcheck record`

Captures audio while optionally playing a reference signal:

```bash
soundcheck record --play reference.wav --output capture.wav --duration 30
```

## Transport modes

### Local (aggregate device)

The cleanest measurement path. Use a macOS Aggregate Device or JACK on Linux to combine the output-loopback and destination-return into a single multi-channel input. Both channels share one clock, so measured drift is purely from the routing path.

### UDP echo server

A custom protocol optimized for latency measurement:
- 10 ms chunks (480 samples at 48 kHz), 1934 bytes per packet
- Sequence numbers and timestamps for loss/reorder detection
- The echo server adds <0.1 ms (kernel UDP turnaround)

Typical results for Tailscale VPN to AWS:
```
ICMP RTT:     5.2 ms
Audio RTT:   ~10 ms (5 ms network + 5 ms chunk processing)
```

### SRT (Secure Reliable Transport)

Uses `srt-live-transmit` (from the [SRT project](https://github.com/Haivision/srt)) to relay audio over SRT with configurable latency buffer:

```
soundcheck → srt-live-transmit → [network] → srt-live-transmit relay → [network] → srt-live-transmit → soundcheck
```

The `transtype=file` mode sends raw audio bytes over SRT. This avoids MPEG-TS container overhead and codec artifacts at the cost of SRT's live-mode packet pacing.

**Requirements:** `srt-live-transmit` installed on both the local machine and the relay. On macOS: `brew install srt`. On Ubuntu: `apt install srt-tools`.

## Resolution and accuracy

| Metric | Resolution | Notes |
|--------|-----------|-------|
| Latency | 1 sample = 20.8 µs @ 48 kHz | Integer-sample resolution; sub-sample interpolation planned |
| Drift | ~0.1 ppm | With 30+ pings; improves with longer observation |
| SNR | ~0.1 dB | RMS ratio of signal body vs. silence tail |
| Levels | 0.01 dBFS | Peak and RMS, per channel |

The measurement is **differential** — it compares the destination channel against the source channel on the same input clock. This cancels OS audio buffer jitter and gives pure routing-path latency.

## Building from source

**Requirements:**
- Rust 1.70+ (`rustup` recommended)
- macOS: Xcode command-line tools (for CoreAudio)
- Linux: `libasound2-dev` and `pkg-config`

```bash
git clone https://github.com/AniruddhaGawali/soundcheck.git
cd soundcheck
cargo build --release
# Binary at target/release/soundcheck
```

**Cross-compile for Linux (from macOS):**
```bash
# Install cross-compilation toolchain
cargo install cross
cross build --release --target x86_64-unknown-linux-gnu
```

## Architecture

```
src/
├── main.rs        CLI entry point (clap)
├── live.rs        Real-time measurement engine + TUI
│                  • PingCycle generator
│                  • CaptureRing / WallClockRing buffers
│                  • FFT cross-correlation (xcorr_peak)
│                  • Drift regression
│                  • Transport setup (UDP / SRT)
│                  • ratatui dashboard
├── inject.rs      Virtual-device test signal injection
├── capture.rs     Standalone receiver — ping detection + stats
├── vdev.rs        Virtual audio device setup (PipeWire / PulseAudio / macOS)
├── transport.rs   UDP packet format + echo server + TransportPair
├── signal.rs      Reference signal generation (sweep, pink, tones)
├── devices.rs     cpal device enumeration
├── record.rs      Offline play-and-capture
├── analyze.rs     Offline analysis (stub — future)
└── wav.rs         WAV I/O helpers (hound wrapper)
```

**Key design decisions:**
- **Differential measurement** — both source and destination arrive on the same input device clock, eliminating OS latency from the measurement
- **Sweep-based sync** — log chirps have excellent autocorrelation properties with high time-bandwidth product
- **Wall-clock ring** — for network transports, a circular buffer indexed by `Instant::now()` lets the analysis see the true time-of-flight rather than just sample-count offsets
- **No encoding for network tests** — raw f32 PCM over UDP/SRT avoids codec latency artifacts contaminating the measurement
- **Inject/capture separation** — source and receiver are independent binaries (same executable, different subcommands) that work across machines without shared state

## Roadmap

- [ ] Sub-sample interpolation (parabolic peak fit) for ~2 µs resolution
- [ ] THD+N measurement on stepped sine tones
- [ ] Frequency response extraction via sweep deconvolution
- [ ] Record-to-WAV toggle in live mode (`r` key)
- [ ] HTML report export
- [ ] SRT live-mode (MPEG-TS + AAC) for broadcast-realistic measurements
- [ ] JACK transport support on Linux
- [ ] Glitch/dropout detection via short-window RMS discontinuity

## License

MIT
