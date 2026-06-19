//! Live Discord transport (feature `live`).
//!
//! Wires the tested pure modules ([`crate::protocol`], [`crate::crypto`],
//! [`crate::ip_discovery`], [`crate::dave_wire`], [`rtp`]) and the real DAVE
//! E2EE implementation ([`davey`], MLS via openmls) over a TLS + hand-rolled
//! WebSocket ([`crate::ws`]) + UDP stack to drive [`VoiceEvent`]s from a live
//! voice channel. The control flow follows the Discord Gateway v10 + Voice
//! Gateway v8 + DAVE protocol documentation.
//!
//! DAVE flow (mirrors libdave / Songbird):
//! * advertise `max_dave_protocol_version` in the voice Identify;
//! * on `DavePrepareEpoch` (epoch 1) create/reinit the [`davey::DaveSession`],
//!   submit our MLS key package (op 26);
//! * set the external sender (op 25), process proposals (op 27) → reply with a
//!   commit+welcome (op 28), process the announced commit (op 29) / welcome
//!   (op 30), and acknowledge transitions (op 23);
//! * on each UDP audio packet, transport-decrypt, then — if the DAVE magic
//!   marker is present and the sender's ratchet is ready — DAVE-decrypt to plain
//!   Opus.

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc::Sender;

use crate::crypto::{self, EncryptionMode};
use crate::dave_wire::{self, DaveBinaryIn};
use crate::ip_discovery;
use crate::protocol::{self, intents};
use crate::source::VoiceEvent;
use crate::ws::{WsMessage, WsStream};

const GATEWAY_HOST: &str = "gateway.discord.gg";
/// DAVE end-to-end frames end with this 2-byte magic marker.
const DAVE_MAGIC_MARKER: [u8; 2] = [0xFA, 0xFA];

pub struct LiveConfig {
    pub bot_token: String,
    pub guild_id: u64,
    pub channel_id: u64,
}

#[derive(Debug)]
pub enum LiveError {
    Io(std::io::Error),
    Protocol(String),
    Closed,
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiveError::Io(e) => write!(f, "io: {e}"),
            LiveError::Protocol(s) => write!(f, "protocol: {s}"),
            LiveError::Closed => write!(f, "connection closed"),
        }
    }
}

impl From<std::io::Error> for LiveError {
    fn from(e: std::io::Error) -> Self {
        LiveError::Io(e)
    }
}

/// A monotonic clock returning nanoseconds, injected by the caller so that the
/// `ingress_ns` stamped on each packet shares the consumer's clock epoch (the
/// recorder measures pipeline latency as `consumer_now - ingress_ns`; a private
/// transport clock would add a constant offset).
pub type NowNs = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Run a live session until it ends. Reconnection/backoff is the supervisor's
/// responsibility; on a recoverable drop this returns and may be re-invoked.
pub async fn run(
    cfg: LiveConfig,
    tx: Sender<VoiceEvent>,
    now_ns: NowNs,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), LiveError> {
    let mut gateway = Gateway::connect().await?;
    let mut info = gateway.identify_and_join(&cfg).await?;
    // A freshly-dropped previous session can leave Discord briefly reporting the
    // bot as still in voice, yielding close code 4006 on the voice identify.
    // Re-request the channel (ordered leave→join clears the stale state) and
    // retry a bounded number of times.
    let voice = loop {
        match VoiceConnection::connect(&cfg, &info).await {
            Ok(v) => break v,
            Err(LiveError::Closed) if gateway.voice_attempts < 4 => {
                tracing::warn!("voice session invalid (stale); re-requesting channel");
                tokio::time::sleep(Duration::from_millis(750)).await;
                // On a stale-session retry, clear the zombie state with an ordered
                // leave→join.
                info = gateway.request_voice(&cfg, true).await?;
            }
            Err(e) => {
                // Give up: explicitly leave voice so the gateway does not keep the
                // bot's voice state set (which would become a ghost session and
                // make the next attempt fail on the same server).
                gateway.leave_voice(&cfg).await;
                return Err(e);
            }
        }
    };
    // The main gateway must keep heart-beating for the voice session to persist,
    // so it is driven concurrently inside the voice run loop.
    voice.run(tx, gateway, now_ns, shutdown).await
}

struct VoiceInfo {
    session_id: String,
    token: String,
    endpoint: String,
    user_id: u64,
}

