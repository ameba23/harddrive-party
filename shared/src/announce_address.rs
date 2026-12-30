use crate::PeerId;
use base64::{prelude::BASE64_STANDARD_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use thiserror::Error;

/// Details of an announced peer
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Hash, Eq)]
pub struct AnnounceAddress {
    connection_candidates: Vec<PeerConnectionDetails>,
    pub peer_id: PeerId,
}

impl AnnounceAddress {
    pub fn new(
        peer_id: PeerId,
        connection_details_ipv4: PeerConnectionDetails,
        connection_details_ipv6: Option<PeerConnectionDetails>,
    ) -> Self {
        debug_assert!(connection_details_ipv4.is_ipv4());
        let mut connection_candidates = vec![connection_details_ipv4];
        if let Some(v6) = connection_details_ipv6 {
            debug_assert!(v6.is_ipv6());
            connection_candidates.push(v6);
        }
        Self {
            peer_id,
            connection_candidates,
        }
    }

    /// Only used to reconstruct after deserializing the internal candidate list
    /// (e.g. from storage). Prefer [`Self::new`] for ordinary construction.
    pub fn from_candidates(
        peer_id: PeerId,
        connection_candidates: Vec<PeerConnectionDetails>,
    ) -> Self {
        Self {
            peer_id,
            connection_candidates,
        }
    }

    pub fn get_ipv4_candidate(&self) -> Option<&PeerConnectionDetails> {
        self.connection_candidates.iter().find(|c| c.is_ipv4())
    }

    pub fn get_ipv6_candidate(&self) -> Option<&PeerConnectionDetails> {
        self.connection_candidates.iter().find(|c| c.is_ipv6())
    }

    pub fn connection_candidates(&self) -> &[PeerConnectionDetails] {
        &self.connection_candidates
    }

    pub fn has_ipv4_without_nat(&self) -> bool {
        matches!(
            self.get_ipv4_candidate(),
            Some(PeerConnectionDetails::NoNat(_))
        )
    }

    pub fn from_string(input_string: String) -> Result<Self, AnnounceAddressDecodeError> {
        if !input_string.is_ascii() || input_string.len() <= PeerId::ENCODED_LENGTH {
            return Err(AnnounceAddressDecodeError::BadLength);
        }
        let input_string = input_string
            .strip_prefix("v2:")
            .ok_or(AnnounceAddressDecodeError::UnsupportedVersion)?;
        if input_string.len() <= PeerId::ENCODED_LENGTH {
            return Err(AnnounceAddressDecodeError::BadLength);
        }
        let (key, payload) = input_string.split_at(PeerId::ENCODED_LENGTH);
        let peer_id = key
            .parse()
            .map_err(|error: crate::peer_id::PeerIdParseError| {
                AnnounceAddressDecodeError::PeerId(error.to_string())
            })?;
        let Some(payload) = payload.strip_prefix('.') else {
            return Self::decode_single_candidate(peer_id, payload);
        };
        let shape_char = payload
            .chars()
            .last()
            .ok_or(AnnounceAddressDecodeError::BadLength)?;
        let shape = Shape::from_hex(shape_char)?;
        let body_bytes = shape.body_len();
        if payload.len() != 1 + base64_len_no_pad(body_bytes) {
            return Err(AnnounceAddressDecodeError::BadLength);
        }
        let body_b64 = &payload[..payload.len() - 1];
        let body = BASE64_STANDARD_NO_PAD.decode(body_b64)?;
        if body.len() != body_bytes {
            return Err(AnnounceAddressDecodeError::BadLength);
        }

        let mut cursor = Cursor::new(&body);
        let mut connection_candidates = Vec::with_capacity(shape.candidate_count());
        if let Some(variant) = shape.v4 {
            let ip = Ipv4Addr::from(cursor.take_array::<4>()?);
            connection_candidates.push(match variant {
                Variant::NoNat => PeerConnectionDetails::NoNat(SocketAddr::V4(SocketAddrV4::new(
                    ip,
                    cursor.take_u16()?,
                ))),
                Variant::Asymmetric => PeerConnectionDetails::Asymmetric(SocketAddr::V4(
                    SocketAddrV4::new(ip, cursor.take_u16()?),
                )),
                Variant::Symmetric => PeerConnectionDetails::Symmetric(IpAddr::V4(ip)),
            });
        }
        if let Some(variant) = shape.v6 {
            let ip = Ipv6Addr::from(cursor.take_array::<16>()?);
            connection_candidates.push(match variant {
                Variant::NoNat => {
                    let port = cursor.take_u16()?;
                    let scope_id = cursor.take_u32()?;
                    PeerConnectionDetails::NoNat(SocketAddr::V6(SocketAddrV6::new(
                        ip, port, 0, scope_id,
                    )))
                }
                Variant::Asymmetric => {
                    let port = cursor.take_u16()?;
                    let scope_id = cursor.take_u32()?;
                    PeerConnectionDetails::Asymmetric(SocketAddr::V6(SocketAddrV6::new(
                        ip, port, 0, scope_id,
                    )))
                }
                Variant::Symmetric => PeerConnectionDetails::Symmetric(IpAddr::V6(ip)),
            });
        }

        Ok(AnnounceAddress {
            peer_id,
            connection_candidates,
        })
    }

