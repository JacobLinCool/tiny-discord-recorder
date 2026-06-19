//! DAVE (Discord Audio & Video End-to-End Encryption) transition-signalling
//! helper — a small, standalone, unit-tested state machine for version
//! negotiation and the prepare/execute *transition* handshake.
//!
//! The **real** DAVE/MLS implementation used by the live transport is the
//! `davey` crate (MLS via `openmls`), driven by [`crate::live`]; that is what
//! actually joins the MLS group and decrypts audio. This module is kept as a
//! lightweight, dependency-free reference for the transition logic and its
//! `decrypt` is a passthrough/opaque stub — it is **not** on the live path.

/// Highest DAVE protocol version whose *signalling* this build understands.
pub const MAX_SIGNALLED_VERSION: u8 = 1;

/// Highest version we can actually *decrypt*. 0 = transport-only (no MLS).
pub const MAX_DECRYPTABLE_VERSION: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaveError {
    /// A non-zero DAVE version is active but MLS frame decryption is unbuilt.
    MlsNotImplemented,
}

/// Tracks the negotiated DAVE protocol version and any in-flight transition.
#[derive(Debug, Clone)]
pub struct DaveSession {
    protocol_version: u8,
    pending: Option<PendingTransition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingTransition {
    transition_id: u16,
    target_version: u8,
}

/// What the caller should do after feeding a DAVE signalling op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaveAction {
    /// Nothing further required.
    None,
    /// Reply with a `DAVE Transition Ready` for this transition id.
    SendTransitionReady { transition_id: u16 },
}

impl DaveSession {
    /// Start from the version Discord reported in `Session Description`.
    pub fn new(initial_version: u8) -> Self {
        DaveSession {
            protocol_version: initial_version,
            pending: None,
        }
    }

    pub fn protocol_version(&self) -> u8 {
        self.protocol_version
    }

    /// True when audio is end-to-end encrypted and we lack the MLS keys.
    pub fn is_opaque(&self) -> bool {
        self.protocol_version > MAX_DECRYPTABLE_VERSION
    }

    /// Handle `DAVE Prepare Transition` (op 21): record the upcoming version and
    /// acknowledge readiness.
    pub fn on_prepare_transition(&mut self, transition_id: u16, target_version: u8) -> DaveAction {
        self.pending = Some(PendingTransition {
            transition_id,
            target_version,
        });
        DaveAction::SendTransitionReady { transition_id }
    }

    /// Handle `DAVE Execute Transition` (op 22): apply the prepared version.
    pub fn on_execute_transition(&mut self, transition_id: u16) -> DaveAction {
        if let Some(p) = self.pending.take() {
            if p.transition_id == transition_id {
                self.protocol_version = p.target_version;
            }
        }
        DaveAction::None
    }

    /// Attempt to recover plaintext Opus from a transport-decrypted frame.
    /// Passthrough when E2EE is off; otherwise the honest unimplemented path.
    pub fn decrypt<'a>(&self, frame: &'a [u8]) -> Result<&'a [u8], DaveError> {
        if self.is_opaque() {
            Err(DaveError::MlsNotImplemented)
        } else {
            Ok(frame)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_is_passthrough() {
        let s = DaveSession::new(0);
        assert!(!s.is_opaque());
        assert_eq!(s.decrypt(b"opus").unwrap(), b"opus");
    }

    #[test]
    fn nonzero_version_is_opaque_and_unimplemented() {
        let s = DaveSession::new(1);
        assert!(s.is_opaque());
        assert_eq!(s.decrypt(b"opus"), Err(DaveError::MlsNotImplemented));
    }

    #[test]
    fn transition_handshake_updates_version() {
        let mut s = DaveSession::new(0);
        let act = s.on_prepare_transition(7, 1);
        assert_eq!(act, DaveAction::SendTransitionReady { transition_id: 7 });
        // Version only changes once the execute arrives.
        assert_eq!(s.protocol_version(), 0);
        s.on_execute_transition(7);
        assert_eq!(s.protocol_version(), 1);
        assert!(s.is_opaque());
    }

    #[test]
    fn execute_with_mismatched_id_is_ignored() {
        let mut s = DaveSession::new(0);
        s.on_prepare_transition(7, 1);
        s.on_execute_transition(8); // wrong id
        assert_eq!(s.protocol_version(), 0);
    }
}
