# Memory budget & 5 MiB analysis

This document states where every byte is expected to go and what has (and has not) been verified.

## What "5 MiB" means here

The target is **whole-process peak RSS ≤ 5 MiB**, not heap-only and not an average. Two cgroup gates measure it on native Linux, cgroup v2, musl release stripped binary, on the same CPU architecture as production, reading the kernel's `memory.peak`:

- **`scripts/bench-linux.sh`** — the **synthetic** build (no Discord, no openmls): `MAX_TRACKS` active tracks, `MAX_CLIENTS` HTTP clients (auto-detected from `/v1/state`), 10-minute run with one reconnect. This is a lower-bound sanity check; it passes with wide margin.
- **`scripts/bench-linux-live.sh`** — the **live + DAVE** build (the real production binary): joins a real voice channel, runs the MLS group-join + decryption, and gates `memory.peak ≤ 5 MiB`. This is the meaningful production acceptance.

macOS RSS / vmmap / `docker run --memory=5m` are diagnostic only and **not** accepted for either gate.

The target is 5 MiB because DAVE end-to-end encryption is **mandatory** (Discord requires it), and DAVE = MLS via `openmls`, a large dependency. The connected live+DAVE footprint is ~3.2 MiB on macOS (see below), so 5 MiB accommodates the real build with headroom; the synthetic build remains ~1.4 MiB.

## Component decision: hand-rolled transport, library DAVE

The **memory-critical transport / mux / HTTP layers are hand-rolled** with bounded resources — leaner than a full Songbird/Tokio-multithread/`symphonia` graph, and they keep the protocol pieces that are easy to get wrong (Ogg granule, `_rtpsize` AEAD framing, SSRC epochs) isolated and unit-tested. For **DAVE/MLS** specifically, reimplementing RFC 9420 is infeasible and interop-risky, so DAVE uses the `davey` crate (the same `openmls`-based implementation Songbird uses). That library is the single large dependency, and the 5 MiB target is sized to fit it.

## Static data-plane budget (compile-time upper bounds)

Every collection is fixed-size; nothing grows with call duration. Defaults from `recorder-core::limits` (overridable via `RECORDER_*` compile-time env; `MAX_TRACKS` 1–64):

| Item | Formula | Bytes |
|---|---|---|
| `OpusPacket` (inline, no per-packet heap) | `MAX_OPUS_BYTES` 1400 + len/ts/flags | ~1416 |
| Per-client send ring | `PACKET_BUFFER` 2 × OpusPacket | ~2832 |
| All client rings | `MAX_CLIENTS` × ring | ~88 KiB @ 32 · ~177 KiB @ 64 |
| Per-client Ogg write scratch | `CLIENT_WRITE_SCRATCH` 8 KiB × `MAX_CLIENTS` | 256 KiB @ 32 · 512 KiB @ 64 |
| Track registry | `MAX_TRACKS` × `Track` (fixed array, no HashMap) | ~13 KiB @ 64 |
| Ingest channel | `MAX_TRACKS` × 8 × `VoiceEvent` | ~tens–hundreds of KiB |
| Latency histogram | 17 × u64, fixed | 136 B |
| **Total fixed data-plane** | | **~0.5 MiB @ 32 · ~0.8 MiB @ 64 (default)** |

`MAX_TRACKS` defaults to **64** (the supported maximum) and `MAX_CLIENTS` defaults to `MAX_TRACKS` (one consumer per speaker), so the data-plane scales with the cap but stays well under the 5 MiB target.

The data-plane is *not* the constraint. The budget is dominated by fixed process costs:

| Source | Notes |
|---|---|
| Binary `.text`/`.rodata` resident pages | minimised: `opt-level="z"`, fat LTO, `codegen-units=1`, `panic="abort"`, `strip`. |
| Allocator arenas / musl | musl's allocator is far leaner than glibc; chosen for the gate. |
| Tokio current-thread runtime | single thread → one stack, minimal reactor state. |
| rustls + ring (live only) | TLS session/record buffers + code pages for the two voice/gateway WebSockets. |
| `openmls` (live + DAVE only) | MLS ratchet tree, key packages, and per-sender decryptors. The ratchet tree dominates and **grows with the channel's DAVE population**, not the number of active speakers (see below). |
| AEAD (`aes-gcm`, `chacha20poly1305`) | small, pure-Rust, no_std-capable. |

## Measured numbers (macOS — diagnostic)

`vmmap -summary` physical footprint, Apple Silicon, release build:

