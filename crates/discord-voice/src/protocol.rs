//! Discord Gateway (v10) and Voice Gateway (v8) opcodes and payloads — only the
//! subset the recorder needs. Everything here is pure serde so it can be tested
//! without a network.

use serde::{Deserialize, Serialize};

/// Gateway intents. We request the **minimum**: `GUILDS` (to receive the guild
/// create + channel data) and `GUILD_VOICE_STATES` (voice state updates). We do
/// **not** request the privileged `GUILD_MEMBERS` intent — voice state updates
/// already carry the `member` object for users in the channel, which is enough
/// for username/global_name/nick, with an ID fallback when absent.
pub mod intents {
    pub const GUILDS: u32 = 1 << 0;
    pub const GUILD_VOICE_STATES: u32 = 1 << 7;
    /// The exact intent bitfield sent in Identify.
    pub const REQUIRED: u32 = GUILDS | GUILD_VOICE_STATES;
}

/// Main gateway opcodes (subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GatewayOp {
    Dispatch = 0,
    Heartbeat = 1,
    Identify = 2,
    VoiceStateUpdate = 4,
    Resume = 6,
    Reconnect = 7,
    InvalidSession = 9,
    Hello = 10,
    HeartbeatAck = 11,
}

impl GatewayOp {
    pub fn from_u8(v: u8) -> Option<GatewayOp> {
        Some(match v {
            0 => GatewayOp::Dispatch,
            1 => GatewayOp::Heartbeat,
            2 => GatewayOp::Identify,
            4 => GatewayOp::VoiceStateUpdate,
            6 => GatewayOp::Resume,
            7 => GatewayOp::Reconnect,
            9 => GatewayOp::InvalidSession,
            10 => GatewayOp::Hello,
            11 => GatewayOp::HeartbeatAck,
            _ => return None,
        })
    }
}

/// Voice gateway (v8) opcodes (subset, including DAVE signalling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VoiceOp {
    Identify = 0,
    SelectProtocol = 1,
    Ready = 2,
    Heartbeat = 3,
    SessionDescription = 4,
    Speaking = 5,
    HeartbeatAck = 6,
    Resume = 7,
    Hello = 8,
    Resumed = 9,
    ClientsConnect = 11,
    ClientDisconnect = 13,
    DavePrepareTransition = 21,
    DaveExecuteTransition = 22,
    DaveTransitionReady = 23,
    DavePrepareEpoch = 24,
    DaveMlsExternalSender = 25,
    DaveMlsKeyPackage = 26,
    DaveMlsProposals = 27,
    DaveMlsCommitWelcome = 28,
    DaveMlsAnnounceCommitTransition = 29,
    DaveMlsWelcome = 30,
    DaveMlsInvalidCommitWelcome = 31,
}

impl VoiceOp {
    pub fn from_u8(v: u8) -> Option<VoiceOp> {
        use VoiceOp::*;
        Some(match v {
            0 => Identify,
            1 => SelectProtocol,
            2 => Ready,
            3 => Heartbeat,
            4 => SessionDescription,
            5 => Speaking,
            6 => HeartbeatAck,
            7 => Resume,
            8 => Hello,
            9 => Resumed,
            11 => ClientsConnect,
            13 => ClientDisconnect,
            21 => DavePrepareTransition,
            22 => DaveExecuteTransition,
            23 => DaveTransitionReady,
            24 => DavePrepareEpoch,
            25 => DaveMlsExternalSender,
            26 => DaveMlsKeyPackage,
            27 => DaveMlsProposals,
            28 => DaveMlsCommitWelcome,
            29 => DaveMlsAnnounceCommitTransition,
            30 => DaveMlsWelcome,
            31 => DaveMlsInvalidCommitWelcome,
            _ => return None,
        })
    }

    pub fn is_dave(self) -> bool {
        (self as u8) >= 21
    }
}

// --- Main gateway payloads -------------------------------------------------

#[derive(Debug, Serialize)]
pub struct Identify {
    pub token: String,
    pub intents: u32,
    pub properties: ConnectionProperties,
}

#[derive(Debug, Serialize)]
pub struct ConnectionProperties {
    pub os: String,
    pub browser: String,
    pub device: String,
}

impl Default for ConnectionProperties {
    fn default() -> Self {
        ConnectionProperties {
            os: std::env::consts::OS.to_string(),
            browser: "tiny-discord-recorder".to_string(),
            device: "tiny-discord-recorder".to_string(),
        }
    }
}

/// Op 4 — request to join/leave a voice channel. `channel_id = None` leaves.
#[derive(Debug, Serialize)]
pub struct VoiceStateUpdate {
    pub guild_id: String,
    pub channel_id: Option<String>,
    pub self_mute: bool,
    pub self_deaf: bool,
}

/// Hello payload from op 10.
#[derive(Debug, Deserialize)]
pub struct Hello {
    pub heartbeat_interval: f64,
}

/// VOICE_SERVER_UPDATE dispatch data.
#[derive(Debug, Deserialize)]
pub struct VoiceServerUpdate {
    pub token: String,
    pub guild_id: String,
    /// Null while Discord is allocating a server; wait for a non-null endpoint.
    pub endpoint: Option<String>,
}

