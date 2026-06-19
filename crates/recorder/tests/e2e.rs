//! End-to-end test of the whole service in-process (no live Discord): join →
//! synthetic per-speaker ingest → chunked `audio/ogg; codecs=opus` stream that
//! is validated as a legal Ogg/Opus bitstream.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use recorder::config::Config;
use recorder::serve;
use recorder::state::App;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn test_config(bind: SocketAddr) -> Config {
    Config {
        bind,
        api_token: "test-token".into(),
        discord_token: None,
        guild_allowlist: vec![],
        channel_allowlist: vec![],
        synthetic: true,
    }
}

async fn start_server() -> (SocketAddr, Arc<App>, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = App::new(test_config(addr), 0);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let app2 = app.clone();
    tokio::spawn(async move {
        serve(app2, listener, async {
            let _ = rx.await;
        })
        .await;
    });
    (addr, app, tx)
}

/// Send one request and read the entire (Connection: close) response.
async fn request(addr: SocketAddr, raw: &str) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

fn body_of(resp: &str) -> &str {
    resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
}

/// Tolerant HTTP chunked decoder; stops at the first incomplete chunk.
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let rel = match body[i..].windows(2).position(|w| w == b"\r\n") {
            Some(p) => p,
            None => break,
        };
        let size_line = &body[i..i + rel];
        let size_str = std::str::from_utf8(size_line).unwrap_or("");
        let size = match usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)
        {
            Ok(n) => n,
            Err(_) => break,
        };
        let data_start = i + rel + 2;
        if size == 0 || data_start + size > body.len() {
            break;
        }
        out.extend_from_slice(&body[data_start..data_start + size]);
        i = data_start + size + 2;
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_stream_and_validate_ogg() {
    let (addr, app, shutdown) = start_server().await;

    // healthz needs no auth.
    let health = request(addr, "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(health.contains("200 OK"), "{health}");
    assert!(health.contains("\"status\":\"ok\""));

    // missing auth is rejected.
    let unauth = request(addr, "GET /v1/state HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(unauth.contains("401"), "{unauth}");

    // join.
    let join = request(
        addr,
        "POST /v1/join HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\nContent-Length: 37\r\n\r\n{\"guild_id\":\"111\",\"channel_id\":\"222\"}",
    )
    .await;
    assert!(
        join.contains("201") || join.contains("200"),
        "join failed: {join}"
    );
    assert!(join.contains("\"joined\":true"), "{join}");

    // duplicate join to the SAME channel is idempotent (2xx, not an error).
    let dup = request(
        addr,
        "POST /v1/join HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\nContent-Length: 37\r\n\r\n{\"guild_id\":\"111\",\"channel_id\":\"222\"}",
    )
    .await;
    assert!(dup.contains("\"already\":true"), "{dup}");

    // conflicting join to a DIFFERENT channel is 409.
    let conflict = request(
        addr,
        "POST /v1/join HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\nContent-Length: 37\r\n\r\n{\"guild_id\":\"111\",\"channel_id\":\"999\"}",
    )
    .await;
    assert!(conflict.contains("409"), "{conflict}");

    // Poll until at least one track appears.
    let mut track_id = None;
    for _ in 0..50 {
        let tracks = request(
            addr,
            "GET /v1/tracks HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n",
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(body_of(&tracks)).unwrap_or_default();
        if let Some(first) = v["tracks"].as_array().and_then(|a| a.first()) {
            track_id = first["track_id"].as_str().map(|s| s.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let track_id = track_id.expect("a track should appear");

    // Track detail has the required fields with sensible values.
    let detail = request(
        addr,
        &format!("GET /v1/tracks/{track_id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n"),
    )
    .await;
    let d: serde_json::Value = serde_json::from_str(body_of(&detail)).unwrap();
    assert_eq!(d["codec"], "opus");
    assert_eq!(d["sample_rate"], 48000);
    assert_eq!(d["stream_url"], format!("/v1/tracks/{track_id}/stream"));
    assert!(d["display_name"].as_str().is_some());

    // Open the stream and read enough bytes to cover the headers + a few pages.
    let mut s = TcpStream::connect(addr).await.unwrap();
    let get = format!(
        "GET /v1/tracks/{track_id}/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n"
    );
    s.write_all(get.as_bytes()).await.unwrap();

    let mut buf = vec![0u8; 16 * 1024];
    let mut acc = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while acc.len() < 512 && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), s.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => acc.extend_from_slice(&buf[..n]),
            _ => {}
        }
    }
    drop(s);

    // Split headers/body on the RAW bytes (the body is binary Ogg).
    let sep = acc
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response has a header terminator");
    let header_text = String::from_utf8_lossy(&acc[..sep]);
    assert!(
        header_text.contains("audio/ogg"),
        "content-type: {header_text}"
    );
    assert!(header_text.contains("Transfer-Encoding: chunked"));

    let body = &acc[sep + 4..];
    let ogg = dechunk(body);
    let scan = ogg_opus::scan(&ogg).expect("stream must be valid Ogg");
    assert!(scan.saw_opus_head, "OpusHead sent at stream start");
    assert!(scan.saw_opus_tags, "OpusTags sent at stream start");
    assert!(scan.pages >= 1);
    assert_eq!(scan.bos, 1, "exactly one BOS at the start");

    // State reflects the live session.
    let state = request(
        addr,
        "GET /v1/state HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n",
    )
    .await;
    let sv: serde_json::Value = serde_json::from_str(body_of(&state)).unwrap();
    assert_eq!(sv["connected"], true);
    assert!(sv["active_tracks"].as_u64().unwrap() >= 1);
    assert_eq!(
        sv["max_tracks"].as_u64().unwrap() as usize,
        recorder_core::limits::MAX_TRACKS
    );
    assert_eq!(sv["guild_id"], "111");

    // leave.
    let leave = request(
        addr,
        "DELETE /v1/leave HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n",
    )
    .await;
    assert!(leave.contains("200"), "{leave}");
    assert!(leave.contains("\"left\":true"));

    let _ = app; // keep alive until here
    let _ = shutdown.send(());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_page_and_query_token_auth() {
    let (addr, app, shutdown) = start_server().await;

    // The control panel is served unauthenticated at `/` and `/ui`.
    for path in ["/", "/ui"] {
        let page = request(addr, &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n")).await;
        assert!(page.contains("200 OK"), "{path}: {page}");
        assert!(page.contains("text/html"), "{path} content-type: {page}");
        assert!(
            body_of(&page).contains("<title>Tiny Discord Recorder</title>"),
            "{path} body"
        );
    }

    // Join and wait for a track so the stream endpoint has something to serve.
    let _ = request(
        addr,
        "POST /v1/join HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\nContent-Length: 37\r\n\r\n{\"guild_id\":\"111\",\"channel_id\":\"222\"}",
    )
    .await;
    let mut track_id = None;
    for _ in 0..50 {
        let tracks = request(
            addr,
            "GET /v1/tracks HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-token\r\n\r\n",
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(body_of(&tracks)).unwrap_or_default();
        if let Some(first) = v["tracks"].as_array().and_then(|a| a.first()) {
            track_id = first["track_id"].as_str().map(|s| s.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let track_id = track_id.expect("a track should appear");

    // The stream endpoint accepts the token as a query parameter (so an
    // `<audio>` element, which cannot set headers, can play it).
    let mut s = TcpStream::connect(addr).await.unwrap();
    let get =
        format!("GET /v1/tracks/{track_id}/stream?token=test-token HTTP/1.1\r\nHost: x\r\n\r\n");
    s.write_all(get.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    assert!(head.contains("200 OK"), "stream?token= head: {head}");
    assert!(head.contains("audio/ogg"), "stream?token= head: {head}");
    drop(s);

    // The query token is NOT accepted without it, and NOT accepted on control
    // endpoints (those stay header-only).
    let no_token = request(
        addr,
        &format!("GET /v1/tracks/{track_id}/stream HTTP/1.1\r\nHost: x\r\n\r\n"),
    )
    .await;
    assert!(no_token.contains("401"), "no-token stream: {no_token}");

    let state_query = request(
        addr,
        "GET /v1/state?token=test-token HTTP/1.1\r\nHost: x\r\n\r\n",
    )
    .await;
    assert!(
        state_query.contains("401"),
        "control endpoints must not accept ?token=: {state_query}"
    );

    let _ = app;
    let _ = shutdown.send(());
}