/// Connect the main gateway, identify, and read `GUILD_CREATE` to discover the
/// voice channels (type 2) of `guild_id`. Returns `(channel_id, name)` pairs.
/// Used by the `dave_check` example to pick a channel to join.
pub async fn discover_voice_channels(
    bot_token: &str,
    guild_id: u64,
) -> Result<Vec<(u64, String)>, LiveError> {
    let mut ws = WsStream::connect(GATEWAY_HOST, 443, "/?v=10&encoding=json").await?;
    let _hello = recv_json(&mut ws).await?.ok_or(LiveError::Closed)?;
    let identify = serde_json::json!({
        "op": protocol::GatewayOp::Identify as u8,
        "d": {
            "token": bot_token,
            "intents": intents::REQUIRED,
            "properties": { "os": std::env::consts::OS, "browser": "tiny-discord-recorder", "device": "tiny-discord-recorder" }
        }
    });
    send_json(&mut ws, &identify).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let v = match tokio::time::timeout(Duration::from_secs(10), recv_json(&mut ws)).await {
            Ok(r) => r?.ok_or(LiveError::Closed)?,
            Err(_) => break,
        };
        if v["t"].as_str() == Some("GUILD_CREATE") {
            let gid = v["d"]["id"].as_str().and_then(|s| s.parse::<u64>().ok());
            if gid == Some(guild_id) {
                let mut out = Vec::new();
                if let Some(channels) = v["d"]["channels"].as_array() {
                    for c in channels {
                        // type 2 = guild voice channel.
                        if c["type"].as_u64() == Some(2) {
                            if let Some(id) = c["id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                                let name = c["name"].as_str().unwrap_or("").to_string();
                                // Count current voice members in this channel.
                                let members = v["d"]["voice_states"]
                                    .as_array()
                                    .map(|vs| {
                                        vs.iter()
                                            .filter(|s| {
                                                s["channel_id"].as_str() == Some(&id.to_string())
                                            })
                                            .count()
                                    })
                                    .unwrap_or(0);
                                out.push((id, format!("{name} ({members} member(s) present)")));
                            }
                        }
                    }
                }
                return Ok(out);
            }
        }
    }
    Err(LiveError::Protocol(
        "no GUILD_CREATE for the target guild (is the bot in it?)".into(),
    ))
}

// --- Main gateway ----------------------------------------------------------

struct Gateway {
    ws: WsStream,
    heartbeat: Duration,
    seq: Option<u64>,
    user_id: Option<u64>,
    /// Gateway session id from READY — this is the authoritative voice session
    /// id for the voice Identify (it is stable for the connection; a stale
    /// VOICE_STATE_UPDATE can carry a different one and cause close code 4006).
    session_id: Option<String>,
    voice_attempts: u32,
}

impl Gateway {
    async fn connect() -> Result<Gateway, LiveError> {
        let mut ws = WsStream::connect(GATEWAY_HOST, 443, "/?v=10&encoding=json").await?;
        let hello = recv_json(&mut ws).await?.ok_or(LiveError::Closed)?;
        let heartbeat = hello["d"]["heartbeat_interval"]
            .as_f64()
            .map(|ms| Duration::from_millis(ms as u64))
            .unwrap_or_else(|| Duration::from_millis(41250));
        Ok(Gateway {
            ws,
            heartbeat,
            seq: None,
            user_id: None,
            session_id: None,
            voice_attempts: 0,
        })
    }

    /// Receive one gateway event, or send a heartbeat and return `None` if the
    /// heartbeat interval elapsed first. Updates the sequence number.
    async fn recv_or_hb(&mut self) -> Result<Option<serde_json::Value>, LiveError> {
        match tokio::time::timeout(self.heartbeat, recv_json(&mut self.ws)).await {
            Ok(v) => {
                let v = v?.ok_or(LiveError::Closed)?;
                if let Some(s) = v["s"].as_u64() {
                    self.seq = Some(s);
                }
                Ok(Some(v))
            }
            Err(_) => {
                let hb =
                    serde_json::json!({"op": protocol::GatewayOp::Heartbeat as u8, "d": self.seq});
                send_json(&mut self.ws, &hb).await?;
                Ok(None)
            }
        }
    }

    /// Tell the gateway the bot has left voice (channel=null) and drain briefly,
    /// so no ghost voice state lingers server-side.
    async fn leave_voice(&mut self, cfg: &LiveConfig) {
        let leave = self.voice_state_update(cfg, None);
        let _ = send_json(&mut self.ws, &leave).await;
        let until = tokio::time::Instant::now() + Duration::from_millis(800);
        while tokio::time::Instant::now() < until {
            if self.recv_or_hb().await.is_err() {
                break;
            }
        }
    }

    fn voice_state_update(&self, cfg: &LiveConfig, channel: Option<u64>) -> serde_json::Value {
        serde_json::json!({
            "op": protocol::GatewayOp::VoiceStateUpdate as u8,
            "d": {
                "guild_id": cfg.guild_id.to_string(),
                "channel_id": channel.map(|c| c.to_string()),
                "self_mute": true,
                "self_deaf": false
            }
        })
    }

