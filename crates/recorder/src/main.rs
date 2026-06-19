//! Discord Voice Recorder — single-binary HTTP service.
//!
//! Binds an HTTP API (default `127.0.0.1:7700`), and on `POST /v1/join` connects
//! to one Discord voice channel, splitting each speaker into an independent Ogg
//! Opus track streamed over chunked HTTP. No mixing, no transcoding, no disk.

#![forbid(unsafe_code)]

use std::time::{SystemTime, UNIX_EPOCH};

use recorder::config::Config;
use recorder::serve;
use recorder::state::App;
use tokio::net::TcpListener;

fn main() {
    // Single-threaded runtime: the workload is I/O-bound and tiny, and one
    // thread keeps the memory footprint (thread stacks) minimal.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(2);
        }
    };

    let started_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let bind = config.bind;
    let synthetic_note = if cfg!(not(feature = "live")) {
        " (built without `live`; synthetic source only)"
    } else {
        ""
    };
    let app = App::new(config, started_unix_ms);

    let listener = match TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {bind}: {e}");
            std::process::exit(2);
        }
    };
    // Never log the bot token or API token.
    tracing::info!("recorder listening on http://{bind}{synthetic_note}");

    let app_for_shutdown = app.clone();
    serve(app, listener, async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutting down");
        app_for_shutdown.leave.notify_waiters();
    })
    .await;
}