/// VOICE_STATE_UPDATE dispatch data (subset).
#[derive(Debug, Deserialize)]
pub struct VoiceStateUpdateEvent {
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
    pub user_id: String,
    pub session_id: String,
    pub member: Option<GuildMember>,
}

#[derive(Debug, Deserialize)]
pub struct GuildMember {
    pub nick: Option<String>,
    pub user: Option<User>,
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub id: String,
    pub username: Option<String>,
    pub global_name: Option<String>,
}

// --- Voice gateway payloads ------------------------------------------------

#[derive(Debug, Serialize)]
pub struct VoiceIdentify {
    pub server_id: String,
    pub user_id: String,
    pub session_id: String,
    pub token: String,
    /// Highest DAVE protocol version we support (0 disables E2EE).
    pub max_dave_protocol_version: u8,
}

#[derive(Debug, Deserialize)]
pub struct VoiceReady {
    pub ssrc: u32,
    pub ip: String,
    pub port: u16,
    pub modes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct SelectProtocol {
    pub protocol: &'static str,
    pub data: SelectProtocolData,
}

#[derive(Debug, Serialize)]
pub struct SelectProtocolData {
    pub address: String,
    pub port: u16,
    pub mode: String,
}

#[derive(Debug, Deserialize)]
pub struct SessionDescription {
    pub mode: String,
    pub secret_key: Vec<u8>,
    #[serde(default)]
    pub dave_protocol_version: u8,
}

/// Incoming Speaking event binds an SSRC to a user id.
#[derive(Debug, Deserialize)]
pub struct SpeakingEvent {
    pub user_id: String,
    pub ssrc: u32,
    pub speaking: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_intents_value() {
        // GUILDS (1) | GUILD_VOICE_STATES (128) = 129; no privileged bits.
        assert_eq!(intents::REQUIRED, 129);
        assert_eq!(
            intents::REQUIRED & (1 << 1),
            0,
            "GUILD_MEMBERS not requested"
        );
    }

    #[test]
    fn identify_serialises_minimal_intents() {
        let id = Identify {
            token: "T".into(),
            intents: intents::REQUIRED,
            properties: ConnectionProperties {
                os: "linux".into(),
                browser: "b".into(),
                device: "d".into(),
            },
        };
        let v = serde_json::to_value(&id).unwrap();
        assert_eq!(v["intents"], 129);
        assert_eq!(v["token"], "T");
    }

    #[test]
    fn voice_state_update_leave_is_null_channel() {
        let leave = VoiceStateUpdate {
            guild_id: "1".into(),
            channel_id: None,
            self_mute: true,
            self_deaf: true,
        };
        let v = serde_json::to_value(&leave).unwrap();
        assert!(v["channel_id"].is_null());
        assert_eq!(v["self_deaf"], true);
    }

    #[test]
    fn opcode_roundtrips() {
        assert_eq!(GatewayOp::from_u8(10), Some(GatewayOp::Hello));
        assert_eq!(VoiceOp::from_u8(8), Some(VoiceOp::Hello));
        assert_eq!(VoiceOp::from_u8(21), Some(VoiceOp::DavePrepareTransition));
        assert!(VoiceOp::DaveMlsWelcome.is_dave());
        assert!(!VoiceOp::Speaking.is_dave());
        assert_eq!(VoiceOp::from_u8(99), None);
    }

    #[test]
    fn parses_voice_server_update() {
        let json = r#"{"token":"abc","guild_id":"42","endpoint":"region.discord.media:443"}"#;
        let v: VoiceServerUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(v.guild_id, "42");
        assert_eq!(v.endpoint.as_deref(), Some("region.discord.media:443"));
    }

    #[test]
    fn parses_voice_state_member_without_privileged_intent() {
        // The member.user object arrives with GUILD_VOICE_STATES only.
        let json = r#"{
            "guild_id":"1","channel_id":"2","user_id":"99","session_id":"s",
            "member":{"nick":"Nicky","user":{"id":"99","username":"alice","global_name":"Alice"}}
        }"#;
        let v: VoiceStateUpdateEvent = serde_json::from_str(json).unwrap();
        let m = v.member.unwrap();
        assert_eq!(m.nick.as_deref(), Some("Nicky"));
        let u = m.user.unwrap();
        assert_eq!(u.username.as_deref(), Some("alice"));
        assert_eq!(u.global_name.as_deref(), Some("Alice"));
    }

    #[test]
    fn parses_speaking_and_session_description() {
        let sp: SpeakingEvent =
            serde_json::from_str(r#"{"user_id":"42","ssrc":12345,"speaking":1}"#).unwrap();
        assert_eq!(sp.ssrc, 12345);

        let sd: SessionDescription = serde_json::from_str(
            r#"{"mode":"aead_aes256_gcm_rtpsize","secret_key":[1,2,3],"dave_protocol_version":0}"#,
        )
        .unwrap();
        assert_eq!(sd.mode, "aead_aes256_gcm_rtpsize");
        assert_eq!(sd.secret_key, vec![1, 2, 3]);
    }
}
