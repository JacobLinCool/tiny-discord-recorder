//! Minimal HTTP/1.1 server primitives for the recorder's JSON API and chunked
//! Ogg audio streaming. Hand-rolled on `tokio` so every read is bounded and
//! every audio page is flushed immediately.
//!
//! Design rules enforced here:
//! * Request line + headers are read into a fixed-size buffer; oversize requests
//!   are rejected instead of growing memory.
//! * Bodies are capped at [`recorder_core::limits::MAX_REQUEST_BODY`].
//! * A streaming response uses `Transfer-Encoding: chunked` and flushes after
//!   every chunk, so the first audio page reaches the client with no buffering.
//! * All errors share one JSON envelope ([`ApiError`]).

#![forbid(unsafe_code)]

use recorder_core::limits;
use serde::Serialize;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Maximum bytes for the request line + all headers combined.
const MAX_HEAD_BYTES: usize = 8 * 1024;
/// Maximum number of header lines.
const MAX_HEADERS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
    Other,
}

impl Method {
    fn parse(s: &str) -> Method {
        match s {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "DELETE" => Method::Delete,
            _ => Method::Other,
        }
    }
}

/// A parsed request: method, path, raw query, bounded headers and body.
#[derive(Debug)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Extract a `Bearer <token>` Authorization header, if present.
    pub fn bearer(&self) -> Option<&str> {
        self.header("authorization")
            .and_then(|h| h.strip_prefix("Bearer "))
            .map(str::trim)
    }
}

/// Error reading/parsing a request.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// Connection closed before a full request arrived.
    Closed,
    /// Head exceeded [`MAX_HEAD_BYTES`] or too many headers.
    HeadTooLarge,
    /// Malformed request line/headers.
    Malformed,
    /// Body exceeded the cap.
    BodyTooLarge,
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

/// Read and parse one request from a buffered stream, enforcing all caps.
pub async fn read_request(reader: &mut BufReader<&mut TcpStream>) -> Result<Request, ReadError> {
    // --- Read head up to the blank line, bounded. ---
    let mut head = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = reader.read(&mut byte).await?;
        if n == 0 {
            return Err(if head.is_empty() {
                ReadError::Closed
            } else {
                ReadError::Malformed
            });
        }
        head.push(byte[0]);
        if head.len() > MAX_HEAD_BYTES {
            return Err(ReadError::HeadTooLarge);
        }
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let text = std::str::from_utf8(&head).map_err(|_| ReadError::Malformed)?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(ReadError::Malformed)?;
    let mut parts = request_line.split(' ');
    let method = Method::parse(parts.next().ok_or(ReadError::Malformed)?);
    let target = parts.next().ok_or(ReadError::Malformed)?;
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ReadError::HeadTooLarge);
        }
        let (k, v) = line.split_once(':').ok_or(ReadError::Malformed)?;
        let k = k.trim().to_string();
        let v = v.trim().to_string();
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.parse().map_err(|_| ReadError::Malformed)?;
        }
        headers.push((k, v));
    }

    if content_length > limits::MAX_REQUEST_BODY {
        return Err(ReadError::BodyTooLarge);
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .await
            .map_err(|_| ReadError::Closed)?;
    }

    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// Unified error envelope returned for every failure.
#[derive(Debug, Clone, Serialize)]
pub struct ApiError {
    pub error: ApiErrorBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiErrorBody {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        ApiError {
            error: ApiErrorBody {
                status,
                code,
                message: message.into(),
            },
        }
    }

    pub fn unauthorized() -> Self {
        Self::new(401, "unauthorized", "missing or invalid bearer token")
    }
    pub fn not_found() -> Self {
        Self::new(404, "not_found", "resource not found")
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(409, "conflict", msg)
    }
    pub fn too_many() -> Self {
        Self::new(429, "too_many_requests", "resource limit reached")
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(503, "unavailable", msg)
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(400, "bad_request", msg)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Write a buffered (non-streaming) response with an explicit body.
pub async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        status,
        reason(status),
        content_type,
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

/// Serialise `value` as JSON and send it with the given status.
pub async fn write_json<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    value: &T,
) -> io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json", &body).await
}

