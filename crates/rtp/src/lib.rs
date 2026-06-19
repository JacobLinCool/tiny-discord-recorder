//! RTP header parsing and per-SSRC continuity tracking for Discord voice.
//!
//! Discord sends one RTP stream per speaking user, keyed by **SSRC** (a 32-bit
//! number that is *not* the Discord user id). The 12-byte RTP header is sent in
//! the clear and is also used as AEAD associated data by Discord's encryption,
//! so we parse it before decryption and only treat the body as Opus afterwards.
//!
//! This crate is pure (no I/O, no allocation beyond `Vec` in helpers) so the
//! parsing and the loss/discontinuity logic can be unit-tested deterministically.

#![forbid(unsafe_code)]

/// RTP payload type Discord uses for Opus audio.
pub const OPUS_PAYLOAD_TYPE: u8 = 0x78;

/// Minimum RTP header length (no CSRCs, no extension).
pub const MIN_HEADER_LEN: usize = 12;

/// A parsed RTP header. The encrypted body starts at [`RtpHeader::payload_offset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub version: u8,
    pub padding: bool,
    pub extension: bool,
    pub csrc_count: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    /// Byte offset where the (still-encrypted) payload begins: `12 + 4*csrc`.
    pub payload_offset: usize,
}

/// Reasons a buffer is not a parseable RTP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpError {
    TooShort,
    BadVersion,
}

impl RtpHeader {
    /// Parse the fixed RTP header (and CSRC list length). Does **not** touch the
    /// header extension, which on Discord lives inside the encrypted region and
    /// must be skipped after decryption ([`skip_extension`]).
    pub fn parse(buf: &[u8]) -> Result<RtpHeader, RtpError> {
        if buf.len() < MIN_HEADER_LEN {
            return Err(RtpError::TooShort);
        }
        let b0 = buf[0];
        let version = b0 >> 6;
        if version != 2 {
            return Err(RtpError::BadVersion);
        }
        let csrc_count = b0 & 0x0f;
        let payload_offset = MIN_HEADER_LEN + 4 * csrc_count as usize;
        if buf.len() < payload_offset {
            return Err(RtpError::TooShort);
        }
        let b1 = buf[1];
        Ok(RtpHeader {
            version,
            padding: b0 & 0x20 != 0,
            extension: b0 & 0x10 != 0,
            csrc_count,
            marker: b1 & 0x80 != 0,
            payload_type: b1 & 0x7f,
            sequence: u16::from_be_bytes([buf[2], buf[3]]),
            timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            ssrc: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            payload_offset,
        })
    }

    pub fn is_opus(&self) -> bool {
        self.payload_type == OPUS_PAYLOAD_TYPE
    }
}

/// After decryption, Discord may prepend an RTP header extension (the `0x10`
/// flag in the header). Opus starts after it. This returns the slice of the
/// decrypted payload that is the actual Opus packet.
///
/// One-byte (`0xBEDE`) and two-byte (`0x1000`) profiles are both handled; the
/// extension length field counts 32-bit words *after* the 4-byte profile/length
/// preamble.
pub fn skip_extension(decrypted: &[u8], has_extension: bool) -> &[u8] {
    if !has_extension || decrypted.len() < 4 {
        return decrypted;
    }
    let len_words = u16::from_be_bytes([decrypted[2], decrypted[3]]) as usize;
    let ext_total = 4 + len_words * 4;
    if decrypted.len() < ext_total {
        return &[];
    }
    &decrypted[ext_total..]
}

/// What happened relative to the previous packet on an SSRC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// First packet seen on this SSRC since (re)creation.
    First,
    /// In-order continuation; `lost` packets were skipped (0 = perfectly contiguous).
    Continuous { lost: u16 },
    /// Sequence advanced but the timestamp jumped far more than the elapsed
    /// packets can explain — a silence/DTX gap. The Ogg logical stream should
    /// be restarted (chained) so granule timing stays monotonic.
    Discontinuity { ts_gap: u32 },
    /// Same sequence number as the previous packet — a duplicate; drop it.
    Duplicate,
    /// An older sequence number arrived late (reordered); drop it.
    Reordered,
}

/// Per-SSRC continuity tracker. O(1) state, no allocation.
#[derive(Debug, Clone)]
pub struct ContinuityTracker {
    last_seq: u16,
    last_ts: u32,
    seen: bool,
    /// Largest plausible per-packet 48 kHz advance (120 ms). A timestamp jump
    /// beyond `seq_delta * this` signals a true discontinuity, not mere loss.
    max_samples_per_packet: u32,
}

impl Default for ContinuityTracker {
    fn default() -> Self {
        ContinuityTracker {
            last_seq: 0,
            last_ts: 0,
            seen: false,
            max_samples_per_packet: 48 * 120, // 120 ms @ 48 kHz
        }
    }
}