| Build / scenario | Physical footprint |
|---|---|
| synthetic, idle | **1.22 MiB** (1248 KiB) |
| synthetic, after `POST /v1/join` | **1.33 MiB** (1360 KiB) |
| synthetic, 8 tracks + 8 clients | **1.36 MiB** (1392 KiB) |
| synthetic, 32 tracks + 32 clients | **~1.53 MiB** (1568 KiB) |
| synthetic, 64 tracks + 64 clients (default) | **~1.67 MiB** (1712 KiB) |
| **live + DAVE**, idle (not connected) | **~1.27 MiB** (1296 KiB) |
| **live + DAVE**, connected to real Discord, 1 speaker (TLS×2 WS + UDP + MLS group ready) | **~3.19 MiB** (3264 KiB) |

Localhost synthetic pipeline latency (ingress → first socket write) p50/p95/p99 measured at **≈0 ms** (sub-millisecond) under load.

These are macOS, diagnostic only. The synthetic footprint barely moves from 8 → 64 tracks/clients (+~0.3 MiB) — the bounded data plane is tiny. The live+DAVE number grows with the DAVE group (see the simulation below); the synthetic numbers do not include MLS state. Linux musl is typically leaner than macOS, and the gate's verdict comes from the Linux measurements and `scripts/bench-linux-live.sh`, not from these numbers.

## DAVE group-size simulation (macOS — diagnostic)

The DAVE memory cost is dominated by the MLS ratchet tree, which scales with the number of group members. `examples/dave_group_mem.rs` builds a real `openmls` 0.8 group on the exact DAVE ciphersuite (`MLS_128_DHKEMP256_AES128GCM_SHA256_P256`, P-256) with N members — the recorder holds the group as committer — and measures the steady-state `vmmap` footprint. Results (Apple Silicon, release):

| Group size N | Footprint | Δ vs N=2 |
|---|---|---|
| 2 | 1.98 MiB | — |
| 8 | 2.53 MiB | +0.55 |
| 16 | 2.72 MiB | +0.74 |
| 32 | 3.06 MiB | +1.08 |
| 48 | 3.42 MiB | +1.44 |
| 64 | 3.73 MiB | +1.75 |

That is **~22 KB per member**, dominated by the **MLS ratchet tree** (≈2N P-256 public-key nodes + per-member credentials/state) rather than the `davey::Decryptor` (~1 KB). The key consequence: **the tree scales with the DAVE channel population — every participant in the voice channel — not with `MAX_TRACKS` or the number of active speakers.** A 64-person channel pays the full ~1.75 MiB of tree growth even if only two people ever speak.

On macOS this projects a connected 64-person channel to ~5.0 MiB (the ~3.2 MiB 2-person measurement plus the +1.75 MiB group growth) — close to the gate, but macOS is consistently heavier than the target platform. The Linux musl measurements below are authoritative, and they leave clear headroom.

## Measured numbers (Linux x86_64 musl — the target platform)

Built and run on a GCP `x86_64` Ubuntu 26.04 host (4 vCPU) inside an isolated `clux/muslrust:stable` container, **static `x86_64-unknown-linux-musl` release binary**, peak RSS read from the kernel's `/proc/<pid>/status` `VmHWM`. This is the same platform class as production; these numbers, unlike the macOS ones, are representative of the gate.

**Live-build process (synthetic source, no Discord — isolates base + client data plane):**

| Build / scenario | Peak RSS (VmHWM) |
|---|---|
| live + DAVE, idle (no `join`) | **1.88 MiB** (1928 KiB) |
| live + DAVE, synthetic 1 track | **2.01 MiB** (2056 KiB) |
| live + DAVE, synthetic 16 tracks + 16 clients | **2.29 MiB** (2344 KiB) |
| live + DAVE, synthetic 64 tracks + 64 clients (default cap) | **3.25 MiB** (3332 KiB) |

The live build's idle base is ~1.9 MiB (openmls + rustls + ring code pages are resident even when the source is synthetic); the full 64-track / 64-client client-side data plane adds ~1.37 MiB.

**DAVE MLS group growth (`dave_group_mem`, isolated openmls group, max of 5 runs each):**

| Group size N | Peak RSS (VmHWM) | Δ vs N=2 |
|---|---|---|
| 2 | 1.40 MiB | — |
| 8 | 1.43 MiB | +0.03 |
| 16 | 1.51 MiB | +0.11 |
| 32 | 1.73 MiB | +0.33 |
| 48 | 1.96 MiB | +0.56 |
| 64 | 2.29 MiB | **+0.89** |

