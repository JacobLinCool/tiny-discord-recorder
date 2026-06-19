//! The `VoiceSource` abstraction decouples the recorder's data plane from the
//! Discord transport. A source emits [`VoiceEvent`]s over a **bounded** channel;
//! the recorder routes them into tracks and client streams. This lets the full
//! join→ingest→Ogg-stream pipeline be integration-tested with [`SyntheticSource`]
//! without a live Discord connection, while the real [`crate::live`] source
//! (feature `live`) drives the same events from the wire.

use tokio::sync::mpsc::Sender;

/// Events produced by a voice source. `Opus` payloads are already
/// transport-decrypted (and, when DAVE is off, are plaintext Opus).
#[derive(Debug, Clone)]
pub enum VoiceEvent {
    /// Voice UDP is up; our own SSRC is known.
    Connected { ssrc: u32 },
    /// A `Speaking` event bound an SSRC to a user.
    SpeakingBind {
        ssrc: u32,
        user_id: u64,
        speaking: bool,
    },
    /// Identity learned from a voice state / member object.
    Identity {
        user_id: u64,
        username: Option<String>,
        global_name: Option<String>,
        guild_nick: Option<String>,
    },
    /// One decrypted Opus packet for an SSRC, with ingress timestamp (ns) and a
    /// flag indicating a detected discontinuity before this packet.
    Opus {
        ssrc: u32,
        payload: Vec<u8>,
        ingress_ns: u64,
        restart_before: bool,
    },
    /// A user left the channel.
    UserLeft { user_id: u64 },
    /// The voice connection was re-established (resume/failover); tracks reset.
    Reconnected,
    /// The source has stopped.
    Disconnected,
}

/// A source that synthesises deterministic voice traffic for tests and demos:
/// `speakers` users each emitting a valid 20 ms Opus packet every 20 ms, with a
/// single reconnect injected partway through.
pub struct SyntheticSource {
    pub speakers: u32,
    pub packets_per_speaker: u32,
    /// Emit a `Reconnected` event after this many packet rounds (0 = never).
    pub reconnect_after_rounds: u32,
    /// Sleep this many milliseconds between packet rounds (0 = as fast as
    /// possible, for tests). Set to 20 to mimic real-time 20 ms Opus pacing.
    pub pace_ms: u64,
}

impl Default for SyntheticSource {
    fn default() -> Self {
        SyntheticSource {
            speakers: 2,
            packets_per_speaker: 50,
            reconnect_after_rounds: 0,
            pace_ms: 0,
        }
    }
}

impl SyntheticSource {
    /// A minimal valid Opus packet: TOC config 1 (SILK NB 20 ms), code 0, mono,
    /// followed by a few payload bytes so the muxer has something to frame.
    fn opus_20ms(seed: u8) -> Vec<u8> {
        vec![1 << 3, seed, seed ^ 0x5A, 0x00]
    }

    /// Run the source, sending events until complete or the channel closes.
    /// `now_ns` is injected for determinism in tests.
    pub async fn run(self, tx: Sender<VoiceEvent>, mut now_ns: impl FnMut() -> u64) {
        for i in 0..self.speakers {
            let user_id = 1000 + i as u64;
            let ssrc = 5000 + i;
            if tx
                .send(VoiceEvent::SpeakingBind {
                    ssrc,
                    user_id,
                    speaking: true,
                })
                .await
                .is_err()
            {
                return;
            }
            let _ = tx
                .send(VoiceEvent::Identity {
                    user_id,
                    username: Some(format!("user{i}")),
                    global_name: Some(format!("User {i}")),
                    guild_nick: None,
                })
                .await;
        }

        for round in 0..self.packets_per_speaker {
            if self.reconnect_after_rounds != 0 && round == self.reconnect_after_rounds {
                if tx.send(VoiceEvent::Reconnected).await.is_err() {
                    return;
                }
                // Re-announce speakers after reconnect (new epoch).
                for i in 0..self.speakers {
                    let _ = tx
                        .send(VoiceEvent::SpeakingBind {
                            ssrc: 5000 + i,
                            user_id: 1000 + i as u64,
                            speaking: true,
                        })
                        .await;
                }
            }
            for i in 0..self.speakers {
                let evt = VoiceEvent::Opus {
                    ssrc: 5000 + i,
                    payload: Self::opus_20ms(round as u8),
                    ingress_ns: now_ns(),
                    restart_before: false,
                };
                if tx.send(evt).await.is_err() {
                    return;
                }
            }
            if self.pace_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.pace_ms)).await;
            }
        }
        let _ = tx.send(VoiceEvent::Disconnected).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn synthetic_emits_binds_then_opus() {
        let (tx, mut rx) = mpsc::channel(64);
        let src = SyntheticSource {
            speakers: 2,
            packets_per_speaker: 3,
            reconnect_after_rounds: 0,
            pace_ms: 0,
        };
        let mut clock = 0u64;
        tokio::spawn(async move {
            src.run(tx, move || {
                clock += 1_000_000;
                clock
            })
            .await;
        });

        let mut binds = 0;
        let mut opus = 0;
        let mut disconnected = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                VoiceEvent::SpeakingBind { .. } => binds += 1,
                VoiceEvent::Opus { payload, .. } => {
                    assert_eq!(payload[0], 1 << 3, "valid Opus TOC");
                    opus += 1;
                }
                VoiceEvent::Disconnected => {
                    disconnected = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(binds, 2);
        assert_eq!(opus, 6, "2 speakers * 3 rounds");
        assert!(disconnected);
    }

    #[tokio::test]
    async fn synthetic_injects_reconnect() {
        let (tx, mut rx) = mpsc::channel(64);
        let src = SyntheticSource {
            speakers: 1,
            packets_per_speaker: 4,
            reconnect_after_rounds: 2,
            pace_ms: 0,
        };
        tokio::spawn(async move {
            src.run(tx, || 0).await;
        });
        let mut reconnects = 0;
        while let Some(ev) = rx.recv().await {
            if let VoiceEvent::Reconnected = ev {
                reconnects += 1;
            }
            if matches!(ev, VoiceEvent::Disconnected) {
                break;
            }
        }
        assert_eq!(reconnects, 1);
    }
}