    async fn identify_and_join(&mut self, cfg: &LiveConfig) -> Result<VoiceInfo, LiveError> {
        let identify = serde_json::json!({
            "op": protocol::GatewayOp::Identify as u8,
            "d": {
                "token": cfg.bot_token,
                "intents": intents::REQUIRED,
                "properties": {
                    "os": std::env::consts::OS,
                    "browser": "tiny-discord-recorder",
                    "device": "tiny-discord-recorder"
                }
            }
        });
        send_json(&mut self.ws, &identify).await?;

        // Wait for READY (carries our user id).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline && self.user_id.is_none() {
            if let Some(v) = self.recv_or_hb().await? {
                if v["t"].as_str() == Some("READY") {
                    self.user_id = v["d"]["user"]["id"].as_str().and_then(|s| s.parse().ok());
                    self.session_id = v["d"]["session_id"].as_str().map(str::to_string);
                    tracing::info!("gateway READY, bot user_id={:?}", self.user_id);
                }
            }
        }
        if self.user_id.is_none() {
            return Err(LiveError::Protocol("no gateway READY".into()));
        }
        // First attempt: a clean join. Sending a leave(null) first when the bot
        // is not already in voice can make Discord withhold VOICE_SERVER_UPDATE.
        self.request_voice(cfg, false).await
    }

    /// Request (or re-request) the voice channel and collect the fresh session
    /// id, token and endpoint. When `clear_first` is set (used on a stale-session
    /// retry) it first sends an ordered leave→confirm to clear a zombie state.
    async fn request_voice(
        &mut self,
        cfg: &LiveConfig,
        clear_first: bool,
    ) -> Result<VoiceInfo, LiveError> {
        self.voice_attempts += 1;
        let uid = self
            .user_id
            .ok_or(LiveError::Protocol("no user id".into()))?;

        if clear_first {
            // Leave, and wait (best-effort) for the channel=null confirmation.
            let leave = self.voice_state_update(cfg, None);
            send_json(&mut self.ws, &leave).await?;
            let leave_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < leave_deadline {
                if let Some(v) = self.recv_or_hb().await? {
                    if v["t"].as_str() == Some("VOICE_STATE_UPDATE")
                        && v["d"]["user_id"]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok())
                            == Some(uid)
                        && v["d"]["channel_id"].is_null()
                    {
                        break; // left
                    }
                }
            }
        }

        // Join, and collect the fresh voice server (token + endpoint). The
        // session id is the gateway session id (authoritative); we also refresh
        // it from our own VOICE_STATE_UPDATE if Discord sends a newer one.
        let join = self.voice_state_update(cfg, Some(cfg.channel_id));
        send_json(&mut self.ws, &join).await?;
        let mut token = None;
        let mut endpoint = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            if let Some(v) = self.recv_or_hb().await? {
                match v["t"].as_str() {
                    Some("VOICE_STATE_UPDATE") => {
                        let u = v["d"]["user_id"]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok());
                        if u == Some(uid) {
                            if let Some(sid) = v["d"]["session_id"].as_str() {
                                self.session_id = Some(sid.to_string());
                            }
                        }
                    }
                    Some("VOICE_SERVER_UPDATE") => {
                        token = v["d"]["token"].as_str().map(str::to_string);
                        endpoint = v["d"]["endpoint"].as_str().map(str::to_string);
                        tracing::info!("VOICE_SERVER_UPDATE endpoint={:?}", endpoint);
                    }
                    _ => {}
                }
            }
            if let (Some(s), Some(t), Some(e)) = (&self.session_id, &token, &endpoint) {
                tracing::info!(
                    "voice handshake inputs ready (session_id {} chars, token {} chars)",
                    s.len(),
                    t.len()
                );
                return Ok(VoiceInfo {
                    session_id: s.clone(),
                    token: t.clone(),
                    endpoint: e.clone(),
                    user_id: uid,
                });
            }
        }
        Err(LiveError::Protocol(
            "timed out waiting for voice server/state".into(),
        ))
    }
}

// --- DAVE state ------------------------------------------------------------

/// All DAVE/MLS state for a voice connection. Sending replies is the caller's
/// job (it owns the WS), so methods return the bytes/JSON to send.
struct DaveState {
    user_id: u64,
    channel_id: u64,
    /// Negotiated protocol version (0 = transport-only / no E2EE).
    version: u16,
    session: Option<davey::DaveSession>,
    pending_transitions: HashMap<u16, u16>,
}

impl DaveState {
    fn new(user_id: u64, channel_id: u64) -> Self {
        DaveState {
            user_id,
            channel_id,
            version: 0,
            session: None,
            pending_transitions: HashMap::new(),
        }
    }

