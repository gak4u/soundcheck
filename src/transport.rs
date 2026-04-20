//! UDP network transport for remote audio measurement.
//!
//! Packet format: 4-byte LE sequence number, 8-byte LE timestamp (sample offset),
//! 2-byte LE sample count, then `count` little-endian f32 samples (up to
//! `CHUNK_FRAMES` per packet). The echo-server (`serve`) receives packets and
//! immediately retransmits them back to the sender, enabling round-trip latency
//! measurement over a real network path without requiring a loopback cable.

use anyhow::Result;
use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const CHUNK_FRAMES: usize = 480;
const HEADER_SIZE: usize = 14;
const MAX_PACKET: usize = HEADER_SIZE + CHUNK_FRAMES * 4;

fn encode_packet(seq: u32, timestamp: u64, samples: &[f32]) -> Vec<u8> {
    let count = samples.len().min(CHUNK_FRAMES) as u16;
    let mut buf = Vec::with_capacity(HEADER_SIZE + count as usize * 4);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(&timestamp.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    for &s in &samples[..count as usize] {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

fn decode_packet(buf: &[u8]) -> Option<(u32, u64, Vec<f32>)> {
    if buf.len() < HEADER_SIZE { return None; }
    let seq = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let ts = u64::from_le_bytes(buf[4..12].try_into().ok()?);
    let count = u16::from_le_bytes(buf[12..14].try_into().ok()?) as usize;
    if buf.len() < HEADER_SIZE + count * 4 { return None; }
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let off = HEADER_SIZE + i * 4;
        let s = f32::from_le_bytes(buf[off..off + 4].try_into().ok()?);
        samples.push(s);
    }
    Some((seq, ts, samples))
}

// ---------------------------------------------------------------------------
// Echo server
// ---------------------------------------------------------------------------

pub fn serve(listen_addr: &str) -> Result<()> {
    let sock = UdpSocket::bind(listen_addr)?;
    println!("soundcheck echo server listening on {}", sock.local_addr()?);
    let mut buf = [0u8; MAX_PACKET + 64];
    let mut total: u64 = 0;
    loop {
        let (n, src) = sock.recv_from(&mut buf)?;
        sock.send_to(&buf[..n], src)?;
        total += 1;
        if total % 500 == 0 {
            eprintln!("[serve] echoed {} packets (last from {})", total, src);
        }
    }
}

// ---------------------------------------------------------------------------
// Shared-socket transport: sender + receiver share one UDP socket so the echo
// server replies land on the same port we send from.
// ---------------------------------------------------------------------------

pub struct TransportPair {
    sender_handle: Option<thread::JoinHandle<()>>,
    receiver_handle: Option<thread::JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
}

impl TransportPair {
    pub fn new(
        target: SocketAddr,
        sample_rate: u32,
        output_ring: Arc<Mutex<OutputRing>>,
        recv_ring: Arc<Mutex<NetRecvRing>>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        let local = sock.local_addr()?;
        println!("[transport] local={}, target={}", local, target);
        sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        let sock2 = sock.try_clone()?;

        let sd1 = shutdown.clone();
        let sender_handle = thread::spawn(move || {
            let chunk_interval = Duration::from_secs_f64(CHUNK_FRAMES as f64 / sample_rate as f64);
            let mut seq: u32 = 0;
            let mut sent_up_to: u64 = 0;
            while !sd1.load(Ordering::SeqCst) {
                thread::sleep(chunk_interval / 2);
                let data = {
                    let ring = output_ring.lock().unwrap();
                    let total = ring.total_written;
                    if total <= sent_up_to { continue; }
                    let available = (total - sent_up_to) as usize;
                    let take = available.min(CHUNK_FRAMES);
                    let buf_len = ring.buf.len();
                    let ring_start = ring.total_written.saturating_sub(buf_len as u64);
                    if sent_up_to < ring_start { sent_up_to = ring_start; continue; }
                    let offset = (sent_up_to - ring_start) as usize;
                    if offset >= buf_len { continue; }
                    let end = (offset + take).min(buf_len);
                    let data: Vec<f32> = ring.buf.range(offset..end).copied().collect();
                    data
                };
                if data.is_empty() { continue; }
                let pkt = encode_packet(seq, sent_up_to, &data);
                let _ = sock.send_to(&pkt, target);
                seq = seq.wrapping_add(1);
                sent_up_to += data.len() as u64;
            }
        });

        let sd2 = shutdown.clone();
        let receiver_handle = thread::spawn(move || {
            let mut buf = [0u8; MAX_PACKET + 64];
            while !sd2.load(Ordering::SeqCst) {
                match sock2.recv_from(&mut buf) {
                    Ok((n, _src)) => {
                        if let Some((_seq, _ts, samples)) = decode_packet(&buf[..n]) {
                            recv_ring.lock().unwrap().push(&samples);
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(e) => { eprintln!("recv error: {}", e); break; }
                }
            }
        });

        Ok(Self { sender_handle: Some(sender_handle), receiver_handle: Some(receiver_handle), shutdown })
    }
}

impl Drop for TransportPair {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.sender_handle.take() { let _ = h.join(); }
        if let Some(h) = self.receiver_handle.take() { let _ = h.join(); }
    }
}

// Keep these structs, drop the old separate TransportSender/TransportReceiver
// (they were never used outside this module).

// ---------------------------------------------------------------------------
// Ring buffers
// ---------------------------------------------------------------------------

pub struct OutputRing {
    pub buf: VecDeque<f32>,
    pub total_written: u64,
    capacity: usize,
}

impl OutputRing {
    pub fn new(capacity_samples: usize) -> Self {
        Self { buf: VecDeque::with_capacity(capacity_samples), total_written: 0, capacity: capacity_samples }
    }

    pub fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            if self.buf.len() == self.capacity { self.buf.pop_front(); }
            self.buf.push_back(s);
        }
        self.total_written += samples.len() as u64;
    }
}

pub struct NetRecvRing {
    pub buf: VecDeque<f32>,
    pub total_written: u64,
    capacity: usize,
}

impl NetRecvRing {
    pub fn new(capacity_samples: usize) -> Self {
        Self { buf: VecDeque::with_capacity(capacity_samples), total_written: 0, capacity: capacity_samples }
    }

    pub fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            if self.buf.len() == self.capacity { self.buf.pop_front(); }
            self.buf.push_back(s);
        }
        self.total_written += samples.len() as u64;
    }
}
