//! Discord Voice Gateway v8 transport for the recorder.
//!
//! The crate is split into pure, fully-tested protocol/crypto modules and an
//! optional live transport:
//! * [`protocol`] — gateway/voice opcodes, minimal intents, payload serde.
//! * [`crypto`] — `_rtpsize` AEAD decryption (AES-256-GCM, XChaCha20-Poly1305).
//! * [`ip_discovery`] — the UDP ip:port discovery exchange.
//! * [`dave`] — a pure, unit-tested DAVE *transition-signalling* state machine
//!   (version negotiation + prepare/execute handshake). The real MLS frame
//!   crypto is provided by the `davey` crate in the `live` build below.
//! * [`source`] — the [`source::VoiceSource`]-style event stream consumed by the
//!   recorder, with a synthetic implementation for tests.
//! * `dave_wire` / `live` (feature `live`) — the real TLS/WebSocket/UDP
//!   connection plus full **DAVE E2EE** (MLS via `davey`/`openmls`): binary
//!   opcode framing, the MLS group-join lifecycle, and per-sender frame
//!   decryption. Verifiable against Discord (`scripts/dave-check.sh`); gated out
//!   of the default build.

#![forbid(unsafe_code)]

pub mod crypto;
pub mod dave;
pub mod ip_discovery;
pub mod protocol;
pub mod source;

#[cfg(feature = "live")]
pub mod dave_wire;
#[cfg(feature = "live")]
pub mod live;
#[cfg(feature = "live")]
mod ws;

pub use crypto::EncryptionMode;
pub use source::{SyntheticSource, VoiceEvent};
