//! Minimal, allocation-bounded **Ogg/Opus** muxer for live HTTP streaming.
//!
//! Scope (deliberately tiny):
//! * Wrap already-encoded Opus packets in a valid `audio/ogg; codecs=opus`
//!   bitstream — **no decode, no re-encode, no mixing**.
//! * Emit `OpusHead` + `OpusTags` at the start of every logical bitstream so a
//!   subscriber that connects mid-call still gets a self-describing stream.
//! * Compute the 48 kHz granule position from the Opus TOC of each packet
//!   ([`toc::inspect`]) — never assume 20 ms per packet.
//! * On packet loss / timestamp discontinuity, close the current logical
//!   bitstream with a valid EOS page and start a fresh one (Ogg *chaining*),
//!   so a gap never corrupts the running stream.
//!
//! The muxer holds O(1) state (a few integers + the fixed header config). It
//! never buffers audio; each call appends one or two complete pages to a
//! caller-owned, caller-bounded output buffer.

#![forbid(unsafe_code)]

pub mod toc;
pub mod validate;

mod crc;

pub use toc::{OpusPacketInfo, TocError};
pub use validate::{scan, ScanError, ScanResult};

/// Fixed `OpusHead` parameters for a logical Opus bitstream.
#[derive(Debug, Clone, Copy)]
pub struct OpusHead {
    /// Output channel count (1 or 2). Discord delivers mono per-speaker Opus.
    pub channels: u8,
    /// Samples (at 48 kHz) the decoder must discard from the front.
    pub pre_skip: u16,
    /// Original input sample rate (informational; 48000 for Discord).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB. 0 for pass-through.
    pub output_gain: i16,
}

impl Default for OpusHead {
    fn default() -> Self {
        // Discord per-speaker streams are 48 kHz mono Opus. 312 samples is the
        // pre-skip libopus reports for its default lookahead; it is advisory
        // for a pass-through muxer but keeps players from clipping the attack.
        OpusHead {
            channels: 1,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: 0,
        }
    }
}

/// Ogg page header flags.
const FLAG_CONTINUED: u8 = 0x01;
const FLAG_BOS: u8 = 0x02;
const FLAG_EOS: u8 = 0x04;

/// Largest Opus packet we will mux into a single page. Discord packets sit well
/// under the UDP MTU; anything larger is treated as corrupt and dropped by the
/// caller. 255 segments * 255 bytes is the single-page lacing ceiling.
pub const MAX_PACKET_BYTES: usize = 255 * 255;

/// A streaming Ogg/Opus muxer for **one** subscriber/logical track pairing.
///
/// `serial` uniquely identifies the logical bitstream; on chaining we derive a
/// new serial deterministically so a single HTTP response is a valid *chained*
/// Ogg stream.
pub struct OggOpusMuxer {
    head: OpusHead,
    serial: u32,
    seq: u32,
    /// Cumulative 48 kHz sample count (excludes pre-skip; added when written).
    granule_samples: u64,
    /// Whether header pages have been emitted for the current logical stream.
    started: bool,
    /// Incremented every time we chain, to derive fresh serials.
    chain: u32,
    serial_seed: u32,
}

impl OggOpusMuxer {
    /// Create a muxer. `serial_seed` should be unique per track epoch so two
    /// concurrent streams never collide on a serial number.
    pub fn new(serial_seed: u32, head: OpusHead) -> Self {
        OggOpusMuxer {
            head,
            serial: serial_seed,
            seq: 0,
            granule_samples: 0,
            started: false,
            chain: 0,
            serial_seed,
            // ensure first packet triggers header emission
        }
    }

    /// Current logical-stream serial number.
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// Cumulative granule (48 kHz samples, excluding pre-skip).
    pub fn granule(&self) -> u64 {
        self.granule_samples
    }

    /// Emit `OpusHead` (BOS) and `OpusTags` pages for a new logical stream.
    /// Called automatically by [`Self::write_packet`] when needed; exposed so a
    /// server can push the headers the instant a client connects.
    pub fn begin(&mut self, out: &mut Vec<u8>) {
        self.seq = 0;
        self.granule_samples = 0;

        // --- OpusHead packet ---
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(self.head.channels);
        head.extend_from_slice(&self.head.pre_skip.to_le_bytes());
        head.extend_from_slice(&self.head.input_sample_rate.to_le_bytes());
        head.extend_from_slice(&self.head.output_gain.to_le_bytes());
        head.push(0); // channel mapping family 0
        self.write_page(out, &head, FLAG_BOS, 0);

        // --- OpusTags packet ---
        let vendor = b"tiny-discord-recorder";
        let mut tags = Vec::with_capacity(8 + 4 + vendor.len() + 4);
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
        self.write_page(out, &tags, 0, 0);

        self.started = true;
    }