    // Single unscoped candidates retain main's port-first encoding.
    fn decode_single_candidate(
        peer_id: PeerId,
        payload: &str,
    ) -> Result<Self, AnnounceAddressDecodeError> {
        let (body, marker) = payload.split_at(payload.len() - 1);
        let (ipv6, variant) = match marker.as_bytes()[0] {
            b'0' => (false, Variant::NoNat),
            b'1' => (false, Variant::Symmetric),
            b'2' => (false, Variant::Asymmetric),
            b'3' => (true, Variant::NoNat),
            b'4' => (true, Variant::Symmetric),
            b'5' => (true, Variant::Asymmetric),
            _ => return Err(AnnounceAddressDecodeError::UnrecognizedShape),
        };
        let length = if ipv6 { 16 } else { 4 } + if variant == Variant::Symmetric { 0 } else { 2 };
        if body.len() != base64_len_no_pad(length) {
            return Err(AnnounceAddressDecodeError::BadLength);
        }
        let bytes = BASE64_STANDARD_NO_PAD.decode(body)?;
        let mut cursor = Cursor::new(&bytes);
        let port = if variant == Variant::Symmetric {
            0
        } else {
            cursor.take_u16()?
        };
        let ip = if ipv6 {
            IpAddr::V6(Ipv6Addr::from(cursor.take_array::<16>()?))
        } else {
            IpAddr::V4(Ipv4Addr::from(cursor.take_array::<4>()?))
        };
        let candidate = match variant {
            Variant::NoNat => PeerConnectionDetails::NoNat(SocketAddr::new(ip, port)),
            Variant::Asymmetric => PeerConnectionDetails::Asymmetric(SocketAddr::new(ip, port)),
            Variant::Symmetric => PeerConnectionDetails::Symmetric(ip),
        };
        Ok(Self::from_candidates(peer_id, vec![candidate]))
    }
}

