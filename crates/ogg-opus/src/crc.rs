//! Ogg's CRC-32 variant: polynomial `0x04C11DB7`, **no** input/output
//! reflection, init `0`, xorout `0` (distinct from zlib/PNG CRC-32).

/// Build the 256-entry lookup table at compile time.
const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = build_table();

/// Compute the Ogg page CRC over `data` (the full page with the CRC field
/// zeroed).
pub fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        let idx = ((crc >> 24) as u8) ^ b;
        crc = (crc << 8) ^ TABLE[idx as usize];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_zero() {
        assert_eq!(ogg_crc32(&[]), 0);
    }

    /// Bit-by-bit reference straight from the poly definition (no table). Used
    /// to prove the table-driven implementation against the spec, independent
    /// of any external magic constant.
    fn crc_bitwise(data: &[u8]) -> u32 {
        let mut crc: u32 = 0;
        for &b in data {
            crc ^= (b as u32) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    #[test]
    fn table_matches_bitwise_reference() {
        for sample in [
            &b""[..],
            b"a",
            b"123456789",
            b"OggS\x00\x02",
            &[0u8; 64],
            &[0xFFu8; 130],
        ] {
            assert_eq!(ogg_crc32(sample), crc_bitwise(sample));
        }
    }

    #[test]
    fn known_vector() {
        // Catalogued check value for the Ogg/MPEG-2 poly with init 0.
        assert_eq!(ogg_crc32(b"123456789"), 0x89A1_897F);
    }
}