    /// Append a complete audio page carrying one Opus packet. Returns the number
    /// of 48 kHz samples the packet represented, or a [`TocError`] (in which
    /// case nothing is written and the caller should drop the packet).
    ///
    /// `eos` marks this as the final page of the logical stream.
    pub fn write_packet(
        &mut self,
        out: &mut Vec<u8>,
        packet: &[u8],
        eos: bool,
    ) -> Result<u32, TocError> {
        if packet.len() > MAX_PACKET_BYTES {
            return Err(TocError::TooLong);
        }
        let info = toc::inspect(packet)?;
        if !self.started {
            self.begin(out);
        }
        self.granule_samples += info.samples_48k as u64;
        let granule = self.granule_samples + self.head.pre_skip as u64;
        let flags = if eos { FLAG_EOS } else { 0 };
        self.write_page(out, packet, flags, granule);
        if eos {
            self.started = false;
        }
        Ok(info.samples_48k)
    }

    /// Close the current logical stream with a valid empty EOS page and prepare
    /// a fresh one. Use on packet loss or RTP timestamp discontinuity so the
    /// gap restarts a logical stream (chaining) instead of corrupting timing.
    ///
    /// The new logical stream's headers are emitted lazily on the next packet.
    pub fn restart(&mut self, out: &mut Vec<u8>) {
        if self.started {
            // Empty EOS page (page_segments = 0) carrying the final granule.
            let granule = self.granule_samples + self.head.pre_skip as u64;
            self.write_page_raw(out, &[], &[], FLAG_EOS, granule);
        }
        self.chain = self.chain.wrapping_add(1);
        // Derive a fresh, collision-resistant serial for the next chain link.
        self.serial = self
            .serial_seed
            .wrapping_add(self.chain.wrapping_mul(0x9E37_79B1));
        self.started = false;
    }

    /// Number of complete logical streams chained so far (diagnostic).
    pub fn chain_index(&self) -> u32 {
        self.chain
    }

    /// Write a page whose body is a single packet, computing the lacing table.
    fn write_page(&mut self, out: &mut Vec<u8>, packet: &[u8], flags: u8, granule: u64) {
        let mut lacing = [0u8; 255];
        let mut n = 0usize;
        let mut remaining = packet.len();
        // Lacing: floor(L/255) bytes of 255, then one byte L%255 (even if 0).
        while remaining >= 255 {
            lacing[n] = 255;
            n += 1;
            remaining -= 255;
        }
        lacing[n] = remaining as u8;
        n += 1;
        self.write_page_raw(out, &lacing[..n], packet, flags, granule);
    }

    /// Low-level page emitter. `segments` is the precomputed lacing table.
    fn write_page_raw(
        &mut self,
        out: &mut Vec<u8>,
        segments: &[u8],
        body: &[u8],
        flags: u8,
        granule: u64,
    ) {
        debug_assert!(segments.len() <= 255);
        let header_start = out.len();
        out.extend_from_slice(b"OggS");
        out.push(0); // stream structure version
        out.push(flags & (FLAG_CONTINUED | FLAG_BOS | FLAG_EOS));
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        let crc_pos = out.len();
        out.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
        out.push(segments.len() as u8);
        out.extend_from_slice(segments);
        out.extend_from_slice(body);

        let crc = crc::ogg_crc32(&out[header_start..]);
        out[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());

        self.seq = self.seq.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse the minimal Ogg page header fields we assert on in tests.
    struct PageView<'a> {
        flags: u8,
        granule: u64,
        serial: u32,
        seq: u32,
        body: &'a [u8],
        total_len: usize,
    }

    fn parse_page(buf: &[u8]) -> PageView<'_> {
        assert_eq!(&buf[0..4], b"OggS", "capture pattern");
        assert_eq!(buf[4], 0, "version");
        let flags = buf[5];
        let granule = u64::from_le_bytes(buf[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(buf[14..18].try_into().unwrap());
        let seq = u32::from_le_bytes(buf[18..22].try_into().unwrap());
        let stored_crc = u32::from_le_bytes(buf[22..26].try_into().unwrap());
        let nsegs = buf[26] as usize;
        let seg_table = &buf[27..27 + nsegs];
        let body_len: usize = seg_table.iter().map(|&b| b as usize).sum();
        let body_start = 27 + nsegs;
        let body = &buf[body_start..body_start + body_len];
        let total_len = body_start + body_len;

        // Verify CRC by recomputing with the field zeroed.
        let mut tmp = buf[..total_len].to_vec();
        tmp[22..26].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(crc::ogg_crc32(&tmp), stored_crc, "page CRC mismatch");

        PageView {
            flags,
            granule,
            serial,
            seq,
            body,
            total_len,
        }
    }

    fn parse_all(buf: &[u8]) -> Vec<PageView<'_>> {
        let mut pages = Vec::new();
        let mut off = 0;
        while off < buf.len() {
            let p = parse_page(&buf[off..]);
            off += p.total_len;
            pages.push(p);
        }
        pages
    }

    fn opus_20ms() -> Vec<u8> {
        // config 1 (SILK NB 20 ms), mono, code 0, plus a byte of "payload".
        vec![1 << 3, 0xAB]
    }