    fn ready(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_ready())
    }

    /// Create or reinitialise the DAVE session for `version` and return our MLS
    /// key package bytes (op 26 payload) to submit.
    fn reinit(&mut self, version: u16) -> Option<Vec<u8>> {
        self.version = version;
        let nz = NonZeroU16::new(version)?;
        match self.session.as_mut() {
            Some(s) => {
                if let Err(e) = s.reinit(nz, self.user_id, self.channel_id, None) {
                    tracing::warn!("DAVE reinit failed: {e:?}");
                    return None;
                }
            }
            None => match davey::DaveSession::new(nz, self.user_id, self.channel_id, None) {
                Ok(s) => self.session = Some(s),
                Err(e) => {
                    tracing::warn!("DAVE session init failed: {e:?}");
                    return None;
                }
            },
        }
        match self.session.as_mut()?.create_key_package() {
            Ok(kp) => {
                tracing::info!("DAVE session (v{version}) ready; submitting key package");
                Some(kp)
            }
            Err(e) => {
                tracing::warn!("create_key_package failed: {e:?}");
                None
            }
        }
    }
}

// --- Voice gateway + UDP ----------------------------------------------------

struct VoiceConnection {
    ws: WsStream,
    udp: UdpSocket,
    ssrc: u32,
    secret_key: [u8; 32],
    mode: EncryptionMode,
    heartbeat: Duration,
    guild_id: u64,
    dave: DaveState,
}