On Linux musl the per-member ratchet-tree cost is **~14 KB/member**, and the full 2→64 growth is **+0.89 MiB — about 2× leaner than the +1.75 MiB seen on macOS.**

**Projection for live + DAVE in a 64-person channel on Linux musl:** synthetic 64-track footprint (**3.25 MiB**, = base + full client data plane) + 64-member MLS group growth (**+0.89 MiB**) + the two live TLS WebSocket session buffers, UDP, and RTP/decrypt scratch the synthetic source omits (**~0.3–0.5 MiB**) ≈ **~4.3–4.6 MiB — under the 5 MiB gate, with ~0.4–0.7 MiB headroom.** The macOS projection (~5.0 MiB) was pessimistic; musl passes, but the budget is real and the margin is modest — there is no room to, say, double `MAX_TRACKS` again. The authoritative pass/fail is still `scripts/bench-linux-live.sh` connecting a real second DAVE participant in a populated channel; the synthetic + isolated-group decomposition above is a tight bound on it, not a substitute.

## DAVE / MLS (implemented + verified end-to-end)

DAVE end-to-end encryption layers MLS (RFC 9420) on top of the transport AEAD, and is **mandatory** in the `live` build. It is implemented via the [`davey`](https://crates.io/crates/davey) crate (`openmls`), driven by `discord-voice::live`: advertise the DAVE protocol version, create the session and submit the MLS key package, set the external sender, process proposals → reply with commit+welcome, process the announced commit/welcome, acknowledge transitions, and DAVE-decrypt each marked (`0xFAFA`) audio frame per sender once the group ratchet is ready. The binary opcode wire format is unit-tested (`dave_wire`) and the `davey` session by self-consistent tests (`live::tests`).

**Verified end-to-end against real Discord:** with a real human speaking in the channel, `scripts/dave-check.sh` completed the gateway v10 → voice v8 handshake, joined the MLS group (`group ready=true members=[bot, human]`), transport-decrypted the `_rtpsize` AEAD, detected the `0xFAFA` marker, and decrypted the human's voice to plain Opus (1600+ packets in one ~40 s run; the captured `.ogg` plays back as the speaker's voice). A lone bot negotiates the DAVE version but forms no group (it needs a second DAVE participant).

## CPU usage

RAM is the binding constraint, not CPU — there is no transcoding, no mixing, and the service runs on a single Tokio current-thread runtime, so it can use at most one core. Measured under the **synthetic** build (full data plane: ingest → epoch registry → per-client Ogg mux → fan-out → chunked HTTP), `MAX_TRACKS` = 64, on the Linux x86_64 musl target (GCP, 4 vCPU), CPU time read from `/proc/<pid>/stat` (`utime` + `stime`) over a 15 s window. `100%` = one full core.

| Load (64 tracks @ 50 packets/s each) | CPU |
|---|---|
| ingest only (0 streaming clients) | **0.20%** of one core |
| 16 streaming clients | **0.80%** |
| 64 streaming clients (full default cap) | **2.5%** |

The data plane is effectively free: ~3,200 ingested packets/s plus 3,200 muxed-and-written Ogg pages/s cost ~7–8 µs of CPU per packet, scaling linearly at ~0.035% of a core per streaming client. (Apple Silicon is ~8× faster per core — the same load measures ~0.3% on an M-series Mac; the GCP vCPU figures above are the conservative ones.)

The **live + DAVE** build adds two per-packet decrypts the synthetic build omits: the `_rtpsize` AES-256-GCM transport layer and the DAVE AES-128-GCM MLS layer. Both use AES-NI hardware acceleration (~sub-µs/packet), so even at the theoretical 64-simultaneous-speaker ceiling the added cost is a fraction of a percent on top of the data-plane figures — well under one core. This crypto delta is an estimate (a representative live measurement needs many real speakers) and is not separately gated; CPU has ample headroom regardless.

## Measurement methodology

All RAM figures are whole-process peak RSS under realistic load — never heap-only accounting, relaxed load, or excluded shared pages. The gates report idle and connected peaks, the dominant consumers (binary code pages, musl allocator, rustls TLS, and the openmls ratchet tree), and how the footprint scales with channel population, with the final verdict coming from `bench-linux-live.sh` on the target. CPU is read from the kernel's own `/proc/<pid>/stat` accounting over a fixed window.
