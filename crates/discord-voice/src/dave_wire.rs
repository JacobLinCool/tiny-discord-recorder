//! DAVE binary WebSocket frame wire format (voice gateway v8). Feature `live`.
//!
//! Per the Discord voice docs, DAVE opcodes that carry raw MLS bytes use binary
//! frames:
//! * server → client (25, 27, 29, 30): `[sequence_number: u16 BE][opcode: u8][payload]`
//! * client → server (26, 28): `[opcode: u8][payload]`
//!
//! The small structured DAVE opcodes (21, 22, 23, 24, 31) are plain JSON text
//! frames and are handled in `live.rs`, not here.

/// DAVE binary opcodes.
pub mod op {
    pub const MLS_EXTERNAL_SENDER: u8 = 25;
    pub const MLS_KEY_PACKAGE: u8 = 26;
    pub const MLS_PROPOSALS: u8 = 27;
    pub const MLS_COMMIT_WELCOME: u8 = 28;
    pub const MLS_ANNOUNCE_COMMIT_TRANSITION: u8 = 29;
    pub const MLS_WELCOME: u8 = 30;
}

/// A decoded inbound DAVE binary frame (server → client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaveBinaryIn {
    /// Op 25: the external sender's serialised MLS `ExternalSender`.
    ExternalSender { external_sender: Vec<u8> },
    /// Op 27: add/remove proposals broadcast by the external sender.
    Proposals { append: bool, proposals: Vec<u8> },
    /// Op 29: the winning commit for an epoch transition.
    AnnounceCommit { transition_id: u16, commit: Vec<u8> },
    /// Op 30: a Welcome delivering us into the group.
    Welcome {
        transition_id: u16,
        welcome: Vec<u8>,
    },
}

/// Parse a server→client DAVE binary frame. Returns the sequence number and the
/// decoded event, or `None` if the opcode is not a known inbound DAVE opcode.
pub fn parse_inbound(frame: &[u8]) -> Option<(u16, DaveBinaryIn)> {
    if frame.len() < 3 {
        return None;
    }
    let seq = u16::from_be_bytes([frame[0], frame[1]]);
    let opcode = frame[2];
    let payload = &frame[3..];
    let event = match opcode {
        op::MLS_EXTERNAL_SENDER => DaveBinaryIn::ExternalSender {
            external_sender: payload.to_vec(),
        },
        op::MLS_PROPOSALS => {
            let optype = *payload.first()?;
            let append = match optype {
                0 => true,
                1 => false,
                _ => return None,
            };
            DaveBinaryIn::Proposals {
                append,
                proposals: payload[1..].to_vec(),
            }
        }
        op::MLS_ANNOUNCE_COMMIT_TRANSITION => {
            if payload.len() < 2 {
                return None;
            }
            DaveBinaryIn::AnnounceCommit {
                transition_id: u16::from_be_bytes([payload[0], payload[1]]),
                commit: payload[2..].to_vec(),
            }
        }
        op::MLS_WELCOME => {
            if payload.len() < 2 {
                return None;
            }
            DaveBinaryIn::Welcome {
                transition_id: u16::from_be_bytes([payload[0], payload[1]]),
                welcome: payload[2..].to_vec(),
            }
        }
        _ => return None,
    };
    Some((seq, event))
}

/// Encode an outbound op 26 (key package) frame: `[26][key_package]`.
pub fn encode_key_package(key_package: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + key_package.len());
    v.push(op::MLS_KEY_PACKAGE);
    v.extend_from_slice(key_package);
    v
}

/// Encode an outbound op 28 (commit + optional welcome) frame.
pub fn encode_commit_welcome(commit: &[u8], welcome: Option<&[u8]>) -> Vec<u8> {
    let wlen = welcome.map_or(0, <[u8]>::len);
    let mut v = Vec::with_capacity(1 + commit.len() + wlen);
    v.push(op::MLS_COMMIT_WELCOME);
    v.extend_from_slice(commit);
    if let Some(w) = welcome {
        v.extend_from_slice(w);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_external_sender_with_seq_prefix() {
        // seq=0x0007, opcode=25, payload=DEADBEEF
        let frame = [0x00, 0x07, 25, 0xDE, 0xAD, 0xBE, 0xEF];
        let (seq, ev) = parse_inbound(&frame).unwrap();
        assert_eq!(seq, 7);
        assert_eq!(
            ev,
            DaveBinaryIn::ExternalSender {
                external_sender: vec![0xDE, 0xAD, 0xBE, 0xEF]
            }
        );
    }

    #[test]
    fn parse_proposals_append_and_revoke() {
        let append = [0x00, 0x01, 27, 0, 0xCA, 0xFE];
        let (_, ev) = parse_inbound(&append).unwrap();
        assert_eq!(
            ev,
            DaveBinaryIn::Proposals {
                append: true,
                proposals: vec![0xCA, 0xFE]
            }
        );
        let revoke = [0x00, 0x01, 27, 1, 0xBE];
        let (_, ev) = parse_inbound(&revoke).unwrap();
        assert_eq!(
            ev,
            DaveBinaryIn::Proposals {
                append: false,
                proposals: vec![0xBE]
            }
        );
    }

    #[test]
    fn parse_announce_commit_and_welcome_transition_id() {
        let commit = [0x12, 0x34, 29, 0x00, 0x05, 0xAA, 0xBB];
        let (seq, ev) = parse_inbound(&commit).unwrap();
        assert_eq!(seq, 0x1234);
        assert_eq!(
            ev,
            DaveBinaryIn::AnnounceCommit {
                transition_id: 5,
                commit: vec![0xAA, 0xBB]
            }
        );
        let welcome = [0x00, 0x00, 30, 0x00, 0x09, 0x01, 0x02, 0x03];
        let (_, ev) = parse_inbound(&welcome).unwrap();
        assert_eq!(
            ev,
            DaveBinaryIn::Welcome {
                transition_id: 9,
                welcome: vec![0x01, 0x02, 0x03]
            }
        );
    }

    #[test]
    fn unknown_opcode_is_none() {
        assert!(parse_inbound(&[0x00, 0x00, 99, 0x01]).is_none());
        assert!(parse_inbound(&[0x00]).is_none());
    }

    #[test]
    fn encode_outbound_frames() {
        assert_eq!(encode_key_package(&[0xAA, 0xBB]), vec![26, 0xAA, 0xBB]);
        assert_eq!(
            encode_commit_welcome(&[0x11], Some(&[0x22, 0x33])),
            vec![28, 0x11, 0x22, 0x33]
        );
        assert_eq!(encode_commit_welcome(&[0x11], None), vec![28, 0x11]);
    }
}