    #[test]
    fn headers_then_audio_is_valid() {
        let mut m = OggOpusMuxer::new(0xDEAD_BEEF, OpusHead::default());
        let mut out = Vec::new();
        let pkt = opus_20ms();
        let samples = m.write_packet(&mut out, &pkt, false).unwrap();
        assert_eq!(samples, 960);

        let pages = parse_all(&out);
        assert_eq!(pages.len(), 3, "OpusHead + OpusTags + 1 audio page");

        assert_eq!(pages[0].flags, FLAG_BOS);
        assert_eq!(&pages[0].body[0..8], b"OpusHead");
        assert_eq!(pages[0].body[9], 1, "mono");
        assert_eq!(pages[0].granule, 0);
        assert_eq!(pages[0].seq, 0);

        assert_eq!(pages[1].flags, 0);
        assert_eq!(&pages[1].body[0..8], b"OpusTags");
        assert_eq!(pages[1].seq, 1);

        assert_eq!(pages[2].flags, 0);
        assert_eq!(pages[2].body, &pkt[..]);
        assert_eq!(pages[2].granule, 960 + 312, "granule = samples + pre_skip");
        assert_eq!(pages[2].seq, 2);

        // All three share the serial.
        assert!(pages.iter().all(|p| p.serial == 0xDEAD_BEEF));
    }

    #[test]
    fn granule_accumulates_variable_durations() {
        let mut m = OggOpusMuxer::new(1, OpusHead::default());
        let mut out = Vec::new();
        // 20 ms, then 60 ms, then 10 ms (TOC config 1, 3, 0).
        m.write_packet(&mut out, &[1 << 3, 0], false).unwrap(); // 960
        m.write_packet(&mut out, &[3 << 3, 0], false).unwrap(); // 2880
        m.write_packet(&mut out, &[0u8, 0], false).unwrap(); // 480
        let pages = parse_all(&out);
        let audio: Vec<_> = pages
            .iter()
            .filter(|p| p.flags == 0 && p.seq >= 2)
            .collect();
        assert_eq!(audio[0].granule, 960 + 312);
        assert_eq!(audio[1].granule, 960 + 2880 + 312);
        assert_eq!(audio[2].granule, 960 + 2880 + 480 + 312);
    }

    #[test]
    fn restart_emits_eos_and_chains_new_bos() {
        let mut m = OggOpusMuxer::new(100, OpusHead::default());
        let mut out = Vec::new();
        let pkt = opus_20ms();
        m.write_packet(&mut out, &pkt, false).unwrap();
        let serial_a = m.serial();

        m.restart(&mut out); // EOS for stream A, prepare B
        let serial_b = m.serial();
        assert_ne!(serial_a, serial_b, "chained stream must use a new serial");

        m.write_packet(&mut out, &pkt, false).unwrap(); // begins stream B

        let pages = parse_all(&out);
        // head, tags, audio (A), eos (A), head, tags, audio (B)
        let eos = pages.iter().find(|p| p.flags & FLAG_EOS != 0).unwrap();
        assert_eq!(eos.serial, serial_a);
        assert_eq!(eos.body.len(), 0, "EOS page is empty");

        let bos_pages: Vec<_> = pages.iter().filter(|p| p.flags & FLAG_BOS != 0).collect();
        assert_eq!(bos_pages.len(), 2, "two logical streams -> two BOS pages");
        assert_eq!(bos_pages[1].serial, serial_b);
        assert_eq!(bos_pages[1].seq, 0, "new logical stream restarts sequence");
        assert_eq!(m.chain_index(), 1);
    }

    #[test]
    fn explicit_eos_flag_on_last_packet() {
        let mut m = OggOpusMuxer::new(7, OpusHead::default());
        let mut out = Vec::new();
        m.write_packet(&mut out, &opus_20ms(), true).unwrap();
        let pages = parse_all(&out);
        assert!(pages.last().unwrap().flags & FLAG_EOS != 0);
    }

    #[test]
    fn oversized_packet_rejected() {
        let mut m = OggOpusMuxer::new(7, OpusHead::default());
        let mut out = Vec::new();
        let big = vec![0u8; MAX_PACKET_BYTES + 1];
        assert_eq!(
            m.write_packet(&mut out, &big, false),
            Err(TocError::TooLong)
        );
        assert!(out.is_empty(), "rejected packet writes nothing");
    }

    #[test]
    fn lacing_for_large_packet() {
        // 600-byte packet -> lacing 255,255,90.
        let mut m = OggOpusMuxer::new(7, OpusHead::default());
        let mut out = Vec::new();
        m.begin(&mut out);
        let header_pages = out.len();
        let mut pkt = vec![(1u8 << 3), 0];
        pkt.resize(600, 0xCC);
        m.write_packet(&mut out, &pkt, false).unwrap();
        let page = parse_page(&out[header_pages..]);
        assert_eq!(page.body.len(), 600);
    }
}