/// Send a unified error response.
pub async fn write_error(stream: &mut TcpStream, err: &ApiError) -> io::Result<()> {
    write_json(stream, err.error.status, err).await
}

/// A chunked-transfer response writer. Each [`ChunkedResponse::write`] emits one
/// HTTP chunk and flushes immediately, so audio pages are not buffered.
pub struct ChunkedResponse<'a> {
    stream: &'a mut TcpStream,
    finished: bool,
}

impl<'a> ChunkedResponse<'a> {
    /// Begin a chunked response, sending status + headers.
    pub async fn begin(
        stream: &'a mut TcpStream,
        status: u16,
        content_type: &str,
    ) -> io::Result<ChunkedResponse<'a>> {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\n\r\n",
            status,
            reason(status),
            content_type
        );
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        Ok(ChunkedResponse {
            stream,
            finished: false,
        })
    }

    /// Write one chunk and flush. A zero-length `data` is a no-op (a 0-length
    /// chunk would prematurely terminate the stream).
    pub async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let header = format!("{:x}\r\n", data.len());
        self.stream.write_all(header.as_bytes()).await?;
        self.stream.write_all(data).await?;
        self.stream.write_all(b"\r\n").await?;
        self.stream.flush().await
    }

    /// Send the terminating zero-length chunk.
    pub async fn finish(mut self) -> io::Result<()> {
        self.finished = true;
        self.stream.write_all(b"0\r\n\r\n").await?;
        self.stream.flush().await
    }
}

impl Drop for ChunkedResponse<'_> {
    fn drop(&mut self) {
        debug_assert!(
            self.finished || std::thread::panicking(),
            "ChunkedResponse dropped without finish(); client likely disconnected"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn one_shot_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req = {
                let mut reader = BufReader::new(&mut sock);
                read_request(&mut reader).await.unwrap()
            };
            match (req.method, req.path.as_str()) {
                (Method::Post, "/echo") => {
                    if req.bearer() != Some("secret") {
                        write_error(&mut sock, &ApiError::unauthorized())
                            .await
                            .unwrap();
                    } else {
                        write_response(&mut sock, 200, "text/plain", &req.body)
                            .await
                            .unwrap();
                    }
                }
                (Method::Get, "/stream") => {
                    let mut c = ChunkedResponse::begin(&mut sock, 200, "audio/ogg")
                        .await
                        .unwrap();
                    c.write(b"OggS-page-1").await.unwrap();
                    c.write(b"OggS-page-2").await.unwrap();
                    c.finish().await.unwrap();
                }
                _ => {
                    write_error(&mut sock, &ApiError::not_found())
                        .await
                        .unwrap();
                }
            }
        });
        (addr, handle)
    }

    async fn raw_request(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn auth_required() {
        let (addr, h) = one_shot_server().await;
        let resp = raw_request(
            addr,
            "POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nhi",
        )
        .await;
        assert!(resp.contains("401"), "{resp}");
        assert!(resp.contains("\"code\":\"unauthorized\""), "{resp}");
        h.await.unwrap();
    }

    #[tokio::test]
    async fn echo_with_auth() {
        let (addr, h) = one_shot_server().await;
        let resp = raw_request(
            addr,
            "POST /echo HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret\r\nContent-Length: 5\r\n\r\nhello",
        )
        .await;
        assert!(resp.contains("200 OK"), "{resp}");
        assert!(resp.ends_with("hello"), "{resp}");
        h.await.unwrap();
    }

    #[tokio::test]
    async fn chunked_stream_framing() {
        let (addr, h) = one_shot_server().await;
        let resp = raw_request(addr, "GET /stream HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.contains("Transfer-Encoding: chunked"), "{resp}");
        assert!(resp.contains("b\r\nOggS-page-1\r\n"), "{resp}");
        assert!(
            resp.trim_end().ends_with('0'),
            "ends with terminator: {resp}"
        );
        h.await.unwrap();
    }

    #[tokio::test]
    async fn not_found_envelope() {
        let (addr, h) = one_shot_server().await;
        let resp = raw_request(addr, "GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.contains("404"), "{resp}");
        assert!(resp.contains("\"code\":\"not_found\""), "{resp}");
        h.await.unwrap();
    }
}
