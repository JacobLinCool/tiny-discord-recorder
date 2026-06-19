//! The ingest task: consume [`VoiceEvent`]s from whichever source is active and
//! drive the track registry + client fan-out. Bounded throughout; it holds the
//! state lock only briefly per event.

use std::sync::Arc;

use discord_voice::source::VoiceEvent;
use tokio::sync::mpsc::Receiver;

use crate::state::App;

pub async fn run_ingest(app: Arc<App>, mut rx: Receiver<VoiceEvent>) {
    loop {
        tokio::select! {
            _ = app.leave.notified() => {
                tracing::info!("ingest: leave requested");
                break;
            }
            maybe = rx.recv() => {
                match maybe {
                    Some(ev) => handle_event(&app, ev),
                    None => break,
                }
            }
        }
    }
    // Close all clients so their streams terminate cleanly.
    let clients = {
        let st = app.inner.lock().unwrap();
        st.clients.clone()
    };
    for c in clients {
        c.close();
    }
}

fn handle_event(app: &Arc<App>, ev: VoiceEvent) {
    match ev {
        VoiceEvent::Connected { ssrc } => {
            let mut st = app.inner.lock().unwrap();
            if let Some(s) = st.session.as_mut() {
                s.our_ssrc = Some(ssrc);
                s.connected = true;
            }
        }
        VoiceEvent::SpeakingBind {
            ssrc,
            user_id,
            speaking,
        } => {
            let now = app.now_ms();
            app.inner
                .lock()
                .unwrap()
                .tracks
                .bind_speaking(ssrc, user_id, speaking, now);
        }
        VoiceEvent::Identity {
            user_id,
            username,
            global_name,
            guild_nick,
        } => {
            let mut st = app.inner.lock().unwrap();
            st.tracks.update_identity(
                user_id,
                recorder_core::Identity {
                    username,
                    global_name,
                    guild_nick,
                },
            );
        }
        VoiceEvent::Opus {
            ssrc,
            payload,
            ingress_ns,
            restart_before,
        } => {
            app.ingest_opus(ssrc, &payload, ingress_ns, restart_before);
        }
        VoiceEvent::UserLeft { user_id } => {
            app.inner.lock().unwrap().tracks.remove_user(user_id);
        }
        VoiceEvent::Reconnected => {
            let clients = {
                let mut st = app.inner.lock().unwrap();
                st.conns.reconnects += 1;
                // SSRCs may be reassigned: reset tracks to avoid cross-wiring and
                // end all in-flight client streams.
                st.tracks.reset_for_reconnect();
                std::mem::take(&mut st.clients)
            };
            for c in clients {
                c.close();
            }
        }
        VoiceEvent::Disconnected => {
            let mut st = app.inner.lock().unwrap();
            if let Some(s) = st.session.as_mut() {
                s.connected = false;
            }
        }
    }
}
