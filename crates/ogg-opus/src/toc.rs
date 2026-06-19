//! Opus TOC (Table Of Contents) parsing.
//!
//! We never decode Opus. We only need to know how many 48 kHz samples a packet
//! represents so the Ogg granule position is correct even when packets are not
//! the usual 20 ms. All durations come from RFC 6716 §3.1.
//!
//! The granule MUST be derived from the packet contents, never assumed to be a
//! fixed 960 (20 ms) — Discord clients may send 10/40/60 ms frames, FEC, or
//! multi-frame packets.

/// Number of 48 kHz samples in a single Opus frame for each of the 32 TOC
/// configurations (RFC 6716, Table 2). Indexed by `config` = top 5 bits of TOC.
const FRAME_SAMPLES_48K: [u32; 32] = [
    // SILK NB: 10, 20, 40, 60 ms
    480, 960, 1920, 2880, // SILK MB
    480, 960, 1920, 2880, // SILK WB
    480, 960, 1920, 2880, // Hybrid SWB: 10, 20 ms
    480, 960, // Hybrid FB: 10, 20 ms
    480, 960, // CELT NB: 2.5, 5, 10, 20 ms
    120, 240, 480, 960, // CELT WB
    120, 240, 480, 960, // CELT SWB
    120, 240, 480, 960, // CELT FB
    120, 240, 480, 960,
];

/// The outcome of inspecting one Opus packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacketInfo {
    /// 48 kHz samples represented by the whole packet (all frames).
    pub samples_48k: u32,
    /// Number of frames packed into the packet (1, 2, or M for code 3).
    pub frames: u8,
    /// `config` field (0..=31).
    pub config: u8,
    /// Channel count signalled by the stereo bit (1 or 2). Informational only —
    /// the Ogg OpusHead channel count is authoritative for the container.
    pub stereo: bool,
}

/// Error returned when a buffer cannot be interpreted as a valid Opus packet
/// frame-count header. We intentionally do not validate frame *payloads*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocError {
    /// Packet was empty.
    Empty,
    /// Code 3 packet but the frame-count byte was missing.
    MissingFrameCount,
    /// Code 3 packet declared 0 frames, which is illegal.
    ZeroFrames,
    /// Resulting sample count would exceed the 120 ms Opus packet limit.
    TooLong,
}

/// Maximum samples a single Opus packet may legally represent: 120 ms @ 48 kHz.
pub const MAX_PACKET_SAMPLES_48K: u32 = 48 * 120;

/// Parse the TOC (and, for code 3, the frame-count byte) of an Opus packet and
/// return how many 48 kHz samples it spans.
pub fn inspect(packet: &[u8]) -> Result<OpusPacketInfo, TocError> {
    let toc = *packet.first().ok_or(TocError::Empty)?;
    let config = (toc >> 3) & 0x1f;
    let stereo = (toc & 0x04) != 0;
    let code = toc & 0x03;

    let per_frame = FRAME_SAMPLES_48K[config as usize];

    let frames: u8 = match code {
        0 => 1,
        1 | 2 => 2,
        3 => {
            // Frame count byte: bit 7 = VBR, bit 6 = padding, bits 0..5 = M.
            let fc = *packet.get(1).ok_or(TocError::MissingFrameCount)?;
            let m = fc & 0x3f;
            if m == 0 {
                return Err(TocError::ZeroFrames);
            }
            m
        }
        _ => unreachable!("code is masked to 2 bits"),
    };

    let samples_48k = per_frame
        .checked_mul(frames as u32)
        .ok_or(TocError::TooLong)?;
    if samples_48k > MAX_PACKET_SAMPLES_48K {
        return Err(TocError::TooLong);
    }

    Ok(OpusPacketInfo {
        samples_48k,
        frames,
        config,
        stereo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Build a TOC byte from config/stereo/code.
    fn toc(config: u8, stereo: bool, code: u8) -> u8 {
        (config << 3) | ((stereo as u8) << 2) | code
    }

    #[test]
    fn standard_20ms_mono() {
        // config 1 = SILK NB 20 ms, code 0 (1 frame).
        let info = inspect(&[toc(1, false, 0)]).unwrap();
        assert_eq!(info.samples_48k, 960);
        assert_eq!(info.frames, 1);
        assert!(!info.stereo);
    }

    #[test]
    fn celt_fb_20ms_is_960_not_assumed() {
        // config 31 = CELT FB 20 ms.
        let info = inspect(&[toc(31, true, 0)]).unwrap();
        assert_eq!(info.samples_48k, 960);
        assert!(info.stereo);
    }

    #[test]
    fn ten_ms_packet() {
        // config 0 = SILK NB 10 ms.
        assert_eq!(inspect(&[toc(0, false, 0)]).unwrap().samples_48k, 480);
    }

    #[test]
    fn sixty_ms_packet() {
        // config 3 = SILK NB 60 ms.
        assert_eq!(inspect(&[toc(3, false, 0)]).unwrap().samples_48k, 2880);
    }

    #[test]
    fn two_point_five_ms_celt() {
        // config 16 = CELT NB 2.5 ms.
        assert_eq!(inspect(&[toc(16, false, 0)]).unwrap().samples_48k, 120);
    }

    #[test]
    fn code1_two_equal_frames() {
        // 2x 20 ms = 40 ms = 1920 samples.
        let info = inspect(&[toc(1, false, 1)]).unwrap();
        assert_eq!(info.frames, 2);
        assert_eq!(info.samples_48k, 1920);
    }

    #[test]
    fn code2_two_frames() {
        let info = inspect(&[toc(1, false, 2)]).unwrap();
        assert_eq!(info.frames, 2);
        assert_eq!(info.samples_48k, 1920);
    }

    #[test]
    fn code3_multiframe() {
        // 3x 20 ms frames via code 3 frame-count byte (M=3).
        let info = inspect(&[toc(1, false, 3), 0x03]).unwrap();
        assert_eq!(info.frames, 3);
        assert_eq!(info.samples_48k, 2880);
    }

    #[test]
    fn code3_missing_frame_count() {
        assert_eq!(
            inspect(&[toc(1, false, 3)]),
            Err(TocError::MissingFrameCount)
        );
    }

    #[test]
    fn code3_zero_frames_illegal() {
        assert_eq!(
            inspect(&[toc(1, false, 3), 0x00]),
            Err(TocError::ZeroFrames)
        );
    }

    #[test]
    fn empty_packet() {
        assert_eq!(inspect(&[]), Err(TocError::Empty));
    }

    #[test]
    fn too_long_rejected() {
        // config 3 = 60 ms; code 3 with M=3 -> 180 ms > 120 ms limit.
        assert_eq!(inspect(&[toc(3, false, 3), 0x03]), Err(TocError::TooLong));
    }
}
