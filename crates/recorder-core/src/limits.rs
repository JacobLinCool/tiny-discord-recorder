//! Compile-time resource ceilings. **Every** collection in the recorder is
//! bounded by one of these; there are no unbounded `Vec`/channel/cache anywhere
//! in the data plane. They can be lowered (never silently raised at runtime) by
//! editing these constants or overriding them at build time via the matching
//! `RECORDER_*` environment variables consumed by `option_env!`.

/// Resolve a `usize` constant from an optional compile-time env override.
const fn env_usize(opt: Option<&str>, default: usize) -> usize {
    match opt {
        Some(s) => match konst_parse(s.as_bytes(), 0, 0) {
            Some(v) => v,
            None => default,
        },
        None => default,
    }
}

/// Tiny const-fn base-10 parser (std's `parse` is not const).
const fn konst_parse(bytes: &[u8], i: usize, acc: usize) -> Option<usize> {
    if i >= bytes.len() {
        if i == 0 {
            return None;
        }
        return Some(acc);
    }
    let d = bytes[i];
    if d < b'0' || d > b'9' {
        return None;
    }
    konst_parse(bytes, i + 1, acc * 10 + (d - b'0') as usize)
}

/// Maximum simultaneously-tracked speakers. Default 64 (the supported maximum);
/// lower it with `RECORDER_MAX_TRACKS` to shrink the footprint.
pub const MAX_TRACKS: usize = env_usize(option_env!("RECORDER_MAX_TRACKS"), 64);

/// Maximum concurrent HTTP streaming clients across all tracks. **Defaults to
/// `MAX_TRACKS`** (one consumer per speaker) so the client cap scales with the
/// track cap; override independently with `RECORDER_MAX_CLIENTS`.
pub const MAX_CLIENTS: usize = env_usize(option_env!("RECORDER_MAX_CLIENTS"), MAX_TRACKS);

/// Opus packets buffered per track and per client before the oldest is dropped.
/// Default 2 — just enough to absorb scheduler jitter without adding latency.
pub const PACKET_BUFFER: usize = env_usize(option_env!("RECORDER_PACKET_BUFFER"), 2);

/// Hard cap on a single Opus packet we will accept from the wire (bytes). Larger
/// frames are dropped as corrupt; Discord packets are far below the UDP MTU.
pub const MAX_OPUS_BYTES: usize = env_usize(option_env!("RECORDER_MAX_OPUS_BYTES"), 1400);

/// Maximum JSON request body the HTTP API will read (bytes).
pub const MAX_REQUEST_BODY: usize = env_usize(option_env!("RECORDER_MAX_REQUEST_BODY"), 4096);

/// Per-client socket scratch buffer for Ogg pages (bytes). One page of Opus is
/// well under this; it never grows.
pub const CLIENT_WRITE_SCRATCH: usize = 8 * 1024;

const _: () = {
    assert!(
        MAX_TRACKS >= 1 && MAX_TRACKS <= 64,
        "MAX_TRACKS out of range"
    );
    assert!(
        MAX_CLIENTS >= 1 && MAX_CLIENTS <= 64,
        "MAX_CLIENTS out of range"
    );
    assert!(
        PACKET_BUFFER >= 1 && PACKET_BUFFER <= 8,
        "PACKET_BUFFER out of range"
    );
    assert!(MAX_OPUS_BYTES >= 64, "MAX_OPUS_BYTES too small");
};
