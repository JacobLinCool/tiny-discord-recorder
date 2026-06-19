# Tiny Discord Recorder

A single-binary HTTP service that joins **one** Discord voice channel on demand and streams **each speaker as an independent, low-latency `audio/ogg; codecs=opus` HTTP stream**. No mixing, no transcoding, no disk — transport + DAVE end-to-end decryption, then raw Opus repackaged into Ogg.

Built in Rust for a **whole-process peak RSS of 5 MiB** on native Linux (musl) — the production `live` build includes mandatory DAVE E2EE (MLS via `openmls`) and measures ~3.2 MiB connected. macOS (Apple Silicon) is fully supported for day-to-day development.

> ## ⚠️ Legal: consent & notification are mandatory
>
> This tool captures people's voices. **You, the deployer, are solely responsible** for obtaining every consent required in all applicable jurisdictions (many places require all-party consent to record audio) and for **clearly informing participants that their voice is being captured** before recording. Recording people without a lawful basis may be a crime. This software provides no legal cover. Do not deploy it where you cannot meet these obligations.

## What it does / does not do

- **Does**: one voice channel at a time; per-SSRC → per-user tracks with epochs; bounded everything; chunked Ogg/Opus HTTP streaming with correct 48 kHz granule positions; reconnect/epoch handling; a JSON control API with bearer auth.
- **Does not**: mix audio, decode/re-encode Opus, write to disk, use a database or FFmpeg, or record more than one channel per process.

## Architecture

```mermaid
flowchart LR
    Discord(["Discord voice channel"])
    Synthetic["SyntheticSource<br/>(tests / bench)"]

    subgraph dv["discord-voice (live transport)"]
        Net["gateway v10 · voice v8 · UDP<br/>_rtpsize AEAD · DAVE E2EE (MLS / openmls)"]
    end

    subgraph core["recorder-core (bounded data plane)"]
        Ingest["ingest task"]
        Reg["TrackRegistry<br/>SSRC→user + epochs"]
        Stats["DropCounters · LatencyHistogram"]
        Ring["per-client BoundedRing(2)<br/>drop-oldest · never backpressures"]
    end

    Mux["OggOpusMuxer<br/>TOC granule · EOS chaining"]
    Clients(["HTTP clients"])

    Discord -->|"transport + DAVE decrypt → plain Opus"| Net
    Synthetic -.->|"same VoiceEvent stream"| Net
    Net -->|"VoiceEvent (bounded mpsc)"| Ingest
    Ingest --> Reg
    Ingest --> Stats
    Ingest -->|"fan-out per SSRC"| Ring
    Ring --> Mux
    Mux -->|"chunked audio/ogg; codecs=opus"| Clients
```

Workspace crates:

| Crate | Role | Tested |
|---|---|---|
| `ogg-opus` | Ogg/Opus muxer: TOC→granule, EOS/chaining, CRC; `scan` validator | unit + validity |
| `rtp` | RTP header parse, SSRC, loss/discontinuity tracking | unit |
| `recorder-core` | bounded ring, epoched track/SSRC registry, latency histogram, limits, `/proc` mem | unit |
| `discord-voice` | gateway/voice opcodes, intents, AEAD (`_rtpsize`), IP discovery, DAVE E2EE (MLS via `davey`/`openmls`), binary `dave_wire`, live transport, `VoiceSource` | unit (AEAD round-trip, DAVE wire, davey session) + live |
| `http-stream` | hand-rolled HTTP/1.1: bounded reads, bearer auth, unified errors, chunked | unit (loopback) |
| `recorder` | binary: config, single-session lifecycle, fan-out, routes | unit + **end-to-end** |

See [`docs/MEMORY_BUDGET.md`](docs/MEMORY_BUDGET.md) for the byte budget and the full 5 MiB analysis, and [`docs/INTENTS.md`](docs/INTENTS.md) for least-privilege gateway intents (only `GUILDS | GUILD_VOICE_STATES` = `129`; **no** privileged `GUILD_MEMBERS`).

## HTTP API

