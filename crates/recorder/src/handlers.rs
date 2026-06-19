//! HTTP routing, auth, the join/leave session lifecycle, and the per-client
//! Ogg/Opus streaming loop.

use std::sync::Arc;

use http_stream::{
    read_request, write_error, write_json, write_response, ApiError, ChunkedResponse, Method,
    Request,
};
use ogg_opus::{OggOpusMuxer, OpusHead};
use recorder_core::limits::CLIENT_WRITE_SCRATCH;
use serde_json::json;
use tokio::io::BufReader;
use tokio::net::TcpStream;

use crate::session;
use crate::state::{App, SubscribeError};

/// The self-contained control-panel UI, served unauthenticated at `GET /`.
/// It holds no secrets; every API call it makes carries the bearer token.
const INDEX_HTML: &str = include_str!("ui.html");

/// Handle one HTTP connection: parse a request, authorise, route.
pub async fn handle_connection(app: Arc<App>, mut stream: TcpStream) {
    let req = {
        let mut reader = BufReader::new(&mut stream);
        match read_request(&mut reader).await {
            Ok(r) => r,
            Err(_) => return, // client gone or malformed; nothing to send back safely
        }
    };

    // Unauthenticated GETs: the liveness probe and the static control panel.
    // The UI page itself carries no secrets; its API calls supply the token.
    if req.method == Method::Get {
        match req.path.as_str() {
            "/healthz" => {
                let _ = write_json(&mut stream, 200, &json!({"status": "ok"})).await;
                return;
            }
            "/" | "/ui" => {
                let _ = write_response(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    INDEX_HTML.as_bytes(),
                )
                .await;
                return;
            }
            _ => {}
        }
    }

    // Auth: a Bearer header, or — only for the audio stream endpoint, which an
    // `<audio>` element loads without the ability to set headers — a `token`
    // query parameter. The query string is never logged.
    let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let is_stream =
        req.method == Method::Get && matches!(segs.as_slice(), ["v1", "tracks", _, "stream"]);
    let header_ok = req.bearer() == Some(app.config.api_token.as_str());
    let query_ok =
        is_stream && query_param(&req.query, "token").as_deref() == Some(&app.config.api_token);
    if !(header_ok || query_ok) {
        let _ = write_error(&mut stream, &ApiError::unauthorized()).await;
        return;
    }

    route(app, req, stream).await;
}

/// Find a URL-decoded query-string parameter by key. Minimal parser for the
/// `token` used by `<audio>` playback; handles `+` and `%XX` escapes.
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn route(app: Arc<App>, req: Request, mut stream: TcpStream) {
    let path = req.path.clone();
    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();

    match (req.method, segs.as_slice()) {
        (Method::Post, ["v1", "join"]) => handle_join(&app, &req, &mut stream).await,
        (Method::Delete, ["v1", "leave"]) => handle_leave(&app, &mut stream).await,
        (Method::Get, ["v1", "state"]) => {
            let view = app.state_view();
            let _ = write_json(&mut stream, 200, &view).await;
        }
        (Method::Get, ["v1", "tracks"]) => {
            let views: Vec<_> = {
                let st = app.inner.lock().unwrap();
                st.tracks.iter().map(|t| t.view()).collect()
            };
            let _ = write_json(&mut stream, 200, &json!({ "tracks": views })).await;
        }
        (Method::Get, ["v1", "tracks", id]) => {
            let view = id
                .parse::<u64>()
                .ok()
                .and_then(|tid| app.inner.lock().unwrap().tracks.get(tid).map(|t| t.view()));
            match view {
                Some(v) => {
                    let _ = write_json(&mut stream, 200, &v).await;
                }
                None => {
                    let _ = write_error(&mut stream, &ApiError::not_found()).await;
                }
            }
        }
        (Method::Get, ["v1", "tracks", id, "stream"]) => match id.parse::<u64>() {
            Ok(tid) => stream_track(app, stream, tid).await,
            Err(_) => {
                let _ = write_error(&mut stream, &ApiError::not_found()).await;
            }
        },
        _ => {
            let _ = write_error(&mut stream, &ApiError::not_found()).await;
        }
    }
}

/// Parse a u64 id from a JSON value that may be a string or a number.
fn json_id(v: &serde_json::Value) -> Option<u64> {
    if let Some(s) = v.as_str() {
        s.parse().ok()
    } else {
        v.as_u64()
    }
}