impl VoiceConnection {
    async fn connect(cfg: &LiveConfig, info: &VoiceInfo) -> Result<VoiceConnection, LiveError> {
        // The endpoint is "host[:port]"; connect the WS to that exact port — a
        // session allocated on host:2087 is rejected (4006) on host:443.
        let (host, port) = match info.endpoint.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().unwrap_or(443)),
            None => (info.endpoint.as_str(), 443),
        };
        tracing::debug!("connecting voice ws to {host}:{port}");
        let mut ws = WsStream::connect(host, port, "/?v=8").await?;
        tracing::debug!("voice ws connected; awaiting hello");

        let hello = recv_json(&mut ws).await?.ok_or(LiveError::Closed)?;
        tracing::debug!("voice hello op={:?}", hello["op"].as_u64());
        let heartbeat = hello["d"]["heartbeat_interval"]
            .as_f64()
            .map(|ms| Duration::from_millis(ms as u64))
            .unwrap_or_else(|| Duration::from_millis(13750));

        // DAVE is mandatory (Discord now requires E2EE), so we always advertise
        // the supported DAVE protocol version — it is not switchable.
        let advertised = davey::DAVE_PROTOCOL_VERSION;
        let identify = serde_json::json!({
            "op": protocol::VoiceOp::Identify as u8,
            "d": {
                "server_id": cfg.guild_id.to_string(),
                "user_id": info.user_id.to_string(),
                "session_id": info.session_id,
                "token": info.token,
                "max_dave_protocol_version": advertised,
            }
        });
        send_json(&mut ws, &identify).await?;

        let ready = wait_op(&mut ws, protocol::VoiceOp::Ready as u64).await?;
        let ssrc = ready["d"]["ssrc"].as_u64().unwrap_or(0) as u32;
        let ip = ready["d"]["ip"].as_str().unwrap_or_default().to_string();
        let port = ready["d"]["port"].as_u64().unwrap_or(0) as u16;
        let modes: Vec<String> = ready["d"]["modes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mode = EncryptionMode::negotiate(&modes)
            .ok_or_else(|| LiveError::Protocol("no supported encryption mode".into()))?;
        tracing::info!("voice READY ssrc={ssrc} mode={}", mode.as_str());

        let udp = UdpSocket::bind("0.0.0.0:0").await?;
        udp.connect((ip.as_str(), port)).await?;
        udp.send(&ip_discovery::build_request(ssrc)).await?;
        let mut buf = [0u8; ip_discovery::PACKET_LEN];
        let n = udp.recv(&mut buf).await?;
        let discovered = ip_discovery::parse_response(&buf[..n])
            .map_err(|e| LiveError::Protocol(format!("ip discovery: {e:?}")))?;

        let select = serde_json::json!({
            "op": protocol::VoiceOp::SelectProtocol as u8,
            "d": {
                "protocol": "udp",
                "data": {
                    "address": discovered.address,
                    "port": discovered.port,
                    "mode": mode.as_str(),
                }
            }
        });
        send_json(&mut ws, &select).await?;

        let sd = wait_op(&mut ws, protocol::VoiceOp::SessionDescription as u64).await?;
        let mut secret_key = [0u8; 32];
        if let Some(arr) = sd["d"]["secret_key"].as_array() {
            for (i, b) in arr.iter().take(32).enumerate() {
                secret_key[i] = b.as_u64().unwrap_or(0) as u8;
            }
        }
        let dave_version = sd["d"]["dave_protocol_version"].as_u64().unwrap_or(0) as u16;
        tracing::info!("session description received; dave_protocol_version={dave_version}");

        // The MLS group id is the voice CHANNEL id (not the guild id).
        let mut dave = DaveState::new(info.user_id, cfg.channel_id);
        dave.version = dave_version;
        // When DAVE is active, Discord may send the external sender + proposals
        // immediately (joining an existing group) with no DavePrepareEpoch first.
        // Create the session and submit our key package now so those are handled.
        if dave_version >= 1 {
            if let Some(kp) = dave.reinit(dave_version) {
                let _ = ws.send_binary(&dave_wire::encode_key_package(&kp)).await;
            }
        }

        Ok(VoiceConnection {
            ws,
            udp,
            ssrc,
            secret_key,
            mode,
            heartbeat,
            guild_id: cfg.guild_id,
            dave,
        })
    }

    async fn run(
        self,
        tx: Sender<VoiceEvent>,
        gateway: Gateway,
        now_ns: NowNs,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<(), LiveError> {
        let VoiceConnection {
            mut ws,
            udp,
            ssrc,
            secret_key,
            mode,
            heartbeat,
            guild_id,
            mut dave,
        } = self;
        let mut gateway = gateway;
        tokio::pin!(shutdown);
        let _ = tx.send(VoiceEvent::Connected { ssrc }).await;

        // Announce ourselves with a Speaking frame (speaking=0). Discord expects
        // a client to register its SSRC; this also enables delivery of other
        // users' Speaking events (which carry the SSRC→user_id mapping).
        let speak = serde_json::json!({
            "op": protocol::VoiceOp::Speaking as u8,
            "d": { "speaking": 0, "delay": 0, "ssrc": ssrc }
        });
        let _ = send_json(&mut ws, &speak).await;

        let mut continuity: BTreeMap<u32, rtp::ContinuityTracker> = BTreeMap::new();
        let mut ssrc_user: HashMap<u32, u64> = HashMap::new();
        let mut hb = tokio::time::interval(heartbeat);
        let mut gw_hb = tokio::time::interval(gateway.heartbeat);
        // Discord UDP keepalive: the 4-byte big-endian SSRC every 5 s. Without it
        // the voice server treats us as inactive and delivers no audio / no
        // Speaking / no DAVE setup. The first tick fires immediately.
        let mut udp_ka = tokio::time::interval(Duration::from_secs(5));
        let mut hb_nonce: u64 = 0;
        // Last sequence number received on the voice gateway (v8 resume support);
        // echoed back as `seq_ack` in every heartbeat.
        let mut voice_seq: Option<u64> = None;
        let mut buf = [0u8; 2048];

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    // Graceful leave: tell the gateway the bot left voice so the
                    // server tears the session down (no ghost / no flicker).
                    let leave = serde_json::json!({
                        "op": protocol::GatewayOp::VoiceStateUpdate as u8,
                        "d": { "guild_id": guild_id.to_string(), "channel_id": serde_json::Value::Null,
                               "self_mute": true, "self_deaf": false }
                    });
                    let _ = send_json(&mut gateway.ws, &leave).await;
                    tracing::info!("voice connection shutting down (left channel)");
                    break;
                }
                _ = hb.tick() => {
                    hb_nonce = hb_nonce.wrapping_add(1);
                    // Voice v8 heartbeat: d = { t: nonce, seq_ack: last_seq }.
                    let frame = serde_json::json!({
                        "op": protocol::VoiceOp::Heartbeat as u8,
                        "d": { "t": hb_nonce, "seq_ack": voice_seq }
                    });
                    if send_json(&mut ws, &frame).await.is_err() { break; }
                }
                _ = gw_hb.tick() => {
                    // Keep the main gateway alive so the voice session persists.
                    let frame = serde_json::json!({"op": protocol::GatewayOp::Heartbeat as u8, "d": gateway.seq});
                    if send_json(&mut gateway.ws, &frame).await.is_err() { break; }
                }
                _ = udp_ka.tick() => {
                    // UDP keepalive so the voice server keeps sending us audio.
                    let _ = udp.send(&ssrc.to_be_bytes()).await;
                }
                gmsg = gateway.ws.recv() => {
                    match gmsg {
                        Ok(Some(WsMessage::Text(t))) => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                                if let Some(s) = v["s"].as_u64() { gateway.seq = Some(s); }
                            }
                        }
                        Ok(Some(WsMessage::Binary(_))) => {}
                        _ => break, // main gateway closed -> tear down
                    }
                }
                msg = ws.recv() => {
                    match msg {
                        Ok(Some(WsMessage::Text(t))) => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                                if let Some(s) = v["seq"].as_u64() { voice_seq = Some(s); }
                                handle_voice_text(&v, &mut ws, &mut dave, &mut ssrc_user, &tx).await;
                            }
                        }
                        Ok(Some(WsMessage::Binary(b))) => {
                            if b.len() >= 2 {
                                voice_seq = Some(u16::from_be_bytes([b[0], b[1]]) as u64);
                            }
                            handle_voice_binary(&b, &mut ws, &mut dave).await;
                        }
                        _ => break,
                    }
                }
                got = udp.recv(&mut buf) => {
                    let n = match got { Ok(n) => n, Err(_) => break };
                    let ingress_ns = now_ns();
                    if let Some(ev) = decode_rtp(
                        &buf[..n], mode, &secret_key, &mut dave, &mut ssrc_user, &mut continuity, ingress_ns,
                    ) {
                        if tx.send(ev).await.is_err() { break; }
                    }
                }
            }
        }
        let _ = tx.send(VoiceEvent::Disconnected).await;
        Ok(())
    }
}