impl std::fmt::Display for AnnounceAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut body = Vec::new();
        if let [candidate] = self.connection_candidates() {
            if !matches!(
                candidate,
                PeerConnectionDetails::NoNat(SocketAddr::V6(addr))
                    | PeerConnectionDetails::Asymmetric(SocketAddr::V6(addr))
                    if addr.scope_id() != 0
            ) {
                let mut marker = match candidate {
                    PeerConnectionDetails::NoNat(_) => 0,
                    PeerConnectionDetails::Symmetric(_) => 1,
                    PeerConnectionDetails::Asymmetric(_) => 2,
                };
                if let Some(port) = candidate.port() {
                    body.extend_from_slice(&port.to_be_bytes());
                }
                match candidate.ip() {
                    IpAddr::V4(ip) => body.extend_from_slice(&ip.octets()),
                    IpAddr::V6(ip) => {
                        marker += 3;
                        body.extend_from_slice(&ip.octets());
                    }
                }
                let base64 = BASE64_STANDARD_NO_PAD.encode(body);
                return write!(f, "v2:{}{base64}{marker}", self.peer_id);
            }
        }

        let mut shape = Shape { v4: None, v6: None };

        if let Some(v4) = self.get_ipv4_candidate() {
            match v4 {
                PeerConnectionDetails::NoNat(SocketAddr::V4(sa)) => {
                    shape.v4 = Some(Variant::NoNat);
                    body.extend_from_slice(&sa.ip().octets());
                    body.extend_from_slice(&sa.port().to_be_bytes());
                }
                PeerConnectionDetails::Asymmetric(SocketAddr::V4(sa)) => {
                    shape.v4 = Some(Variant::Asymmetric);
                    body.extend_from_slice(&sa.ip().octets());
                    body.extend_from_slice(&sa.port().to_be_bytes());
                }
                PeerConnectionDetails::Symmetric(IpAddr::V4(ip)) => {
                    shape.v4 = Some(Variant::Symmetric);
                    body.extend_from_slice(&ip.octets());
                }
                _ => {}
            }
        }

        if let Some(v6) = self.get_ipv6_candidate() {
            match v6 {
                PeerConnectionDetails::NoNat(SocketAddr::V6(sa)) => {
                    shape.v6 = Some(Variant::NoNat);
                    body.extend_from_slice(&sa.ip().octets());
                    body.extend_from_slice(&sa.port().to_be_bytes());
                    body.extend_from_slice(&sa.scope_id().to_be_bytes());
                }
                PeerConnectionDetails::Asymmetric(SocketAddr::V6(sa)) => {
                    shape.v6 = Some(Variant::Asymmetric);
                    body.extend_from_slice(&sa.ip().octets());
                    body.extend_from_slice(&sa.port().to_be_bytes());
                    body.extend_from_slice(&sa.scope_id().to_be_bytes());
                }
                PeerConnectionDetails::Symmetric(IpAddr::V6(ip)) => {
                    shape.v6 = Some(Variant::Symmetric);
                    body.extend_from_slice(&ip.octets());
                }
                _ => {}
            }
        }

        let base64 = BASE64_STANDARD_NO_PAD.encode(&body);
        write!(f, "v2:{}.{base64}{:x}", self.peer_id, shape.to_nibble())
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Variant {
    NoNat = 1,
    Asymmetric = 2,
    Symmetric = 3,
}