impl ContinuityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many in-order packets are allowed to be missing before we treat the
    /// stream as merely lossy (still continuous) rather than discontinuous.
    const MAX_REORDER_WINDOW: u16 = 3000;

    /// Feed the (sequence, timestamp) of a freshly received packet.
    pub fn observe(&mut self, seq: u16, ts: u32) -> Disposition {
        if !self.seen {
            self.seen = true;
            self.last_seq = seq;
            self.last_ts = ts;
            return Disposition::First;
        }

        let seq_delta = seq.wrapping_sub(self.last_seq);
        if seq_delta == 0 {
            return Disposition::Duplicate;
        }
        // A delta near the top of the u16 space is an older packet wrapping
        // backwards (reordered/late), not a forward jump of ~65k packets.
        if seq_delta > u16::MAX - Self::MAX_REORDER_WINDOW {
            return Disposition::Reordered;
        }

        let ts_delta = ts.wrapping_sub(self.last_ts);
        let max_expected = (seq_delta as u32).saturating_mul(self.max_samples_per_packet);

        self.last_seq = seq;
        self.last_ts = ts;

        if ts_delta > max_expected {
            Disposition::Discontinuity {
                ts_gap: ts_delta.saturating_sub(max_expected),
            }
        } else {
            Disposition::Continuous {
                lost: seq_delta - 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(seq: u16, ts: u32, ssrc: u32) -> Vec<u8> {
        let mut v = vec![0x80, OPUS_PAYLOAD_TYPE];
        v.extend_from_slice(&seq.to_be_bytes());
        v.extend_from_slice(&ts.to_be_bytes());
        v.extend_from_slice(&ssrc.to_be_bytes());
        v.extend_from_slice(&[0xAA; 40]); // fake encrypted body
        v
    }

    #[test]
    fn parses_discord_header() {
        let h = RtpHeader::parse(&rtp(1000, 960_000, 0x1234_5678)).unwrap();
        assert_eq!(h.version, 2);
        assert_eq!(h.payload_type, OPUS_PAYLOAD_TYPE);
        assert!(h.is_opus());
        assert_eq!(h.sequence, 1000);
        assert_eq!(h.timestamp, 960_000);
        assert_eq!(h.ssrc, 0x1234_5678);
        assert_eq!(h.payload_offset, 12);
        assert!(!h.extension);
    }

    #[test]
    fn csrc_shifts_payload_offset() {
        let mut v = rtp(1, 2, 3);
        v[0] = 0x82; // version 2, csrc_count 2
        let h = RtpHeader::parse(&v).unwrap();
        assert_eq!(h.csrc_count, 2);
        assert_eq!(h.payload_offset, 12 + 8);
    }

    #[test]
    fn rejects_short_and_bad_version() {
        assert_eq!(RtpHeader::parse(&[0u8; 8]), Err(RtpError::TooShort));
        let mut v = rtp(1, 2, 3);
        v[0] = 0x40; // version 1
        assert_eq!(RtpHeader::parse(&v), Err(RtpError::BadVersion));
    }

    #[test]
    fn skip_one_byte_extension() {
        // profile 0xBEDE, length = 1 word -> 4 + 4 = 8 byte extension.
        let mut payload = vec![0xBE, 0xDE, 0x00, 0x01, 1, 2, 3, 4];
        payload.extend_from_slice(b"OPUSDATA");
        let opus = skip_extension(&payload, true);
        assert_eq!(opus, b"OPUSDATA");
    }

    #[test]
    fn no_extension_passthrough() {
        let opus = skip_extension(b"OPUSDATA", false);
        assert_eq!(opus, b"OPUSDATA");
    }

    #[test]
    fn continuity_first_then_contiguous() {
        let mut t = ContinuityTracker::new();
        assert_eq!(t.observe(100, 48_000), Disposition::First);
        assert_eq!(t.observe(101, 48_960), Disposition::Continuous { lost: 0 });
        assert_eq!(t.observe(102, 49_920), Disposition::Continuous { lost: 0 });
    }

    #[test]
    fn detects_packet_loss_as_continuous() {
        let mut t = ContinuityTracker::new();
        t.observe(100, 48_000);
        // Skip 102,103; next is 104. ts advanced by 4*960 which is within bounds.
        assert_eq!(
            t.observe(104, 48_000 + 4 * 960),
            Disposition::Continuous { lost: 3 }
        );
    }

    #[test]
    fn detects_dtx_discontinuity() {
        let mut t = ContinuityTracker::new();
        t.observe(100, 48_000);
        // seq advances by 1 but timestamp jumps by 10 seconds (silence gap).
        match t.observe(101, 48_000 + 480_000) {
            Disposition::Discontinuity { ts_gap } => assert!(ts_gap > 0),
            other => panic!("expected discontinuity, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_and_reorder() {
        let mut t = ContinuityTracker::new();
        t.observe(100, 48_000);
        assert_eq!(t.observe(100, 48_000), Disposition::Duplicate);
        // Older packet arriving late.
        assert_eq!(t.observe(90, 47_000), Disposition::Reordered);
    }

    #[test]
    fn sequence_wraparound_is_continuous() {
        let mut t = ContinuityTracker::new();
        t.observe(65534, 1_000_000);
        assert_eq!(
            t.observe(65535, 1_000_960),
            Disposition::Continuous { lost: 0 }
        );
        assert_eq!(t.observe(0, 1_001_920), Disposition::Continuous { lost: 0 });
        assert_eq!(t.observe(1, 1_002_880), Disposition::Continuous { lost: 0 });
    }
}