/// Handle a JSON voice-gateway message (speaking, client disconnect, and the
/// small DAVE transition/epoch opcodes 21/22/24).
async fn handle_voice_text(
    v: &serde_json::Value,
    ws: &mut WsStream,
    dave: &mut DaveState,
    ssrc_user: &mut HashMap<u32, u64>,
    tx: &Sender<VoiceEvent>,
) {
    match v["op"]
        .as_u64()
        .and_then(|n| protocol::VoiceOp::from_u8(n as u8))
    {
        Some(protocol::VoiceOp::Speaking) => {
            if let (Some(uid), Some(ssrc)) = (
                v["d"]["user_id"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok()),
                v["d"]["ssrc"].as_u64(),
            ) {
                let ssrc = ssrc as u32;
                ssrc_user.insert(ssrc, uid);
                let speaking = v["d"]["speaking"].as_u64().unwrap_or(0) != 0;
                let _ = tx
                    .send(VoiceEvent::SpeakingBind {
                        ssrc,
                        user_id: uid,
                        speaking,
                    })
                    .await;
            }
        }
        Some(protocol::VoiceOp::ClientDisconnect) => {
            if let Some(uid) = v["d"]["user_id"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
            {
                let _ = tx.send(VoiceEvent::UserLeft { user_id: uid }).await;
            }
        }
        Some(protocol::VoiceOp::DavePrepareEpoch) => {
            // epoch 1 starts a fresh MLS group.
            let epoch = v["d"]["epoch"].as_u64().unwrap_or(0);
            let version = v["d"]["protocol_version"].as_u64().unwrap_or(0) as u16;
            if epoch == 1 {
                if let Some(kp) = dave.reinit(version) {
                    let _ = ws.send_binary(&dave_wire::encode_key_package(&kp)).await;
                }
            }
        }
        Some(protocol::VoiceOp::DavePrepareTransition) => {
            let tid = v["d"]["transition_id"].as_u64().unwrap_or(0) as u16;
            let ver = v["d"]["protocol_version"].as_u64().unwrap_or(0) as u16;
            dave.pending_transitions.insert(tid, ver);
            if tid == 0 {
                execute_transition(dave, tid);
            } else if ver == 0 {
                // Downgrade to transport-only: enter passthrough and ack.
                if let Some(s) = dave.session.as_mut() {
                    s.set_passthrough_mode(true, Some(120));
                }
                let _ = send_transition_ready(ws, tid, ver).await;
            }
        }
        Some(protocol::VoiceOp::DaveExecuteTransition) => {
            let tid = v["d"]["transition_id"].as_u64().unwrap_or(0) as u16;
            execute_transition(dave, tid);
        }
        _ => {}
    }
}

/// Handle a binary DAVE MLS message (opcodes 25/27/29/30).
async fn handle_voice_binary(frame: &[u8], ws: &mut WsStream, dave: &mut DaveState) {
    let Some((_seq, event)) = dave_wire::parse_inbound(frame) else {
        tracing::debug!("unrecognised binary frame ({} bytes)", frame.len());
        return;
    };
    match event {
        DaveBinaryIn::ExternalSender { external_sender } => {
            if let Some(s) = dave.session.as_mut() {
                if let Err(e) = s.set_external_sender(&external_sender) {
                    tracing::warn!("set_external_sender failed: {e:?}");
                } else {
                    tracing::info!("DAVE external sender set");
                }
            }
        }
        DaveBinaryIn::Proposals { append, proposals } => {
            let optype = if append {
                davey::ProposalsOperationType::APPEND
            } else {
                davey::ProposalsOperationType::REVOKE
            };
            if let Some(s) = dave.session.as_mut() {
                // Pass no expected-user filter: we are a passive recorder and do
                // not pre-know who will be added (we get no Speaking events).
                match s.process_proposals(optype, &proposals, None) {
                    Ok(Some(cw)) => {
                        let frame =
                            dave_wire::encode_commit_welcome(&cw.commit, cw.welcome.as_deref());
                        let _ = ws.send_binary(&frame).await;
                        tracing::info!("DAVE proposals processed; sent commit+welcome");
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("process_proposals failed: {e:?}"),
                }
            }
        }
        DaveBinaryIn::AnnounceCommit {
            transition_id,
            commit,
        } => {
            let res = dave.session.as_mut().map(|s| s.process_commit(&commit));
            match res {
                Some(Ok(())) => {
                    let members = dave
                        .session
                        .as_ref()
                        .and_then(|s| s.get_user_ids())
                        .unwrap_or_default();
                    tracing::info!(
                        "DAVE commit processed; group ready={} members={:?}",
                        dave.ready(),
                        members
                    );
                    if transition_id != 0 {
                        let ver = dave.version;
                        dave.pending_transitions.insert(transition_id, ver);
                        let _ = send_transition_ready(ws, transition_id, ver).await;
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!("process_commit failed: {e:?}");
                    let _ = send_invalid_commit_welcome(ws, transition_id).await;
                }
                None => {}
            }
        }
        DaveBinaryIn::Welcome {
            transition_id,
            welcome,
        } => {
            let res = dave.session.as_mut().map(|s| s.process_welcome(&welcome));
            match res {
                Some(Ok(())) => {
                    let members = dave
                        .session
                        .as_ref()
                        .and_then(|s| s.get_user_ids())
                        .unwrap_or_default();
                    tracing::info!(
                        "DAVE welcome processed; group ready={} members={:?}",
                        dave.ready(),
                        members
                    );
                    if transition_id != 0 {
                        let ver = dave.version;
                        dave.pending_transitions.insert(transition_id, ver);
                        let _ = send_transition_ready(ws, transition_id, ver).await;
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!("process_welcome failed: {e:?}");
                    let _ = send_invalid_commit_welcome(ws, transition_id).await;
                }
                None => {}
            }
        }
    }
}

fn execute_transition(dave: &mut DaveState, transition_id: u16) {
    let Some(new_version) = dave.pending_transitions.get(&transition_id).copied() else {
        return;
    };
    let old = dave.version;
    dave.version = new_version;
    // Upgrade from transport-only: brief passthrough while ratchets settle.
    if transition_id > 0 && old == 0 && new_version != 0 {
        if let Some(s) = dave.session.as_mut() {
            s.set_passthrough_mode(true, Some(10));
        }
    }
    dave.pending_transitions.remove(&transition_id);
    tracing::info!("DAVE transition {transition_id} executed: v{old} -> v{new_version}");
}

async fn send_transition_ready(ws: &mut WsStream, transition_id: u16, version: u16) {
    let msg = serde_json::json!({
        "op": protocol::VoiceOp::DaveTransitionReady as u8,
        "d": { "transition_id": transition_id, "protocol_version": version }
    });
    let _ = send_json(ws, &msg).await;
}

async fn send_invalid_commit_welcome(ws: &mut WsStream, transition_id: u16) {
    let msg = serde_json::json!({
        "op": protocol::VoiceOp::DaveMlsInvalidCommitWelcome as u8,
        "d": { "transition_id": transition_id }
    });
    let _ = send_json(ws, &msg).await;
}

/// Authenticated-but-cleartext length for the `_rtpsize` AEAD: the fixed RTP
/// header + CSRCs, plus only the **4-byte extension preamble** when an extension
/// is present. The extension *words* themselves are encrypted (Discord encrypts
/// everything after the extension preamble), so they are NOT part of the AAD.
fn rtpsize_aad_len(header: &rtp::RtpHeader) -> usize {
    header.payload_offset + if header.extension { 4 } else { 0 }
}

#[allow(clippy::too_many_arguments)]
fn decode_rtp(
    packet: &[u8],
    mode: EncryptionMode,
    key: &[u8; 32],
    dave: &mut DaveState,
    ssrc_user: &mut HashMap<u32, u64>,
    continuity: &mut BTreeMap<u32, rtp::ContinuityTracker>,
    ingress_ns: u64,
) -> Option<VoiceEvent> {
    let header = match rtp::RtpHeader::parse(packet) {
        Ok(h) if h.is_opus() => h,
        _ => return None,
    };
    // Layer 1: transport AEAD. AAD = RTP header (+ extension preamble); the
    // decrypted region is [extension words][payload], so we strip the extension
    // words afterwards to reach the (DAVE-frame-or-plain) Opus.
    let aad_len = rtpsize_aad_len(&header);
    let mut plain = crypto::decrypt_rtpsize(mode, key, packet, aad_len).ok()?;

    // Strip the (now-decrypted) RTP extension words, which precede the payload.
    if header.extension {
        let words = if packet.len() >= header.payload_offset + 4 {
            u16::from_be_bytes([
                packet[header.payload_offset + 2],
                packet[header.payload_offset + 3],
            ]) as usize
        } else {
            0
        };
        let skip = words * 4;
        if plain.len() < skip {
            return None;
        }
        plain.drain(..skip);
    }

    // Layer 2: DAVE E2EE, only when active and the frame carries the marker.
    let is_dave_frame =
        dave.version != 0 && plain.len() >= 11 && plain[plain.len() - 2..] == DAVE_MAGIC_MARKER;
    let opus: Vec<u8> = if is_dave_frame {
        let self_uid = dave.user_id;
        let session = dave.session.as_mut()?;
        if !session.is_ready() {
            return None;
        }
        // We get no Speaking events, so the SSRC→user map may be empty. Use the
        // cached mapping if present; otherwise try each group member's ratchet
        // and cache whichever one decrypts this SSRC.
        if let Some(&uid) = ssrc_user.get(&header.ssrc) {
            session.decrypt(uid, davey::MediaType::AUDIO, &plain).ok()?
        } else {
            let members = session.get_user_ids().unwrap_or_default();
            let mut found = None;
            for m in members {
                if m == self_uid {
                    continue;
                }
                if let Ok(d) = session.decrypt(m, davey::MediaType::AUDIO, &plain) {
                    ssrc_user.insert(header.ssrc, m);
                    tracing::debug!("mapped ssrc {} -> user {} (via decrypt)", header.ssrc, m);
                    found = Some(d);
                    break;
                }
            }
            found?
        }
    } else {
        // Passthrough / no DAVE: the transport plaintext is already Opus.
        plain
    };

    let disp = continuity
        .entry(header.ssrc)
        .or_default()
        .observe(header.sequence, header.timestamp);
    if matches!(
        disp,
        rtp::Disposition::Duplicate | rtp::Disposition::Reordered
    ) {
        return None;
    }
    let restart = matches!(disp, rtp::Disposition::Discontinuity { .. });
    Some(VoiceEvent::Opus {
        ssrc: header.ssrc,
        payload: opus,
        ingress_ns,
        restart_before: restart,
    })
}

// --- JSON-over-WS helpers ---------------------------------------------------

async fn recv_json(ws: &mut WsStream) -> Result<Option<serde_json::Value>, LiveError> {
    match ws.recv_text().await? {
        Some(txt) => serde_json::from_str(&txt)
            .map(Some)
            .map_err(|e| LiveError::Protocol(e.to_string())),
        None => Ok(None),
    }
}

async fn send_json(ws: &mut WsStream, v: &serde_json::Value) -> Result<(), LiveError> {
    let txt = serde_json::to_string(v).map_err(|e| LiveError::Protocol(e.to_string()))?;
    ws.send_text(&txt).await?;
    Ok(())
}

async fn wait_op(ws: &mut WsStream, op: u64) -> Result<serde_json::Value, LiveError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let v = recv_json(ws).await?.ok_or(LiveError::Closed)?;
        if v["op"].as_u64() == Some(op) {
            return Ok(v);
        }
    }
    Err(LiveError::Protocol(format!(
        "timed out waiting for op {op}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Self-consistent DAVE checks that don't need a live Discord group. (A full
    // encrypt→decrypt round trip requires Discord's external sender to bootstrap
    // the MLS group, so it is only verifiable live — see scripts/dave-check.sh.)

    #[test]
    fn davey_protocol_version_is_one() {
        assert_eq!(davey::DAVE_PROTOCOL_VERSION, 1);
    }

    #[test]
    fn dave_session_creates_and_produces_key_package() {
        let mut s = davey::DaveSession::new(
            NonZeroU16::new(davey::DAVE_PROTOCOL_VERSION).unwrap(),
            805_718_687_133_728_768,
            1_222_617_443_520_876_649,
            None,
        )
        .expect("create DAVE session");
        assert!(!s.is_ready(), "no group yet");
        let kp = s.create_key_package().expect("key package");
        assert!(kp.len() > 32, "key package looks like real MLS bytes");
        // Two key packages differ (not reused).
        let kp2 = s.create_key_package().expect("key package 2");
        assert_ne!(kp, kp2);
    }

    #[test]
    fn decrypt_without_group_reports_no_decryptor() {
        let mut s = davey::DaveSession::new(NonZeroU16::new(1).unwrap(), 1, 2, None).unwrap();
        let frame = [0u8; 16];
        assert!(matches!(
            s.decrypt(42, davey::MediaType::AUDIO, &frame),
            Err(davey::errors::DecryptError::NoDecryptorForUser)
        ));
        assert!(!s.can_passthrough(42));
    }

    #[test]
    fn reinit_keeps_session_usable() {
        let mut s = davey::DaveSession::new(NonZeroU16::new(1).unwrap(), 1, 2, None).unwrap();
        s.reinit(NonZeroU16::new(1).unwrap(), 1, 2, None)
            .expect("reinit");
        assert!(s.create_key_package().is_ok());
    }

    #[test]
    fn dave_state_lazy_session_and_recognized_users() {
        let mut st = DaveState::new(10, 20);
        assert!(!st.ready());
        let kp = st.reinit(1).expect("key package");
        assert!(!kp.is_empty());
        assert!(st.session.is_some());
    }
}
