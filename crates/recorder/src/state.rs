//! Shared application state and the bounded client fan-out.
//!
//! Concurrency model: a single `Mutex<AppState>` guards the session, track
//! registry and counters. Each streaming client owns an independent
//! `ClientSink` with its own bounded ring + `Notify`, so a slow client only
//! ever drops its *own* packets and can never backpressure the ingest task.

use recorder_core::limits::{MAX_CLIENTS, MAX_TRACKS, PACKET_BUFFER};
use recorder_core::{
    BoundedRing, ConnCounters, DropCounters, LatencyHistogram, OpusPacket, RtpRouting,
    TrackRegistry,
};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Notify;

use crate::config::Config;

/// Per-client streaming sink. The ingest task pushes packets here; the client's
/// own task drains and writes them.
pub struct ClientSink {
    pub client_id: u64,
    pub track_id: u64,
    ring: Mutex<BoundedRing<OpusPacket, PACKET_BUFFER>>,
    pub notify: Notify,
    closed: AtomicBool,
}

impl ClientSink {
    pub fn new(client_id: u64, track_id: u64) -> Arc<ClientSink> {
        Arc::new(ClientSink {
            client_id,
            track_id,
            ring: Mutex::new(BoundedRing::new()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        })
    }

    /// Push a packet (drop-oldest on overflow). Returns true if a packet was
    /// dropped. Never blocks; the global drop counter is updated by the caller.
    pub fn push(&self, pkt: OpusPacket) -> bool {
        let mut ring = self.ring.lock().unwrap();
        let evicted = ring.push(pkt).is_some();
        drop(ring);
        self.notify.notify_one();
        evicted
    }

    pub fn drain_into(&self, out: &mut Vec<OpusPacket>) {
        let mut ring = self.ring.lock().unwrap();
        while let Some(p) = ring.pop() {
            out.push(p);
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.notify.notify_one();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// The active voice session metadata.
#[derive(Debug, Clone)]
pub struct Session {
    pub guild_id: u64,
    pub channel_id: u64,
    pub guild_name: Option<String>,
    pub channel_name: Option<String>,
    pub bot_user_id: Option<u64>,
    pub our_ssrc: Option<u32>,
    pub connected: bool,
    pub started_at_ms: u64,
}

pub struct AppState {
    pub session: Option<Session>,
    pub tracks: TrackRegistry,
    pub drops: DropCounters,
    pub conns: ConnCounters,
    pub latency: LatencyHistogram,
    pub clients: Vec<Arc<ClientSink>>,
    next_client_id: u64,
}

impl AppState {
    fn new() -> Self {
        AppState {
            session: None,
            tracks: TrackRegistry::new(),
            drops: DropCounters::default(),
            conns: ConnCounters::default(),
            latency: LatencyHistogram::new(),
            clients: Vec::new(),
            next_client_id: 1,
        }
    }

    pub fn alloc_client_id(&mut self) -> u64 {
        let id = self.next_client_id;
        self.next_client_id += 1;
        id
    }

    /// Remove a client sink by id (on disconnect).
    pub fn remove_client(&mut self, client_id: u64) {
        self.clients.retain(|c| c.client_id != client_id);
    }
}

/// The shared application handle.
pub struct App {
    pub inner: Mutex<AppState>,
    pub config: Config,
    pub start: Instant,
    pub started_unix_ms: u64,
    /// Signalled to ask the ingest task to stop (on leave / shutdown).
    pub leave: Notify,
}

impl App {
    pub fn new(config: Config, started_unix_ms: u64) -> Arc<App> {
        Arc::new(App {
            inner: Mutex::new(AppState::new()),
            config,
            start: Instant::now(),
            started_unix_ms,
            leave: Notify::new(),
        })
    }

    /// Monotonic nanoseconds since process start (latency clock).
    pub fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// Milliseconds since process start (track timestamps).
    pub fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn uptime_secs(&self) -> u64 {
        self.start.elapsed().as_secs()
    }

    /// Route a decrypted Opus packet to its track and fan it out to subscribed
    /// clients. Returns the resolved track id, if any.
    pub fn ingest_opus(&self, ssrc: u32, payload: &[u8], ingress_ns: u64, restart: bool) {
        let mut st = self.inner.lock().unwrap();
        let now_ms = self.now_ms();
        let track_id = match st.tracks.route_rtp(ssrc, now_ms) {
            RtpRouting::Track(id) => id,
            RtpRouting::Rejected => {
                st.drops.no_track_slot += 1;
                return;
            }
        };
        let pkt = match OpusPacket::new(payload, ingress_ns, restart) {
            Some(p) => p,
            None => {
                st.drops.malformed += 1;
                return;
            }
        };
        let mut overflow = 0u64;
        for client in st.clients.iter() {
            if client.track_id == track_id && client.push(pkt.clone()) {
                overflow += 1;
            }
        }
        st.drops.client_ring_full += overflow;
    }

    /// Try to register a streaming client for a track. Enforces the client cap.
    pub fn subscribe(&self, track_id: u64) -> Result<Arc<ClientSink>, SubscribeError> {
        let mut st = self.inner.lock().unwrap();
        if st.tracks.get(track_id).is_none() {
            return Err(SubscribeError::NoSuchTrack);
        }
        if st.clients.len() >= MAX_CLIENTS {
            st.drops.clients_refused += 1;
            return Err(SubscribeError::TooMany);
        }
        let id = st.alloc_client_id();
        let sink = ClientSink::new(id, track_id);
        st.clients.push(sink.clone());
        Ok(sink)
    }

    pub fn record_latency_us(&self, us: u64) {
        self.inner.lock().unwrap().latency.record_us(us);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeError {
    NoSuchTrack,
    TooMany,
}

// --- State DTOs ------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct StateView {
    pub connected: bool,
    pub guild_id: Option<String>,
    pub guild_name: Option<String>,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub bot_user_id: Option<String>,
    pub uptime_secs: u64,
    pub started_unix_ms: u64,
    pub session_started_ms: Option<u64>,
    pub reconnects: u64,
    pub failovers: u64,
    pub active_tracks: usize,
    pub active_clients: usize,
    pub max_tracks: usize,
    pub max_clients: usize,
    pub drops: DropCounters,
    pub tracks_rejected: u64,
    pub latency: recorder_core::LatencySnapshot,
    pub memory: MemoryView,
}

#[derive(Debug, Serialize)]
pub struct MemoryView {
    pub rss_bytes: Option<u64>,
    pub peak_rss_bytes: Option<u64>,
    pub source: &'static str,
    pub note: &'static str,
}

impl App {
    pub fn state_view(&self) -> StateView {
        let st = self.inner.lock().unwrap();
        let mem = recorder_core::mem::process_memory();
        let (gid, gname, cid, cname, bot, connected) = match &st.session {
            Some(s) => (
                Some(s.guild_id.to_string()),
                s.guild_name.clone(),
                Some(s.channel_id.to_string()),
                s.channel_name.clone(),
                s.bot_user_id.map(|b| b.to_string()),
                s.connected,
            ),
            None => (None, None, None, None, None, false),
        };
        StateView {
            connected,
            guild_id: gid,
            guild_name: gname,
            channel_id: cid,
            channel_name: cname,
            bot_user_id: bot,
            uptime_secs: self.uptime_secs(),
            started_unix_ms: self.started_unix_ms,
            session_started_ms: st.session.as_ref().map(|s| s.started_at_ms),
            reconnects: st.conns.reconnects,
            failovers: st.conns.failovers,
            active_tracks: st.tracks.active_count(),
            active_clients: st.clients.len(),
            max_tracks: MAX_TRACKS,
            max_clients: MAX_CLIENTS,
            drops: st.drops,
            tracks_rejected: st.tracks.rejected(),
            latency: st.latency.snapshot(),
            memory: MemoryView {
                rss_bytes: mem.rss_bytes,
                peak_rss_bytes: mem.peak_rss_bytes,
                source: mem.source,
                note: "Authoritative 5 MiB acceptance is the Linux cgroup memory.peak from scripts/bench-linux*.sh, not this self-report.",
            },
        }
    }
}
