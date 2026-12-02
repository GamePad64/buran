//! Magnet-style connectome link codec.
//!
//! The format follows the general magnet-URI convention: the scheme names the
//! app (`buran://hub`), a small set of keys is shared across the connectome
//! (`i`, `v4`, `v6`, `dn`, `v`), and any other key is app-owned and preserved
//! verbatim in [`HubLink::extra`]. Shared key order on encode is fixed;
//! extra keys keep their original order after the shared keys.

use std::fmt;

/// Errors produced when parsing a connectome hub link.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The URI scheme is not `buran`.
    #[error("wrong scheme: expected `buran://`, got {0:?}")]
    WrongScheme(String),
    /// The URI has no query component at all.
    #[error("missing query string")]
    MissingQuery,
    /// The `i` parameter is absent, not 68 hex chars, or contains a non-hex char.
    #[error("invalid `i` parameter: must be 68 lowercase hex chars")]
    InvalidCryptoId,
    /// The `v` parameter is absent or not equal to `1`.
    #[error("unsupported protocol version: expected `v=1`")]
    UnsupportedVersion,
}

/// A `buran://hub?...` connectome link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubLink {
    /// 34-byte X25519-style public key, hex-encoded in the link as `i`.
    pub crypto_id: [u8; 34],
    /// Human-readable hub name (`dn`); empty when the link omits it.
    pub name: String,
    /// IPv4 endpoint as `host:port` (`v4`).
    pub v4: Option<String>,
    /// IPv6 endpoint as `[host]:port` (`v6`).
    pub v6: Option<String>,
    /// Protocol version (`v`); only `1` is defined.
    pub protocol_version: u8,
    /// Unknown keys in order of appearance; values are percent-decoded.
    pub extra: Vec<(String, String)>,
}

impl HubLink {
    /// Serialize the link. Shared keys come first in canonical order
    /// (`i`, `v4`, `v6`, `dn`, `v`), then preserved extra keys.
    pub fn encode(&self) -> String {
        let mut url = format!("buran://hub?i={}", hex(&self.crypto_id));
        if let Some(v4) = &self.v4 {
            url.push_str("&v4=");
            url.push_str(v4);
        }
        if let Some(v6) = &self.v6 {
            url.push_str("&v6=");
            url.push_str(v6);
        }
        if !self.name.is_empty() {
            url.push_str("&dn=");
            url.push_str(&percent_encode(self.name.as_bytes()));
        }
        url.push_str("&v=1");
        for (k, v) in &self.extra {
            url.push('&');
            url.push_str(k);
            url.push('=');
            url.push_str(&percent_encode(v.as_bytes()));
        }
        url
    }

    /// Parse a link. Strict on scheme, `i` (exact 34-byte lowercase hex) and
    /// `v` (must be `1`); tolerant elsewhere. A missing `dn` yields an empty
    /// name.
    pub fn parse(s: &str) -> Result<HubLink, LinkError> {
        let (scheme, rest) = s.split_once("://").ok_or(LinkError::MissingQuery)?;
        // Compare case-insensitively on the scheme (URI schemes are
        // case-insensitive per RFC 3986); everything downstream is strict.
        if !scheme.eq_ignore_ascii_case("buran") {
            return Err(LinkError::WrongScheme(scheme.to_owned()));
        }
        let path_query = rest.strip_prefix("hub").unwrap_or(rest);
        let query = path_query
            .split_once('?')
            .map(|(_, q)| q)
            // A bare trailing `?` is as useless as no query at all.
            .filter(|q| !q.is_empty())
            .ok_or(LinkError::MissingQuery)?;

        let mut crypto_id_hex: Option<&str> = None;
        let mut name: Option<String> = None;
        let mut v4: Option<String> = None;
        let mut v6: Option<String> = None;
        let mut version: Option<&str> = None;
        let mut extra = Vec::new();

        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k {
                "i" => crypto_id_hex = Some(v),
                "dn" => name = Some(percent_decode(v)),
                "v4" => v4 = Some(v.to_owned()),
                "v6" => v6 = Some(v.to_owned()),
                "v" => version = Some(v),
                // Unknown keys are app-owned: preserved in order, decoded.
                _ => extra.push((k.to_owned(), percent_decode(v))),
            }
        }

        let crypto_id_hex = crypto_id_hex.ok_or(LinkError::InvalidCryptoId)?;
        let crypto_id = decode_crypto_id(crypto_id_hex)?;
        let protocol_version = version
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|&v| v == 1)
            .ok_or(LinkError::UnsupportedVersion)?;

        Ok(HubLink {
            crypto_id,
            name: name.unwrap_or_default(),
            v4,
            v6,
            protocol_version,
            extra,
        })
    }
}

impl fmt::Display for HubLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode())
    }
}

/// Decode exactly 68 lowercase hex chars into a 34-byte key.
fn decode_crypto_id(s: &str) -> Result<[u8; 34], LinkError> {
    let bytes = s.as_bytes();
    if bytes.len() != 68 {
        return Err(LinkError::InvalidCryptoId);
    }
    let mut out = [0u8; 34];
    // `as_chunks` returns the complete pairs plus the odd-length remainder;
    // the length check above already guarantees the remainder is empty.
    let (pairs, _rem) = bytes.as_chunks::<2>();
    debug_assert!(_rem.is_empty());
    for (i, chunk) in pairs.iter().enumerate() {
        let hi = hex_val(chunk[0]).ok_or(LinkError::InvalidCryptoId)?;
        let lo = hex_val(chunk[1]).ok_or(LinkError::InvalidCryptoId)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

/// Lowercase-only hex digit value (uppercase is rejected: the canonical form
/// is lowercase, and accepting both would let visually distinct links collide).
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Case-insensitive hex digit, for percent escapes only.
fn hex_ci(b: u8) -> Option<u8> {
    hex_val(b.to_ascii_lowercase())
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// RFC 3986 unreserved characters, left as-is by percent-encoding.
fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// Minimal percent-encoder: every byte outside the RFC 3986 unreserved set
/// becomes `%XX` (uppercase hex, matching common implementations).
fn percent_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input {
        if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Minimal percent-decoder. A bare `%` or truncated escape is kept literally
/// (tolerant parsing: never a hard failure for app-provided text).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            // Percent escapes are case-insensitive (RFC 3986), unlike the
            // strict lowercase `i` key handled by `hex_val`.
            if let (Some(h), Some(l)) = (hex_ci(bytes[i + 1]), hex_ci(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> HubLink {
        HubLink {
            crypto_id: [0xAB; 34],
            name: "Test Hub".to_owned(),
            v4: Some("192.168.1.10:7777".to_owned()),
            v6: Some("[fe80::1]:7777".to_owned()),
            protocol_version: 1,
            extra: Vec::new(),
        }
    }

    #[test]
    fn encode_canonical_form() {
        assert_eq!(
            sample().encode(),
            "buran://hub?i=abababababababababababababababababababababababababababababababababab&\
             v4=192.168.1.10:7777&v6=[fe80::1]:7777&dn=Test%20Hub&v=1"
        );
    }

    #[test]
    fn percent_encode_unreserved_passthrough() {
        assert_eq!(percent_encode(b"A-z9._~"), "A-z9._~");
        assert_eq!(percent_encode("мир".as_bytes()), "%D0%BC%D0%B8%D1%80");
    }

    #[test]
    fn percent_decode_roundtrip() {
        assert_eq!(percent_decode("%D0%BC%D0%B8%D1%80"), "мир");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }
}
