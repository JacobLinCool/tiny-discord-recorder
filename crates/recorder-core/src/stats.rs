//! Session-wide counters. Plain integers, no allocation; the HTTP layer reads a
//! snapshot for `GET /v1/state`.

use serde::Serialize;

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct DropCounters {
    /// Packets dropped because a track's ingest ring was full.
    pub track_ring_full: u64,
    /// Packets dropped because a client's send ring was full (slow consumer).
    pub client_ring_full: u64,
    /// Packets dropped because no track slot was free.
    pub no_track_slot: u64,
    /// Packets dropped as malformed (bad RTP / TOC / oversized).
    pub malformed: u64,
    /// Client connections refused because the client cap was reached.
    pub clients_refused: u64,
    /// Decryption failures (bad nonce / DAVE / key).
    pub decrypt_failures: u64,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct ConnCounters {
    /// Gateway/voice reconnects since process start.
    pub reconnects: u64,
    /// Voice server failovers handled.
    pub failovers: u64,
}

impl DropCounters {
    pub fn total(&self) -> u64 {
        self.track_ring_full
            + self.client_ring_full
            + self.no_track_slot
            + self.malformed
            + self.clients_refused
            + self.decrypt_failures
    }
}