JSON; every endpoint except `GET /healthz` requires `Authorization: Bearer $RECORDER_API_TOKEN`. Full spec: [`openapi.yaml`](openapi.yaml) (OpenAPI 3.1).

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/` | web control panel — a self-contained HTML UI for the API plus in-browser per-speaker playback (no auth; the page holds no secrets) |
| `GET` | `/healthz` | liveness (no auth) |
| `POST` | `/v1/join` | `{guild_id, channel_id}` — join (201; 200 if already; 409 if a different channel is active) |
| `DELETE` | `/v1/leave` | leave (409 if none) |
| `GET` | `/v1/state` | connection, ids+names, uptime, reconnects, active tracks/clients, drop counters, current/peak memory, latency percentiles |
| `GET` | `/v1/tracks` | list tracks |
| `GET` | `/v1/tracks/{id}` | track detail (ids, names with id-fallback, ssrc, epoch, codec, stream_url, …) |
| `GET` | `/v1/tracks/{id}/stream` | live `audio/ogg; codecs=opus` chunked stream |

Unified error envelope: `{"error":{"status":<int>,"code":"<str>","message":"<str>"}}`.

### Web control panel

Open <http://127.0.0.1:7700/> in a browser for a self-contained UI that drives the API (join/leave, live state at 1 s refresh, track list) and plays any speaker's stream in-browser. Enter the API token once; it is kept only in the browser and sent as `Authorization: Bearer`.

In-browser playback uses **WebCodecs** for low latency: the page `fetch`es the stream, demuxes the Ogg pages, decodes Opus with `AudioDecoder`, and feeds an `AudioWorklet` ring buffer that holds a small (~150 ms) jitter buffer and drops to stay near the live edge — typically well under a second end-to-end. The decoder auto-recovers from the occasional undecodable packet without stopping playback. Browsers without WebCodecs (`AudioDecoder` / `AudioWorklet`) fall back to a plain `<audio>` element; since that cannot send an `Authorization` header, the fallback passes the token to the stream endpoint as a `?token=` query parameter (accepted on that endpoint only; control endpoints stay header-only, and the query string is never logged).

### Quick start (synthetic, no Discord)

```bash
RECORDER_API_TOKEN=dev RECORDER_SYNTHETIC=1 cargo run --release -p recorder
# open http://127.0.0.1:7700/ in a browser, or use the API directly:
curl -H 'Authorization: Bearer dev' -XPOST -d '{"guild_id":"111","channel_id":"222"}' \
     http://127.0.0.1:7700/v1/join
curl -H 'Authorization: Bearer dev' http://127.0.0.1:7700/v1/tracks
curl -H 'Authorization: Bearer dev' http://127.0.0.1:7700/v1/tracks/1/stream --output - | mpv -
```

### Live Discord (+ DAVE E2EE)

Requires building with the `live` feature and a bot token. DAVE end-to-end encryption (MLS via `davey`/`openmls`) is **mandatory and always on** in `live` builds — Discord requires it, so it is not configurable.

```bash
DISCORD_BOT_TOKEN=... RECORDER_API_TOKEN=dev \
  cargo run --release --features live -p recorder
