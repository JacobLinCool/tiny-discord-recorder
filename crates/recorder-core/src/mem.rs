//! In-process memory self-report for `GET /v1/state`.
//!
//! On Linux we parse `/proc/self/status` for `VmRSS` (current resident) and
//! `VmHWM` (peak resident). These include shared pages and are a useful live
//! gauge, but they are **not** the acceptance number — the authoritative 5 MiB
//! gate is the cgroup `memory.peak` read by `scripts/bench-linux*.sh`.
//!
//! On non-Linux targets we report `None`; macOS footprint is obtained out of
//! band with `vmmap`/`footprint` (see `scripts/dev-macos.sh`) and is diagnostic
//! only — it never substitutes for the Linux gate.
//!
//! This is the *only* place that touches OS-specific files, kept behind
//! `cfg(target_os)` so the rest of the core stays platform-agnostic.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    /// Current resident set size in bytes, if the OS exposes it cheaply.
    pub rss_bytes: Option<u64>,
    /// Peak resident set size in bytes since process start, if available.
    pub peak_rss_bytes: Option<u64>,
    /// Human-readable provenance of these numbers.
    pub source: &'static str,
}

/// Sample current/peak process memory.
pub fn process_memory() -> ProcessMemory {
    #[cfg(target_os = "linux")]
    {
        linux::read()
    }
    #[cfg(not(target_os = "linux"))]
    {
        ProcessMemory {
            rss_bytes: None,
            peak_rss_bytes: None,
            source: "unavailable on this OS; use vmmap (macOS) or the Linux gate",
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::ProcessMemory;

    pub fn read() -> ProcessMemory {
        let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        ProcessMemory {
            rss_bytes: field_kib(&text, "VmRSS:").map(|k| k * 1024),
            peak_rss_bytes: field_kib(&text, "VmHWM:").map(|k| k * 1024),
            source: "/proc/self/status (VmRSS/VmHWM)",
        }
    }

    /// Parse a `Key:   N kB` line into N (kibibytes).
    fn field_kib(text: &str, key: &str) -> Option<u64> {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                let num: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
                return num.parse().ok();
            }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_status_fields() {
            let sample = "Name:\trecorder\nVmHWM:\t   2048 kB\nVmRSS:\t   1500 kB\n";
            assert_eq!(field_kib(sample, "VmRSS:"), Some(1500));
            assert_eq!(field_kib(sample, "VmHWM:"), Some(2048));
            assert_eq!(field_kib(sample, "Missing:"), None);
        }
    }
}
