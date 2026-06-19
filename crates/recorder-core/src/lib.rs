//! Pure, allocation-bounded data-plane core for the Discord voice recorder.
//!
//! Everything here is synchronous and unit-testable: compile-time [`limits`],
//! the [`ring`] buffer (drop-oldest, never backpressures), the [`histogram`]
//! latency tracker, the epoched [`track`] registry, [`stats`] counters, and the
//! platform [`mem`] probe. Async I/O lives in the `discord-voice`, `http-stream`
//! and `recorder` crates; this crate has no I/O beyond the Linux `/proc` read.

#![forbid(unsafe_code)]

pub mod histogram;
pub mod limits;
pub mod mem;
pub mod ring;
pub mod stats;
pub mod track;

pub use histogram::{LatencyHistogram, LatencySnapshot};
pub use ring::BoundedRing;
pub use stats::{ConnCounters, DropCounters};
pub use track::{Identity, RtpRouting, Track, TrackRegistry, TrackView};

/// A single Opus packet handed from the UDP ingest path to per-client muxers.
/// The payload is stored inline in a fixed array so there is no per-packet heap
/// allocation and the size is statically bounded by [`limits::MAX_OPUS_BYTES`].
#[derive(Clone)]
pub struct OpusPacket {
    len: u16,
    /// Monotonic ingress timestamp (nanoseconds) for latency measurement.
    pub ingress_ns: u64,
    /// True if continuity tracking flagged a discontinuity before this packet,
    /// so the per-client muxer should restart its Ogg logical stream.
    pub restart_before: bool,
    buf: [u8; limits::MAX_OPUS_BYTES],
}

impl OpusPacket {
    /// Construct from a slice, rejecting empty or oversized payloads.
    pub fn new(data: &[u8], ingress_ns: u64, restart_before: bool) -> Option<Self> {
        if data.is_empty() || data.len() > limits::MAX_OPUS_BYTES {
            return None;
        }
        let mut buf = [0u8; limits::MAX_OPUS_BYTES];
        buf[..data.len()].copy_from_slice(data);
        Some(OpusPacket {
            len: data.len() as u16,
            ingress_ns,
            restart_before,
            buf,
        })
    }

    pub fn payload(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl core::fmt::Debug for OpusPacket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpusPacket")
            .field("len", &self.len)
            .field("ingress_ns", &self.ingress_ns)
            .field("restart_before", &self.restart_before)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_packet_inline_roundtrip() {
        let p = OpusPacket::new(&[1, 2, 3, 4], 123, false).unwrap();
        assert_eq!(p.payload(), &[1, 2, 3, 4]);
        assert_eq!(p.len(), 4);
        assert_eq!(p.ingress_ns, 123);
    }

    #[test]
    fn opus_packet_rejects_oversize_and_empty() {
        assert!(OpusPacket::new(&[], 0, false).is_none());
        let big = vec![0u8; limits::MAX_OPUS_BYTES + 1];
        assert!(OpusPacket::new(&big, 0, false).is_none());
    }

    #[test]
    fn drop_counters_total() {
        let d = DropCounters {
            malformed: 2,
            client_ring_full: 3,
            ..Default::default()
        };
        assert_eq!(d.total(), 5);
    }
}
