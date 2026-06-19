//! Single-session lifecycle: join spawns the voice source + ingest task; leave
//! tears them down. Only one session may be active per process.

use std::sync::Arc;

use discord_voice::source::{SyntheticSource, VoiceEvent};
use tokio::sync::mpsc;

use crate::state::{App, Session};

pub enum JoinOutcome {
    Started,
    AlreadyInThisChannel,
}

pub enum JoinError {
    Conflict { guild_id: u64, channel_id: u64 },
}

/// Bounded ingest channel depth. Scales with the track cap (one round of all
/// speakers plus headroom) so it doesn't throttle the source at high
/// `MAX_TRACKS`; equals 512 at the default `MAX_TRACKS` of 64.
const INGEST_CHANNEL: usize = recorder_core::limits::MAX_TRACKS * 8;

pub fn join(app: &Arc<App>, guild_id: u64, channel_id: u64) -> Result<JoinOutcome, JoinError> {
    {
        let st = app.inner.lock().unwrap();
        if let Some(s) = &st.session {
            if s.guild_id == guild_id && s.channel_id == channel_id {
                return Ok(JoinOutcome::AlreadyInThisChannel);
            }
            return Err(JoinError::Conflict {
                guild_id: s.guild_id,
                channel_id: s.channel_id,
            });
        }
    }

    let synthetic = use_synthetic(app);
    {
        let mut st = app.inner.lock().unwrap();
        st.session = Some(Session {
            guild_id,
            channel_id,
            guild_name: synthetic.then(|| "synthetic-guild".to_string()),
            channel_name: synthetic.then(|| "synthetic-channel".to_string()),
            bot_user_id: synthetic.then_some(999),
            our_ssrc: None,
            connected: false,
            started_at_ms: app.now_ms(),
        });
    }

    let (tx, rx) = mpsc::channel::<VoiceEvent>(INGEST_CHANNEL);
    tokio::spawn(crate::ingest::run_ingest(app.clone(), rx));
    spawn_source(app, tx, guild_id, channel_id, synthetic);
    Ok(JoinOutcome::Started)
}

/// Whether to use the synthetic source: always when the `live` feature is off,
/// or when explicitly configured / no Discord token is present.
fn use_synthetic(app: &Arc<App>) -> bool {
    if cfg!(not(feature = "live")) {
        return true;
    }
    app.config.synthetic || app.config.discord_token.is_none()
}

fn spawn_source(
    app: &Arc<App>,
    tx: mpsc::Sender<VoiceEvent>,
    guild_id: u64,
    channel_id: u64,
    synthetic: bool,
) {
    if synthetic {
        let app2 = app.clone();
        tokio::spawn(async move {
            let _ = tx.send(VoiceEvent::Connected { ssrc: 1 }).await;
            // One speaker per track slot, real-time 20 ms pacing, one reconnect at
            // the 5-minute mark of a ~10-minute run — drives the configured
            // capacity (MAX_TRACKS) so the Linux bench actually loads every slot.
            let src = SyntheticSource {
                speakers: recorder_core::limits::MAX_TRACKS as u32,
                packets_per_speaker: 30_000,
                reconnect_after_rounds: 15_000,
                pace_ms: 20,
            };
            src.run(tx, move || app2.now_ns()).await;
        });
    } else {
        #[cfg(feature = "live")]
        {
            let cfg = discord_voice::live::LiveConfig {
                bot_token: app.config.discord_token.clone().unwrap_or_default(),
                guild_id,
                channel_id,
            };
            let app2 = app.clone();
            let app_clock = app.clone();
            tokio::spawn(async move {
                // Stamp ingress on the App clock so latency (consumer_now -
                // ingress_ns) is measured on a single epoch, not a transport-local one.
                let now_ns: discord_voice::live::NowNs =
                    std::sync::Arc::new(move || app_clock.now_ns());
                // Stop (and cleanly leave voice) when /v1/leave or shutdown fires.
                let shutdown = async move { app2.leave.notified().await };
                if let Err(e) = discord_voice::live::run(cfg, tx, now_ns, shutdown).await {
                    tracing::error!("live voice source ended: {e}");
                }
            });
        }
        #[cfg(not(feature = "live"))]
        {
            let _ = (guild_id, channel_id);
        }
    }
}

/// Leave the current session. Returns false if there was none.
pub fn leave(app: &Arc<App>) -> bool {
    let had = app.inner.lock().unwrap().session.take().is_some();
    if had {
        app.leave.notify_waiters();
    }
    had
}
