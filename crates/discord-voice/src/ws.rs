//! A minimal WebSocket client over rustls TLS — just enough for the Discord
//! gateways (text frames, ping/pong, close). Feature `live` only.
//!
//! Not a general-purpose implementation: it assumes server frames are unmasked
//! (per RFC 6455) and that gateway messages are unfragmented text, which is true
//! for Discord's JSON gateways.

use std::sync::Arc;

use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

type Tls = TlsStream<TcpStream>;

pub struct WsStream {
    inner: Tls,
}

/// A decoded application WebSocket message.
#[derive(Debug)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
}

const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

impl WsStream {
    /// TLS-connect to `host:port` and perform the WebSocket upgrade for `path`.
    /// The voice endpoint's port matters: a session allocated on `host:2087` is
    /// rejected (4006) if you connect to `host:443`.
    pub async fn connect(host: &str, port: u16, path: &str) -> std::io::Result<WsStream> {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;

        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true).ok();
        let mut tls = connector.connect(server_name, tcp).await?;

        // WebSocket upgrade handshake.
        let mut key = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key);
        let key_b64 = base64_encode(&key);
        let host_header = if port == 443 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key_b64}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        tls.write_all(req.as_bytes()).await?;
        tls.flush().await?;

        // Read response headers up to the blank line.
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        loop {
            let n = tls.read(&mut b).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "ws handshake closed",
                ));
            }
            head.push(b[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
            if head.len() > 8192 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "ws handshake too large",
                ));
            }
        }
        if !head.starts_with(b"HTTP/1.1 101") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ws upgrade rejected",
            ));
        }
        Ok(WsStream { inner: tls })
    }

    /// Send a text frame (client frames are masked).
    pub async fn send_text(&mut self, text: &str) -> std::io::Result<()> {
        self.send_frame(OP_TEXT, text.as_bytes()).await
    }

    /// Send a binary frame (used for DAVE MLS opcodes 26/28).
    pub async fn send_binary(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.send_frame(OP_BINARY, data).await
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode); // FIN + opcode
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mut mask = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut mask);
        frame.extend_from_slice(&mask);
        for (i, &byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i % 4]);
        }
        self.inner.write_all(&frame).await?;
        self.inner.flush().await
    }

    /// Receive the next text message, transparently answering pings and
    /// returning `None` on close. Binary frames (DAVE) are ignored here; the
    /// voice connection uses [`Self::recv`] to see both.
    pub async fn recv_text(&mut self) -> std::io::Result<Option<String>> {
        loop {
            match self.recv().await? {
                Some(WsMessage::Text(t)) => return Ok(Some(t)),
                Some(WsMessage::Binary(_)) => continue,
                None => return Ok(None),
            }
        }
    }

    /// Receive the next application message (text or binary), transparently
    /// answering pings and returning `None` on close.
    pub async fn recv(&mut self) -> std::io::Result<Option<WsMessage>> {
        loop {
            let (opcode, payload) = match self.recv_frame().await? {
                Some(f) => f,
                None => return Ok(None),
            };
            match opcode {
                OP_TEXT => {
                    return Ok(Some(WsMessage::Text(
                        String::from_utf8_lossy(&payload).into_owned(),
                    )));
                }
                OP_BINARY => return Ok(Some(WsMessage::Binary(payload))),
                OP_PING => {
                    self.send_frame(OP_PONG, &payload).await?;
                }
                OP_PONG => {}
                OP_CLOSE => {
                    if payload.len() >= 2 {
                        let code = u16::from_be_bytes([payload[0], payload[1]]);
                        let reason = String::from_utf8_lossy(&payload[2..]);
                        tracing::warn!("websocket closed: code={code} reason={reason}");
                    }
                    return Ok(None);
                }
                _ => {}
            }
        }
    }

    async fn recv_frame(&mut self) -> std::io::Result<Option<(u8, Vec<u8>)>> {
        let mut hdr = [0u8; 2];
        if self.inner.read_exact(&mut hdr).await.is_err() {
            return Ok(None);
        }
        let opcode = hdr[0] & 0x0f;
        let masked = hdr[1] & 0x80 != 0;
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            self.inner.read_exact(&mut ext).await?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            self.inner.read_exact(&mut ext).await?;
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            self.inner.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len];
        self.inner.read_exact(&mut payload).await?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        Ok(Some((opcode, payload)))
    }
}

/// Standard base64 (for the Sec-WebSocket-Key nonce).
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
