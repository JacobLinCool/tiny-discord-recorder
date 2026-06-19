//! Library surface of the recorder, so the HTTP service can be driven both by
//! `main.rs` and by integration tests.

#![forbid(unsafe_code)]

pub mod config;
pub mod handlers;
pub mod ingest;
pub mod session;
pub mod state;

use std::sync::Arc;
use tokio::net::TcpListener;

use crate::state::App;

/// Accept loop: serve HTTP connections until `shutdown` resolves.
pub async fn serve(app: Arc<App>, listener: TcpListener, shutdown: impl std::future::Future) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let app = app.clone();
                        tokio::spawn(handlers::handle_connection(app, stream));
                    }
                    Err(e) => tracing::warn!("accept error: {e}"),
                }
            }
            _ = &mut shutdown => break,
        }
    }
}
