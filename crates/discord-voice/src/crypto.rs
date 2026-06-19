//! Discord voice transport AEAD decryption.
//!
//! Discord (2024+) uses only AEAD modes; the legacy xsalsa20 modes are removed.
//! We support the two negotiated by modern clients:
//! * `aead_aes256_gcm_rtpsize`
//! * `aead_xchacha20_poly1305_rtpsize`
//!
//! `_rtpsize` packet layout (per the Discord voice docs):
//! ```text
//! [ unencrypted RTP header (12 + 4*csrc bytes) ][ ciphertext ][ 16-byte tag ][ 4-byte nonce ]
//! ```
//! The 4-byte big-endian nonce counter is sent in the clear at the tail and is
//! zero-padded (on the right) to the cipher's nonce length. The AEAD associated
//! data is exactly the unencrypted RTP header.
//!
//! This module proves the AEAD plumbing with an encrypt→decrypt round trip; the
//! precise byte framing matches the documented layout but is only end-to-end
//! verifiable against live Discord servers.

use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::Aes256Gcm;
use chacha20poly1305::XChaCha20Poly1305;

pub const TAG_LEN: usize = 16;
pub const NONCE_TAIL_LEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionMode {
    AeadAes256GcmRtpSize,
    AeadXChaCha20Poly1305RtpSize,
}

