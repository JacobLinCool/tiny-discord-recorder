//! Live DAVE verification tool.
//!
//! Connects to real Discord with a bot token, discovers (or uses) a voice
//! channel, joins it advertising DAVE protocol v1, and runs the MLS group-join
//! lifecycle while logging progress. After a fixed window it reports what it
//! observed and leaves.
//!
//! Environment:
//!   DISCORD_BOT_TOKEN   (required)
//!   DISCORD_GUILD_ID    (required)
//!   DISCORD_CHANNEL_ID  (optional; otherwise the first voice channel is used)
//!   DAVE_CHECK_SECONDS  (optional; default 45)
//!
//! Run: `scripts/dave-check.sh`

use std::collections::HashMap;
use std::time::Duration;

use discord_voice::live::{self, LiveConfig};
use discord_voice::source::VoiceEvent;
use ogg_opus::{OggOpusMuxer, OpusHead};
use tokio::sync::mpsc;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    let token = env("DISCORD_BOT_TOKEN");
    let guild_id: u64 = env("DISCORD_GUILD_ID")
        .parse()
        .expect("guild id must be u64");
    let seconds: u64 = std::env::var("DAVE_CHECK_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(45);

    let channel_id: u64 = match std::env::var("DISCORD_CHANNEL_ID")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(id) => id,
        None => {
            println!("discovering voice channels in guild {guild_id}...");
            let channels = live::discover_voice_channels(&token, guild_id)
                .await
                .expect("failed to discover voice channels");
            for (id, name) in &channels {
                println!("  voice channel: {id}  #{name}");
            }
            channels
                .first()
                .map(|(id, _)| *id)
                .expect("guild has no voice channels")
        }
    };
    println!("joining guild {guild_id} channel {channel_id} with DAVE v1 advertised");

    let (tx, mut rx) = mpsc::channel::<VoiceEvent>(64);
    let cfg = LiveConfig {
        bot_token: token,
        guild_id,
        channel_id,
    };

    // Graceful shutdown after the window so the bot cleanly leaves voice (no
    // ghost session / no in-out flicker).
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let runner = tokio::spawn(async move {
        let start = std::time::Instant::now();
        let now_ns: live::NowNs = std::sync::Arc::new(move || start.elapsed().as_nanos() as u64);
        let shutdown = async move {
            let _ = stop_rx.await;
        };
        if let Err(e) = live::run(cfg, tx, now_ns, shutdown).await {
            eprintln!("live::run ended: {e}");
        }
    });

    // Capture each speaker's DECRYPTED Opus into a real Ogg/Opus file (via the
    // production muxer) so the audio can be played back and verified by ear.
    let capture_dir = std::env::var("DAVE_CAPTURE_DIR").unwrap_or_else(|_| "/tmp".to_string());
    struct Track {
        muxer: OggOpusMuxer,
        bytes: Vec<u8>,
    }
    let mut tracks: HashMap<u32, Track> = HashMap::new();

    let mut speaking = 0u64;
    let mut opus = 0u64;
    let mut connected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) => match ev {
                VoiceEvent::Connected { ssrc } => {
                    connected = true;
                    println!("[event] connected, our ssrc={ssrc}");
                }
                VoiceEvent::SpeakingBind {
                    ssrc,
                    user_id,
                    speaking: sp,
                } => {
                    speaking += 1;
                    println!("[event] speaking bind ssrc={ssrc} user={user_id} speaking={sp}");
                }
                VoiceEvent::Opus {
                    ssrc,
                    payload,
                    restart_before,
                    ..
                } => {
                    opus += 1;
                    if opus % 50 == 1 {
                        println!("[event] opus #{opus} ssrc={ssrc} ({} bytes)", payload.len());
                    }
                    let track = tracks.entry(ssrc).or_insert_with(|| Track {
                        muxer: OggOpusMuxer::new(ssrc, OpusHead::default()),
                        bytes: Vec::new(),
                    });
                    if restart_before {
                        track.muxer.restart(&mut track.bytes);
                    }
                    // Drop packets the muxer rejects (invalid Opus TOC).
                    let _ = track.muxer.write_packet(&mut track.bytes, &payload, false);
                }
                VoiceEvent::Disconnected => {
                    println!("[event] disconnected");
                    break;
                }
                _ => {}
            },
            Ok(None) => break,
            Err(_) => break, // window elapsed
        }
    }

    // Flush each speaker's stream to a .ogg file.
    let mut files = Vec::new();
    for (ssrc, mut track) in tracks {
        track.muxer.restart(&mut track.bytes); // close the logical stream (EOS)
        if track.bytes.len() < 100 {
            continue;
        }
        let path = format!("{capture_dir}/dave_capture_ssrc{ssrc}.ogg");
        if std::fs::write(&path, &track.bytes).is_ok() {
            println!("wrote {} ({} bytes)", path, track.bytes.len());
            files.push(path);
        }
    }

    // Ask the connection to leave cleanly, then give it a moment to send the
    // leave before the process exits.
    let _ = stop_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), runner).await;
    println!("\n==================== DAVE CHECK SUMMARY ====================");
    println!("voice connected     : {connected}");
    println!("speaking binds      : {speaking}");
    println!("opus packets decoded: {opus}");
    println!("captured ogg files  : {files:?}");
    println!("(See INFO logs above for the DAVE/MLS lifecycle: external sender,");
    println!(" key package, proposals, commit/welcome, group ready.)");
    println!("===========================================================");
}

fn env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("missing env var {key}"))
}
