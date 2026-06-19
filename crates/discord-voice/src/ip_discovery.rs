//! Discord UDP IP discovery (the 74-byte request/response exchange used to learn
//! our public ip:port for `Select Protocol`).

/// Total length of an IP-discovery datagram.
pub const PACKET_LEN: usize = 74;
const TYPE_REQUEST: u16 = 0x0001;
const TYPE_RESPONSE: u16 = 0x0002;
const MESSAGE_LEN: u16 = 70; // length field value (everything after type+length)

/// Build a discovery request for our `ssrc`.
pub fn build_request(ssrc: u32) -> [u8; PACKET_LEN] {
    let mut p = [0u8; PACKET_LEN];
    p[0..2].copy_from_slice(&TYPE_REQUEST.to_be_bytes());
    p[2..4].copy_from_slice(&MESSAGE_LEN.to_be_bytes());
    p[4..8].copy_from_slice(&ssrc.to_be_bytes());
    p
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub ssrc: u32,
    pub address: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryError {
    WrongLength,
    NotResponse,
    BadAddress,
}

/// Parse a discovery response datagram.
pub fn parse_response(buf: &[u8]) -> Result<Discovered, DiscoveryError> {
    if buf.len() != PACKET_LEN {
        return Err(DiscoveryError::WrongLength);
    }
    let ty = u16::from_be_bytes([buf[0], buf[1]]);
    if ty != TYPE_RESPONSE {
        return Err(DiscoveryError::NotResponse);
    }
    let ssrc = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let addr_bytes = &buf[8..72];
    let end = addr_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(addr_bytes.len());
    let address = std::str::from_utf8(&addr_bytes[..end])
        .map_err(|_| DiscoveryError::BadAddress)?
        .to_string();
    if address.is_empty() {
        return Err(DiscoveryError::BadAddress);
    }
    let port = u16::from_be_bytes([buf[72], buf[73]]);
    Ok(Discovered {
        ssrc,
        address,
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_is_well_formed() {
        let r = build_request(0xCAFEBABE);
        assert_eq!(r.len(), PACKET_LEN);
        assert_eq!(&r[0..2], &TYPE_REQUEST.to_be_bytes());
        assert_eq!(u16::from_be_bytes([r[2], r[3]]), MESSAGE_LEN);
        assert_eq!(u32::from_be_bytes([r[4], r[5], r[6], r[7]]), 0xCAFEBABE);
    }

    #[test]
    fn parses_response_roundtrip() {
        let mut p = [0u8; PACKET_LEN];
        p[0..2].copy_from_slice(&TYPE_RESPONSE.to_be_bytes());
        p[2..4].copy_from_slice(&MESSAGE_LEN.to_be_bytes());
        p[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        let ip = b"203.0.113.7";
        p[8..8 + ip.len()].copy_from_slice(ip);
        p[72..74].copy_from_slice(&50000u16.to_be_bytes());

        let d = parse_response(&p).unwrap();
        assert_eq!(d.ssrc, 0x1234_5678);
        assert_eq!(d.address, "203.0.113.7");
        assert_eq!(d.port, 50000);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(parse_response(&[0u8; 10]), Err(DiscoveryError::WrongLength));
        let mut p = [0u8; PACKET_LEN];
        p[0..2].copy_from_slice(&TYPE_REQUEST.to_be_bytes());
        assert_eq!(parse_response(&p), Err(DiscoveryError::NotResponse));
    }
}