impl EncryptionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            EncryptionMode::AeadAes256GcmRtpSize => "aead_aes256_gcm_rtpsize",
            EncryptionMode::AeadXChaCha20Poly1305RtpSize => "aead_xchacha20_poly1305_rtpsize",
        }
    }

    pub fn from_name(s: &str) -> Option<EncryptionMode> {
        match s {
            "aead_aes256_gcm_rtpsize" => Some(EncryptionMode::AeadAes256GcmRtpSize),
            "aead_xchacha20_poly1305_rtpsize" => Some(EncryptionMode::AeadXChaCha20Poly1305RtpSize),
            _ => None,
        }
    }

    /// AEAD nonce length in bytes.
    pub fn nonce_len(self) -> usize {
        match self {
            EncryptionMode::AeadAes256GcmRtpSize => 12,
            EncryptionMode::AeadXChaCha20Poly1305RtpSize => 24,
        }
    }

    /// Modes we prefer, most-preferred first. AES-GCM is hardware-accelerated on
    /// most server CPUs; XChaCha is the portable fallback.
    pub fn preference_order() -> [EncryptionMode; 2] {
        [
            EncryptionMode::AeadAes256GcmRtpSize,
            EncryptionMode::AeadXChaCha20Poly1305RtpSize,
        ]
    }

    /// Pick our most-preferred mode from the server's offered list.
    pub fn negotiate(offered: &[String]) -> Option<EncryptionMode> {
        Self::preference_order()
            .into_iter()
            .find(|pref| offered.iter().any(|m| m == pref.as_str()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    TooShort,
    Decrypt,
}

/// Build the full AEAD nonce from the 4-byte tail counter, zero-padded.
fn build_nonce(tail: [u8; NONCE_TAIL_LEN], nonce_len: usize) -> [u8; 24] {
    let mut nonce = [0u8; 24];
    nonce[..NONCE_TAIL_LEN].copy_from_slice(&tail);
    debug_assert!(nonce_len <= 24);
    nonce
}

/// Decrypt an RTP packet in `_rtpsize` layout. `header_len` is the number of
/// unencrypted leading bytes (the RTP header, i.e. `RtpHeader::payload_offset`).
/// Returns the decrypted payload (which may still carry an RTP header extension
/// to be skipped via `rtp::skip_extension`).
pub fn decrypt_rtpsize(
    mode: EncryptionMode,
    key: &[u8; 32],
    packet: &[u8],
    header_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    let min = header_len + TAG_LEN + NONCE_TAIL_LEN;
    if packet.len() < min {
        return Err(CryptoError::TooShort);
    }
    let nonce_tail_start = packet.len() - NONCE_TAIL_LEN;
    let tail: [u8; NONCE_TAIL_LEN] = packet[nonce_tail_start..]
        .try_into()
        .map_err(|_| CryptoError::TooShort)?;
    let nonce = build_nonce(tail, mode.nonce_len());

    let aad = &packet[..header_len];
    let ct_and_tag = &packet[header_len..nonce_tail_start];
    let (ct, tag) = ct_and_tag.split_at(ct_and_tag.len() - TAG_LEN);

    let mut buf = ct.to_vec();
    match mode {
        EncryptionMode::AeadAes256GcmRtpSize => {
            let cipher = Aes256Gcm::new(key.into());
            cipher
                .decrypt_in_place_detached(nonce[..12].into(), aad, &mut buf, tag.into())
                .map_err(|_| CryptoError::Decrypt)?;
        }
        EncryptionMode::AeadXChaCha20Poly1305RtpSize => {
            let cipher = XChaCha20Poly1305::new(key.into());
            cipher
                .decrypt_in_place_detached(nonce[..24].into(), aad, &mut buf, tag.into())
                .map_err(|_| CryptoError::Decrypt)?;
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::AeadInPlace;

    /// Mirror of [`decrypt_rtpsize`]'s framing, for round-trip testing.
    fn encrypt_rtpsize(
        mode: EncryptionMode,
        key: &[u8; 32],
        header: &[u8],
        plaintext: &[u8],
        counter: u32,
    ) -> Vec<u8> {
        let tail = counter.to_be_bytes();
        let nonce = build_nonce(tail, mode.nonce_len());
        let mut buf = plaintext.to_vec();
        let tag = match mode {
            EncryptionMode::AeadAes256GcmRtpSize => {
                let cipher = Aes256Gcm::new(key.into());
                cipher
                    .encrypt_in_place_detached(nonce[..12].into(), header, &mut buf)
                    .unwrap()
            }
            EncryptionMode::AeadXChaCha20Poly1305RtpSize => {
                let cipher = XChaCha20Poly1305::new(key.into());
                cipher
                    .encrypt_in_place_detached(nonce[..24].into(), header, &mut buf)
                    .unwrap()
            }
        };
        let mut packet = Vec::new();
        packet.extend_from_slice(header);
        packet.extend_from_slice(&buf);
        packet.extend_from_slice(&tag);
        packet.extend_from_slice(&tail);
        packet
    }

    fn roundtrip(mode: EncryptionMode) {
        let key = [7u8; 32];
        let header = [
            0x80, 0x78, 0x00, 0x05, 0x00, 0x00, 0x03, 0xC0, 0xDE, 0xAD, 0xBE, 0xEF,
        ];
        let opus = b"\x78fake-opus-payload-bytes";
        let pkt = encrypt_rtpsize(mode, &key, &header, opus, 42);
        let out = decrypt_rtpsize(mode, &key, &pkt, header.len()).unwrap();
        assert_eq!(out, opus, "{} round trip", mode.as_str());
    }

    #[test]
    fn aes_gcm_roundtrip() {
        roundtrip(EncryptionMode::AeadAes256GcmRtpSize);
    }

    #[test]
    fn xchacha_roundtrip() {
        roundtrip(EncryptionMode::AeadXChaCha20Poly1305RtpSize);
    }

    #[test]
    fn wrong_key_fails() {
        let mode = EncryptionMode::AeadAes256GcmRtpSize;
        let header = [0u8; 12];
        let pkt = encrypt_rtpsize(mode, &[1u8; 32], &header, b"data", 1);
        assert_eq!(
            decrypt_rtpsize(mode, &[2u8; 32], &pkt, 12),
            Err(CryptoError::Decrypt)
        );
    }

    #[test]
    fn tampered_aad_fails() {
        let mode = EncryptionMode::AeadXChaCha20Poly1305RtpSize;
        let key = [9u8; 32];
        let header = [0x80, 0x78, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut pkt = encrypt_rtpsize(mode, &key, &header, b"payload", 3);
        pkt[2] ^= 0xFF; // flip a header byte that is part of the AAD
        assert_eq!(
            decrypt_rtpsize(mode, &key, &pkt, header.len()),
            Err(CryptoError::Decrypt)
        );
    }

    #[test]
    fn too_short_rejected() {
        assert_eq!(
            decrypt_rtpsize(
                EncryptionMode::AeadAes256GcmRtpSize,
                &[0u8; 32],
                &[0u8; 10],
                12
            ),
            Err(CryptoError::TooShort)
        );
    }

    #[test]
    fn mode_negotiation_prefers_aes() {
        let offered = vec![
            "aead_xchacha20_poly1305_rtpsize".to_string(),
            "aead_aes256_gcm_rtpsize".to_string(),
        ];
        assert_eq!(
            EncryptionMode::negotiate(&offered),
            Some(EncryptionMode::AeadAes256GcmRtpSize)
        );
        let only_chacha = vec!["aead_xchacha20_poly1305_rtpsize".to_string()];
        assert_eq!(
            EncryptionMode::negotiate(&only_chacha),
            Some(EncryptionMode::AeadXChaCha20Poly1305RtpSize)
        );
        assert_eq!(EncryptionMode::negotiate(&["nope".to_string()]), None);
    }
}
