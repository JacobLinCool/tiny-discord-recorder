//! A small, strict Ogg-stream validator used by tests (and useful for debugging
//! captured HTTP streams). It walks complete pages, verifies the capture
//! pattern and per-page CRC, and summarises the logical streams.

use crate::crc;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanResult {
    /// Number of complete, CRC-valid pages.
    pub pages: usize,
    /// Pages with the BOS flag (start of a logical stream).
    pub bos: usize,
    /// Pages with the EOS flag (end of a logical stream).
    pub eos: usize,
    /// Distinct serial numbers seen, in order of first appearance.
    pub serials: Vec<u32>,
    /// The granule position of the last page.
    pub last_granule: u64,
    /// True if a `OpusHead` packet was seen on a BOS page.
    pub saw_opus_head: bool,
    /// True if a `OpusTags` packet was seen.
    pub saw_opus_tags: bool,
    /// Bytes of a trailing, incomplete page (not validated).
    pub trailing_partial: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanError {
    /// A complete page did not start with `OggS`.
    BadCapture { offset: usize },
    /// A complete page failed CRC validation.
    BadCrc { offset: usize },
    /// Page header claimed more segments than fit.
    Truncated { offset: usize },
}

/// Validate as many complete pages as possible. A trailing incomplete page is
/// reported via `trailing_partial` rather than failing, so the validator can be
/// used on a live capture cut at an arbitrary point.
pub fn scan(buf: &[u8]) -> Result<ScanResult, ScanError> {
    let mut r = ScanResult::default();
    let mut off = 0usize;
    while off + 27 <= buf.len() {
        let page = &buf[off..];
        if &page[0..4] != b"OggS" {
            return Err(ScanError::BadCapture { offset: off });
        }
        let nsegs = page[26] as usize;
        let header_len = 27 + nsegs;
        if page.len() < header_len {
            r.trailing_partial = buf.len() - off;
            break;
        }
        let body_len: usize = page[27..27 + nsegs].iter().map(|&b| b as usize).sum();
        let total = header_len + body_len;
        if page.len() < total {
            r.trailing_partial = buf.len() - off;
            break;
        }

        // Verify CRC with the field zeroed.
        let stored = u32::from_le_bytes([page[22], page[23], page[24], page[25]]);
        let mut tmp = page[..total].to_vec();
        tmp[22..26].copy_from_slice(&[0, 0, 0, 0]);
        if crc::ogg_crc32(&tmp) != stored {
            return Err(ScanError::BadCrc { offset: off });
        }

        let flags = page[5];
        let granule = u64::from_le_bytes(page[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(page[14..18].try_into().unwrap());
        if flags & 0x02 != 0 {
            r.bos += 1;
        }
        if flags & 0x04 != 0 {
            r.eos += 1;
        }
        if !r.serials.contains(&serial) {
            r.serials.push(serial);
        }
        let body = &page[header_len..total];
        if body.windows(8).any(|w| w == b"OpusHead") {
            r.saw_opus_head = true;
        }
        if body.windows(8).any(|w| w == b"OpusTags") {
            r.saw_opus_tags = true;
        }
        r.last_granule = granule;
        r.pages += 1;
        off += total;
    }
    if off < buf.len() && r.trailing_partial == 0 {
        r.trailing_partial = buf.len() - off;
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OggOpusMuxer, OpusHead};

    #[test]
    fn validates_muxer_output() {
        let mut m = OggOpusMuxer::new(123, OpusHead::default());
        let mut out = Vec::new();
        m.write_packet(&mut out, &[(1 << 3), 0xAA], false).unwrap();
        m.write_packet(&mut out, &[(1 << 3), 0xBB], false).unwrap();
        m.restart(&mut out);
        m.write_packet(&mut out, &[(1 << 3), 0xCC], false).unwrap();

        let r = scan(&out).unwrap();
        assert!(r.saw_opus_head && r.saw_opus_tags);
        assert_eq!(r.bos, 2, "two logical streams");
        assert_eq!(r.eos, 1, "one EOS from the restart");
        assert_eq!(r.serials.len(), 2);
        assert_eq!(r.trailing_partial, 0);
    }

    #[test]
    fn detects_corruption() {
        let mut m = OggOpusMuxer::new(1, OpusHead::default());
        let mut out = Vec::new();
        m.write_packet(&mut out, &[(1 << 3), 0], false).unwrap();
        // Corrupt a body byte after the header CRC.
        let last = out.len() - 1;
        out[last] ^= 0xFF;
        assert!(matches!(scan(&out), Err(ScanError::BadCrc { .. })));
    }

    #[test]
    fn tolerates_trailing_partial_page() {
        let mut m = OggOpusMuxer::new(1, OpusHead::default());
        let mut out = Vec::new();
        m.write_packet(&mut out, &[(1 << 3), 0], false).unwrap();
        out.truncate(out.len().saturating_sub(1)); // cut last byte of final page
        let r = scan(&out).unwrap();
        assert!(r.trailing_partial > 0);
    }
}