async fn handle_join(app: &Arc<App>, req: &Request, stream: &mut TcpStream) {
    let body: serde_json::Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            let _ = write_error(stream, &ApiError::bad_request("invalid JSON body")).await;
            return;
        }
    };
    let (guild_id, channel_id) = match (json_id(&body["guild_id"]), json_id(&body["channel_id"])) {
        (Some(g), Some(c)) => (g, c),
        _ => {
            let _ = write_error(
                stream,
                &ApiError::bad_request("guild_id and channel_id are required"),
            )
            .await;
            return;
        }
    };

    if !app.config.guild_allowed(guild_id) || !app.config.channel_allowed(channel_id) {
        let _ = write_error(
            stream,
            &ApiError::new(403, "forbidden", "guild or channel not in allowlist"),
        )
        .await;
        return;
    }

    match session::join(app, guild_id, channel_id) {
        Ok(session::JoinOutcome::Started) => {
            let _ = write_json(
                stream,
                201,
                &json!({"joined": true, "guild_id": guild_id.to_string(), "channel_id": channel_id.to_string()}),
            )
            .await;
        }
        Ok(session::JoinOutcome::AlreadyInThisChannel) => {
            let _ = write_json(
                stream,
                200,
                &json!({"joined": true, "already": true, "guild_id": guild_id.to_string(), "channel_id": channel_id.to_string()}),
            )
            .await;
        }
        Err(session::JoinError::Conflict {
            guild_id: g,
            channel_id: c,
        }) => {
            let _ = write_error(
                stream,
                &ApiError::conflict(format!(
                    "already in a different session (guild {g}, channel {c}); leave first"
                )),
            )
            .await;
        }
    }
}

async fn handle_leave(app: &Arc<App>, stream: &mut TcpStream) {
    if session::leave(app) {
        let _ = write_json(stream, 200, &json!({"left": true})).await;
    } else {
        let _ = write_error(stream, &ApiError::conflict("no active session")).await;
    }
}

/// Stream a track as a chunked `audio/ogg; codecs=opus` response. Headers go out
/// immediately; each Opus packet becomes one Ogg page flushed at once.
async fn stream_track(app: Arc<App>, mut stream: TcpStream, track_id: u64) {
    let sink = match app.subscribe(track_id) {
        Ok(s) => s,
        Err(SubscribeError::NoSuchTrack) => {
            let _ = write_error(&mut stream, &ApiError::not_found()).await;
            return;
        }
        Err(SubscribeError::TooMany) => {
            let _ = write_error(&mut stream, &ApiError::too_many()).await;
            return;
        }
    };
    let client_id = sink.client_id;

    let mut resp = match ChunkedResponse::begin(&mut stream, 200, "audio/ogg; codecs=opus").await {
        Ok(r) => r,
        Err(_) => {
            app.inner.lock().unwrap().remove_client(client_id);
            return;
        }
    };

    // Unique serial seed per track so chained/concurrent streams never collide.
    let mut muxer = OggOpusMuxer::new(track_id as u32 ^ 0xA17B_0000, OpusHead::default());
    let mut out: Vec<u8> = Vec::with_capacity(CLIENT_WRITE_SCRATCH);

    // Send OpusHead + OpusTags the instant the client connects.
    muxer.begin(&mut out);
    if resp.write(&out).await.is_err() {
        finish_stream(&app, resp, client_id).await;
        return;
    }

    let mut batch: Vec<recorder_core::OpusPacket> = Vec::with_capacity(8);
    let mut errored = false;
    'outer: loop {
        sink.notify.notified().await;
        batch.clear();
        sink.drain_into(&mut batch);
        for pkt in batch.drain(..) {
            // Note: a discontinuity (`pkt.restart_before`, e.g. the speaker
            // paused) is intentionally NOT chained here. Emitting an EOS page
            // mid-stream would make a browser `<audio>` element treat the stream
            // as ended and stop. The muxer's granule stays monotonic across the
            // gap, so a single continuous logical stream is valid; the silence is
            // simply elided (which also keeps live latency low).
            out.clear();
            match muxer.write_packet(&mut out, pkt.payload(), false) {
                Ok(_) => {
                    if resp.write(&out).await.is_err() {
                        errored = true;
                        break 'outer;
                    }
                    // Pipeline latency: ingress -> just after this socket write.
                    let elapsed_ns = app.now_ns().saturating_sub(pkt.ingress_ns);
                    app.record_latency_us(elapsed_ns / 1000);
                }
                Err(_) => {
                    app.inner.lock().unwrap().drops.malformed += 1;
                }
            }
        }
        if sink.is_closed() {
            break;
        }
    }

    if !errored {
        // Graceful end: close the logical stream with an EOS page.
        out.clear();
        muxer.restart(&mut out);
        let _ = resp.write(&out).await;
    }
    finish_stream(&app, resp, client_id).await;
}

async fn finish_stream(app: &Arc<App>, resp: ChunkedResponse<'_>, client_id: u64) {
    let _ = resp.finish().await;
    app.inner.lock().unwrap().remove_client(client_id);
}