impl Variant {
    fn from_bits(bits: u8) -> Option<Self> {
        match bits & 0x3 {
            1 => Some(Variant::NoNat),
            2 => Some(Variant::Asymmetric),
            3 => Some(Variant::Symmetric),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct Shape {
    v4: Option<Variant>,
    v6: Option<Variant>,
}

impl Shape {
    fn from_hex(c: char) -> Result<Self, AnnounceAddressDecodeError> {
        let nibble = c
            .to_digit(16)
            .ok_or(AnnounceAddressDecodeError::UnrecognizedShape)? as u8;
        let v4 = Variant::from_bits(nibble);
        let v6 = Variant::from_bits(nibble >> 2);
        if v4.is_none() && v6.is_none() {
            return Err(AnnounceAddressDecodeError::UnrecognizedShape);
        }
        Ok(Shape { v4, v6 })
    }

    fn to_nibble(self) -> u8 {
        let v4 = self.v4.map(|v| v as u8).unwrap_or(0);
        let v6 = self.v6.map(|v| v as u8).unwrap_or(0);
        (v6 << 2) | v4
    }

    fn candidate_count(self) -> usize {
        self.v4.is_some() as usize + self.v6.is_some() as usize
    }

    fn body_len(self) -> usize {
        // v4 body: 4-byte IP, plus a 2-byte port for the variants that carry one.
        let v4 = match self.v4 {
            None => 0,
            Some(Variant::Symmetric) => 4,
            Some(Variant::NoNat | Variant::Asymmetric) => 4 + 2,
        };
        // v6 body: 16-byte IP; NoNat/Asymmetric additionally carry a 2-byte port
        // and a 4-byte scope_id (Symmetric v6 is just an IpAddr, no scope).
        let v6 = match self.v6 {
            None => 0,
            Some(Variant::Symmetric) => 16,
            Some(Variant::NoNat | Variant::Asymmetric) => 16 + 2 + 4,
        };
        v4 + v6
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], AnnounceAddressDecodeError> {
        if self.pos + N > self.buf.len() {
            return Err(AnnounceAddressDecodeError::BadLength);
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }
    fn take_u16(&mut self) -> Result<u16, AnnounceAddressDecodeError> {
        Ok(u16::from_be_bytes(self.take_array::<2>()?))
    }
    fn take_u32(&mut self) -> Result<u32, AnnounceAddressDecodeError> {
        Ok(u32::from_be_bytes(self.take_array::<4>()?))
    }
}

/// Chars produced by [`BASE64_STANDARD_NO_PAD`] for `n` input bytes
fn base64_len_no_pad(n: usize) -> usize {
    (n * 4).div_ceil(3)
}

#[derive(Error, Serialize, Deserialize, PartialEq, Debug, Clone)]
pub enum AnnounceAddressDecodeError {
    #[error("Expected a v2 announce address")]
    UnsupportedVersion,
    #[error("Bad length")]
    BadLength,
    #[error("Unrecognized shape marker")]
    UnrecognizedShape,
    #[error("Bad base64")]
    Base64(String),
    #[error("Invalid peer ID: {0}")]
    PeerId(String),
}

impl From<base64::DecodeError> for AnnounceAddressDecodeError {
    fn from(error: base64::DecodeError) -> AnnounceAddressDecodeError {
        AnnounceAddressDecodeError::Base64(error.to_string())
    }
}

#[repr(u8)]
#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Hash)]
pub enum PeerConnectionDetails {
    NoNat(SocketAddr) = 1,
    Asymmetric(SocketAddr) = 2,
    Symmetric(IpAddr) = 3,
}

impl PeerConnectionDetails {
    /// Gets the IP address
    pub fn ip(&self) -> IpAddr {
        match self {
            PeerConnectionDetails::NoNat(addr) => addr.ip(),
            PeerConnectionDetails::Asymmetric(addr) => addr.ip(),
            PeerConnectionDetails::Symmetric(ip) => *ip,
        }
    }

    pub fn port(&self) -> Option<u16> {
        match self {
            PeerConnectionDetails::NoNat(addr) => Some(addr.port()),
            PeerConnectionDetails::Asymmetric(addr) => Some(addr.port()),
            PeerConnectionDetails::Symmetric(_) => None,
        }
    }

    pub fn is_ipv4(&self) -> bool {
        self.ip().is_ipv4()
    }

    pub fn is_ipv6(&self) -> bool {
        self.ip().is_ipv6()
    }
}

impl std::fmt::Display for PeerConnectionDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let nat_type = match self {
            PeerConnectionDetails::NoNat(_) => "No NAT",
            PeerConnectionDetails::Asymmetric(_) => "Asymmetric NAT",
            PeerConnectionDetails::Symmetric(_) => "Symmetric NAT",
        };
        let ip = self.ip().to_string();
        let port = self.port();
        let ip_port = match port {
            Some(port) => format!("{ip}:{port}"),
            None => ip.clone(),
        };

        write!(f, "{} {}", ip_port, nat_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Convert to and from string representation
    fn roundtrip(a: AnnounceAddress) {
        let s = a.to_string();
        let b = AnnounceAddress::from_string(s.clone())
            .unwrap_or_else(|e| panic!("decode failed for {s:?}: {e}"));
        assert_eq!(a, b, "roundtrip mismatch for {s:?}");
    }

    fn test_key() -> PeerId {
        PeerId::new(std::array::from_fn(|i| i as u8))
    }

    fn addr(candidates: Vec<PeerConnectionDetails>) -> AnnounceAddress {
        AnnounceAddress::from_candidates(test_key(), candidates)
    }

    #[test]
    fn roundtrip_v4_only() {
        for a in [
            addr(vec![PeerConnectionDetails::NoNat(
                "127.0.0.1:3000".parse().unwrap(),
            )]),
            addr(vec![PeerConnectionDetails::Symmetric(
                "8.8.8.8".parse().unwrap(),
            )]),
            addr(vec![PeerConnectionDetails::Asymmetric(
                "8.8.8.8:2000".parse().unwrap(),
            )]),
        ] {
            roundtrip(a);
        }
    }

    #[test]
    fn roundtrip_v6_only() {
        for a in [
            addr(vec![PeerConnectionDetails::NoNat(
                "[2001:db8:85a3::8a2e:370:7334]:443".parse().unwrap(),
            )]),
            addr(vec![PeerConnectionDetails::Symmetric(
                "2001:db8:85a3::8a2e:370:7334".parse().unwrap(),
            )]),
            addr(vec![PeerConnectionDetails::Asymmetric(
                "[2001:db8:85a3::8a2e:370:7334]:443".parse().unwrap(),
            )]),
        ] {
            roundtrip(a);
        }
    }

    #[test]
    fn roundtrip_v4_plus_v6() {
        roundtrip(AnnounceAddress::new(
            test_key(),
            PeerConnectionDetails::NoNat("192.168.1.5:1234".parse().unwrap()),
            Some(PeerConnectionDetails::NoNat(
                "[2001:db8:85a3::8a2e:370:7334]:443".parse().unwrap(),
            )),
        ));
        roundtrip(AnnounceAddress::new(
            test_key(),
            PeerConnectionDetails::Asymmetric("1.2.3.4:9999".parse().unwrap()),
            Some(PeerConnectionDetails::Symmetric(
                "2001:db8::1".parse().unwrap(),
            )),
        ));
    }

    #[test]
    fn roundtrip_preserves_v6_scope_id() {
        let sa = SocketAddrV6::new("fe80::1".parse().unwrap(), 1234, 0, 7);
        let a = addr(vec![PeerConnectionDetails::NoNat(SocketAddr::V6(sa))]);
        roundtrip(a);
    }

    #[test]
    fn empty_input_errors() {
        assert_eq!(
            AnnounceAddress::from_string(String::new()).unwrap_err(),
            AnnounceAddressDecodeError::BadLength,
        );
    }

    #[test]
    fn zero_shape_errors() {
        assert_eq!(
            AnnounceAddress::from_string(format!("v2:{}.0", test_key())).unwrap_err(),
            AnnounceAddressDecodeError::UnrecognizedShape,
        );
    }

    #[test]
    fn non_hex_shape_errors() {
        assert_eq!(
            AnnounceAddress::from_string(format!("v2:{}.abcz", test_key())).unwrap_err(),
            AnnounceAddressDecodeError::UnrecognizedShape,
        );
    }

    #[test]
    fn truncated_body_errors() {
        // shape=1 → v4 NoNat body = 6 bytes = 8 base64 chars, but we give 2.
        assert_eq!(
            AnnounceAddress::from_string(format!("v2:{}.XY1", test_key())).unwrap_err(),
            AnnounceAddressDecodeError::BadLength,
        );
    }

    #[test]
    fn malformed_and_legacy_codes_are_rejected_without_panicking() {
        let id = PeerId::new([7; 32]);
        let valid = AnnounceAddress::new(
            id,
            PeerConnectionDetails::NoNat("127.0.0.1:3000".parse().unwrap()),
            None,
        )
        .to_string();
        for invalid in [
            String::new(),
            valid.strip_prefix("v2:").unwrap().to_string(),
            "amberCloudYakEJLLAHEK2".to_string(),
            format!("{}{}", &valid[..valid.len() - 1], "9"),
            format!("+{}", &valid[1..]),
            valid[..valid.len() - 1].to_string(),
            format!("{valid}x"),
        ] {
            assert!(AnnounceAddress::from_string(invalid).is_err());
        }
    }
}
