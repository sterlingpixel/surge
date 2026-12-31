//! Parallel, resumable, hash-verified file transfer.
//!
//! * Files are split into fixed-size chunks (default 4 MiB). Missing chunks are
//!   pushed over N parallel QUIC uni streams (default 8), each streaming in
//!   small pieces so memory stays at ~`streams × io_buf` per side.
//! * Every chunk ends with a BLAKE3 trailer; the receiver verifies before
//!   marking it complete, then writes it at its offset (no reassembly buffer).
//! * The receiver persists a completion bitmap (after `fdatasync`) so an
//!   interrupted transfer resumes from where it stopped—even across restarts.

mod names;
pub(crate) mod pio;
mod recv;
mod send;

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

pub use names::{sanitize_rel_path, unique_name};
pub use recv::{ReceiveOptions, receive_offer};
pub use send::{collect_entries, send_paths, send_with_retry};

#[derive(Clone, Debug)]
pub struct TransferOptions {
    /// Resume/verification unit.
    pub chunk_size: u32,
    /// Parallel data streams.
    pub streams: usize,
    /// Read/write piece size per stream.
    pub io_buf: usize,
    /// Name shown to the receiver.
    pub device_name: String,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            chunk_size: 4 << 20,
            streams: 8,
            io_buf: 256 << 10,
            device_name: "Surge device".into(),
        }
    }
}

/// Lock-free progress counters a UI can poll.
#[derive(Debug, Default)]
pub struct Progress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    /// Bytes actually moved over the network this session (excludes resumed).
    pub wire: AtomicU64,
}

impl Progress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn snapshot(&self) -> (u64, u64) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub files: u32,
    pub total_bytes: u64,
    pub wire_bytes: u64,
    pub elapsed: Duration,
}

impl Report {
    /// Throughput in MB/s over the wire.
    pub fn mbps(&self) -> f64 {
        let s = self.elapsed.as_secs_f64().max(1e-9);
        self.wire_bytes as f64 / s / 1e6
    }
}

/// The receiver declined the offer.
#[derive(Debug, thiserror::Error)]
#[error("transfer rejected: {0}")]
pub struct Rejected(pub String);

pub(crate) fn chunk_count(size: u64, chunk: u32) -> u64 {
    size.div_ceil(chunk as u64)
}

pub(crate) fn empty_bitmap(chunks: u64) -> Vec<u64> {
    vec![0u64; chunks.div_ceil(64) as usize]
}

pub(crate) fn bit_get(bm: &[u64], i: u64) -> bool {
    bm.get((i / 64) as usize).is_some_and(|w| w & (1 << (i % 64)) != 0)
}

pub(crate) fn bit_set(bm: &mut [u64], i: u64) {
    if let Some(w) = bm.get_mut((i / 64) as usize) {
        *w |= 1 << (i % 64);
    }
}

#[cfg(test)]
mod tests;