```

The simultaneous-speaker cap defaults to **64** (the supported maximum). To shrink the footprint, lower it at build time (1–64):

```bash
RECORDER_MAX_TRACKS=16 cargo build --release --features live -p recorder
```

Verify the live connection + DAVE handshake against real Discord (reads `.env`, see `.env.example`):

```bash
./scripts/dave-check.sh   # joins a voice channel, runs the MLS lifecycle, captures decrypted Opus
```

To observe the full MLS group-join and decrypt real audio, have a normal Discord client join the same channel and speak while it runs; the captured per-speaker Opus is written to a playable `.ogg`.

## Configuration (environment)

| Var | Default | Meaning |
|---|---|---|
| `RECORDER_API_TOKEN` | *(required)* | Bearer token for the API |
| `RECORDER_BIND` | `127.0.0.1:7700` | Bind address (use `0.0.0.0:7700` in containers) |
| `DISCORD_BOT_TOKEN` | – | Bot token (live mode); never logged |
| `RECORDER_SYNTHETIC` | `0` | `1` to use the synthetic source |
| `RECORDER_GUILD_ALLOWLIST` | *(empty=all)* | comma-separated guild ids |
| `RECORDER_CHANNEL_ALLOWLIST` | *(empty=all)* | comma-separated channel ids |

DAVE E2EE is mandatory in `live` builds and has no toggle.

Compile-time caps (set via env at build time): `RECORDER_MAX_TRACKS` (default 64, range 1–64 — simultaneous speakers), `RECORDER_MAX_CLIENTS` (defaults to `MAX_TRACKS` — one consumer per speaker), `RECORDER_PACKET_BUFFER` (2), `RECORDER_MAX_OPUS_BYTES` (1400), `RECORDER_MAX_REQUEST_BODY` (4096). The synthetic load test and `scripts/bench-linux.sh` auto-scale to whatever `MAX_TRACKS`/`MAX_CLIENTS` the binary was built with.

## Build & test

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

macOS one-shot (fmt + clippy + test + release + footprint diagnostics):

```bash
./scripts/dev-macos.sh
```

### Linux release artifact (production)

```bash
rustup target add aarch64-unknown-linux-musl   # or x86_64-unknown-linux-musl
cargo build --release --features live --target aarch64-unknown-linux-musl -p recorder
```

### Docker (multi-arch, scratch image)

```bash
docker buildx build --platform linux/arm64,linux/amd64 -t recorder:latest .
docker run --rm -e RECORDER_API_TOKEN=dev -e DISCORD_BOT_TOKEN=... -p 7700:7700 recorder:latest
```

The final image is `scratch` + the stripped static musl binary + CA certs + a non-root user (uid 65532).

### RAM gates (5 MiB, authoritative on native Linux)

The whole-process peak-RSS target is **5 MiB**, measured by cgroup v2 `memory.peak` on native Linux with the musl release binary. macOS / Docker-Desktop numbers, and `docker run --memory=5m`, are **not** accepted.

**Synthetic build** (lower-bound sanity check; passes with wide margin):

```bash
sudo ./scripts/bench-linux.sh 600   # cgroup v2, hard memory.max=5242880, MAX_TRACKS-track / MAX_CLIENTS-client (auto-scaled) / 10-min / reconnect
```

**Live + DAVE build** (the meaningful production acceptance — real Discord, MLS active):

```bash
RECORDER_MAX_TRACKS=32 cargo build --release --features live --target aarch64-unknown-linux-musl -p recorder
sudo -E ./scripts/bench-linux-live.sh 600   # reads DISCORD_* from .env; joins a real channel; gates memory.peak ≤ 5 MiB
```

Both **pass only if** functionally correct (connected / DAVE group formed), not OOM-killed, and `memory.peak ≤ 5242880`. The live gate runs the cgroup with headroom in `memory.max` (so a transient openmls/TLS spike doesn't flakily OOM) and gates on the measured `memory.peak`. For a representative DAVE decryption load, have people speaking in the channel. For reference, a connected DAVE session was ~3.2 MiB on macOS (idle ~1.3 MiB); Linux musl is leaner — see the benchmarks below.

## Memory benchmarks

All figures are **whole-process peak RSS**. The Linux figures are the meaningful ones: a static `x86_64-unknown-linux-musl` release binary on a GCP Ubuntu host, `VmHWM` from `/proc/<pid>/status`. macOS (`vmmap` physical footprint, Apple Silicon) is shown only as a diagnostic contrast. Full method and tables: [`docs/MEMORY_BUDGET.md`](docs/MEMORY_BUDGET.md).

**DAVE MLS group cost scales with the channel's *population*, not with active speakers** — the `openmls` ratchet tree (≈2N P-256 nodes) dominates, at ~14 KB/member on musl. A full 64-person channel adds only **+0.89 MiB** over a 2-person one on Linux (about half the macOS cost):

```mermaid
xychart-beta
    title "DAVE MLS group footprint vs channel population (isolated openmls group)"
    x-axis "DAVE participants in channel" [2, 8, 16, 32, 48, 64]
    y-axis "Peak RSS (MiB)" 0 --> 4
    line [1.40, 1.43, 1.51, 1.73, 1.96, 2.29]
    line [1.98, 2.53, 2.72, 3.06, 3.42, 3.73]
```

Upper line is macOS, lower line is Linux musl (the target).

The live build's process footprint under synthetic load (no Discord) isolates the base + client-side data plane — ~1.9 MiB resident base (openmls + rustls code pages), growing to ~3.25 MiB at the full 64-track / 64-client default cap:

```mermaid
xychart-beta
    title "Live build footprint vs synthetic load (Linux musl)"
    x-axis "synthetic tracks + clients" ["idle", "1", "16", "64"]
    y-axis "Peak RSS (MiB)" 0 --> 4
    bar [1.88, 2.01, 2.29, 3.25]
```

Composing the two gives a tight upper bound for the real production scenario — live + DAVE in a fully-populated 64-person channel — against the 5 MiB gate. Each bar adds the next contributor cumulatively:

```mermaid
xychart-beta
    title "Projected live+DAVE @ 64-person channel on Linux musl, vs 5 MiB gate"
    x-axis ["base (idle)", "+ data plane (64trk)", "+ MLS group (64 ppl)", "+ TLS/UDP/RTP", "5 MiB GATE"]
    y-axis "Peak RSS (MiB)" 0 --> 5.5
    bar [1.88, 3.25, 4.14, 4.55, 5.00]
