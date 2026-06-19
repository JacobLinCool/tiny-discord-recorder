//! Runtime configuration, read from the environment. The bot token is read
//! **only** from the environment and is never logged or returned by the API.

use std::net::SocketAddr;

#[derive(Debug, Clone)]
pub struct Config {
    /// Address the HTTP API binds to. Defaults to 127.0.0.1:7700.
    pub bind: SocketAddr,
    /// Bearer token required for every endpoint except `/healthz`.
    pub api_token: String,
    /// Discord bot token (live mode only). Never logged.
    pub discord_token: Option<String>,
    /// Optional guild allowlist; empty = allow all.
    pub guild_allowlist: Vec<u64>,
    /// Optional channel allowlist; empty = allow all.
    pub channel_allowlist: Vec<u64>,
    /// Use the synthetic voice source instead of a live Discord connection.
    pub synthetic: bool,
}

#[derive(Debug)]
pub enum ConfigError {
    MissingApiToken,
    BadBind(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::MissingApiToken => write!(f, "RECORDER_API_TOKEN must be set"),
            ConfigError::BadBind(s) => write!(f, "invalid RECORDER_BIND: {s}"),
        }
    }
}

fn parse_id_list(s: &str) -> Vec<u64> {
    s.split(',')
        .filter_map(|p| p.trim().parse::<u64>().ok())
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Config, ConfigError> {
        let bind_str =
            std::env::var("RECORDER_BIND").unwrap_or_else(|_| "127.0.0.1:7700".to_string());
        let bind: SocketAddr = bind_str
            .parse()
            .map_err(|_| ConfigError::BadBind(bind_str))?;

        let api_token = std::env::var("RECORDER_API_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or(ConfigError::MissingApiToken)?;

        let discord_token = std::env::var("DISCORD_BOT_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());

        let guild_allowlist = std::env::var("RECORDER_GUILD_ALLOWLIST")
            .map(|s| parse_id_list(&s))
            .unwrap_or_default();
        let channel_allowlist = std::env::var("RECORDER_CHANNEL_ALLOWLIST")
            .map(|s| parse_id_list(&s))
            .unwrap_or_default();

        // DAVE end-to-end encryption is mandatory in `live` builds and is not
        // configurable — Discord now requires it. (See discord-voice::live.)
        let synthetic = std::env::var("RECORDER_SYNTHETIC")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        Ok(Config {
            bind,
            api_token,
            discord_token,
            guild_allowlist,
            channel_allowlist,
            synthetic,
        })
    }

    pub fn guild_allowed(&self, guild_id: u64) -> bool {
        self.guild_allowlist.is_empty() || self.guild_allowlist.contains(&guild_id)
    }

    pub fn channel_allowed(&self, channel_id: u64) -> bool {
        self.channel_allowlist.is_empty() || self.channel_allowlist.contains(&channel_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_list_parsing() {
        assert_eq!(parse_id_list("1,2, 3 ,bad,5"), vec![1, 2, 3, 5]);
        assert_eq!(parse_id_list(""), Vec::<u64>::new());
    }

    #[test]
    fn allowlist_semantics() {
        let mut c = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            api_token: "t".into(),
            discord_token: None,
            guild_allowlist: vec![],
            channel_allowlist: vec![10],
            synthetic: true,
        };
        assert!(c.guild_allowed(999), "empty allowlist allows all");
        assert!(c.channel_allowed(10));
        assert!(!c.channel_allowed(11));
        c.guild_allowlist = vec![42];
        assert!(c.guild_allowed(42));
        assert!(!c.guild_allowed(43));
    }
}