```

Projected **~4.3–4.6 MiB — under the 5 MiB gate with ~0.4–0.7 MiB headroom.** The margin is real but modest; this is why `MAX_TRACKS` stays at 64 rather than going higher. The authoritative pass/fail is `scripts/bench-linux-live.sh` with a real second DAVE participant in a populated channel; the decomposition above is a bound on it, not a substitute.

## Testing & verification

**`cargo test --workspace` runs 83 tests** (+ 33 more under `--features live`), covering: Opus TOC→granule for 2.5–60 ms and multi-frame packets; Ogg page CRC (catalogued vector + bitwise cross-check); EOS/chaining; the `scan` validator; RTP parse and loss/DTX-discontinuity detection; SSRC reuse / same-user-new-SSRC epoch bumps (no cross-wiring); bounded ring drop-oldest; latency percentiles; AEAD `_rtpsize` round-trip + AAD-tamper rejection for AES-256-GCM and XChaCha20-Poly1305; intents = 129; the DAVE binary wire format and `davey` session; HTTP auth / error envelope / chunked framing; and a **full in-process end-to-end test** (join → synthetic per-speaker ingest → chunked Ogg stream validated as legal Ogg/Opus, plus 200/409 idempotency and auth). `cargo fmt --check` and `cargo clippy -D warnings` are clean (default and `live`).

**DAVE E2EE is verified end-to-end against real Discord.** It is implemented for the `live` build via the `davey` crate (MLS/`openmls`, Discord-interoperable, the same library Songbird uses). With a normal Discord client speaking in the channel, `scripts/dave-check.sh` completes the gateway v10 → voice v8 handshake, **joins the MLS group** (`group ready=true members=[bot, human]`), transport-decrypts the `_rtpsize` AEAD, detects the DAVE `0xFAFA` frame marker, and **decrypts the speaker's voice to plain Opus** (1600+ Opus packets recovered in one ~40 s run; the captured `.ogg` plays back as the speaker's voice).

Correct interop depends on matching several exact Discord behaviours (all handled in `discord-voice::live`):

- connect the voice WS to the **endpoint's port** (e.g. `:2087`), not 443 — a session allocated on one port is rejected (close 4006) on another;
- voice v8 heartbeat must be `{op:3,d:{t,seq_ack}}` (the legacy integer form is rejected with 4006);
- send a periodic **UDP keepalive** (4-byte big-endian SSRC every 5 s) or the server delivers no audio;
- create the `DaveSession` + submit the key package **immediately** on a DAVE channel (Discord may send external-sender + proposals with no `PrepareEpoch`);
- the `_rtpsize` AEAD AAD is the RTP header **plus only the 4-byte extension preamble** — the extension *words* are encrypted and stripped after decrypt;
- map SSRC→user by trying each group member's ratchet (no Speaking events arrive), and leave voice cleanly on shutdown to avoid ghost sessions.

**RAM:** DAVE is mandatory and `openmls` is large, so the target is **5 MiB**. On the target platform (Linux x86_64 musl) the live build's base is ~1.9 MiB, ~3.25 MiB under the full 64-track synthetic load, and the DAVE MLS group adds only ~0.89 MiB going from a 2- to a 64-person channel; the real live+DAVE footprint in a fully-populated channel projects to ~4.3–4.6 MiB — under 5 MiB with modest headroom. See the **Memory benchmarks** section above and `docs/MEMORY_BUDGET.md`.

The component footprints above are measured (Linux musl `VmHWM`, with macOS `vmmap` as contrast); the cgroup gate's pass/fail verdict comes from `scripts/bench-linux.sh` (synthetic) and `scripts/bench-linux-live.sh` (live+DAVE, real Discord, a populated channel) run on the target.

**CPU:** not a constraint — single-threaded, no transcoding. Under full synthetic load (64 tracks + 64 streaming clients) on the Linux x86_64 musl target, the data plane uses **~2.5% of one core** (0.2% at ingest only, scaling ~linearly per client); the live build's per-packet AES-NI decrypts (transport `_rtpsize` + DAVE MLS) add a small estimated fraction on top. See `docs/MEMORY_BUDGET.md`.

## License

MIT — see [LICENSE](LICENSE).
