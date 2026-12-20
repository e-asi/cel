//! Cross-node request correlation and W3C Trace Context (`traceparent` / `tracestate`).
//!
//! Zero external tracing/OTel dependencies: provides compact binary encoding for
//! `CELACT07` frame extensions, W3C `traceparent` parsing/formatting, and JSON
//! line field rendering for logger/observer/crash-dump output.

use crate::rpc::Error;

pub const MAX_TRACESTATE_BYTES: usize = 512;
pub const EXT_TAG_TRACE_CONTEXT: u8 = 0x01;

/// Correlation context propagated across Actor `call` / `cast` / `erpc` hops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestContext {
    pub req_id: u64,
    pub trace_id: [u8; 16],
    pub parent_span: u64,
    pub sampled: bool,
    pub tracestate: String,
}

impl RequestContext {
    /// Generate a fresh root request context with cryptographically random IDs.
    pub fn new_root(sampled: bool) -> Result<Self, Error> {
        let mut buf = [0u8; 32];
        getrandom::fill(&mut buf).map_err(|_| Error::Limit)?;
        let mut req_id = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        if req_id == 0 {
            req_id = 1;
        }
        let mut trace_id: [u8; 16] = buf[8..24].try_into().unwrap();
        if trace_id.iter().all(|&b| b == 0) {
            trace_id[15] = 1;
        }
        let mut parent_span = u64::from_le_bytes(buf[24..32].try_into().unwrap());
        if parent_span == 0 {
            parent_span = 1;
        }
        Ok(Self {
            req_id,
            trace_id,
            parent_span,
            sampled,
            tracestate: String::new(),
        })
    }

    /// Derive a child span preserving `req_id`, `trace_id`, `sampled`, and `tracestate`.
    pub fn child(&self) -> Result<Self, Error> {
        let mut buf = [0u8; 8];
        getrandom::fill(&mut buf).map_err(|_| Error::Limit)?;
        let mut span = u64::from_le_bytes(buf);
        if span == 0 {
            span = 1;
        }
        Ok(Self {
            req_id: self.req_id,
            trace_id: self.trace_id,
            parent_span: span,
            sampled: self.sampled,
            tracestate: self.tracestate.clone(),
        })
    }

    /// Attach a validated W3C `tracestate` header value.
    pub fn with_tracestate(mut self, state: impl Into<String>) -> Result<Self, Error> {
        let state = state.into();
        validate_tracestate(&state)?;
        self.tracestate = state;
        Ok(self)
    }

    /// Format as lowercase 32-character hex string.
    pub fn trace_id_hex(&self) -> String {
        encode_hex(&self.trace_id)
    }

    /// Format `parent_span` as lowercase 16-character hex string.
    pub fn span_id_hex(&self) -> String {
        encode_hex(&self.parent_span.to_be_bytes())
    }

    /// Format as a W3C `traceparent` header (`00-<trace_id>-<parent_span>-<flags>`).
    pub fn to_traceparent(&self) -> String {
        let flags = if self.sampled { "01" } else { "00" };
        format!("00-{}-{}-{}", self.trace_id_hex(), self.span_id_hex(), flags)
    }

    /// Parse a W3C `traceparent` header (`00-<32hex>-<16hex>-<2hex>`).
    pub fn parse_traceparent(header: &str) -> Result<Self, Error> {
        let trimmed = header.trim();
        let parts: Vec<&str> = trimmed.split('-').collect();
        if parts.len() != 4 {
            return Err(Error::Protocol);
        }
        if parts[0] != "00" {
            return Err(Error::Protocol);
        }
        if parts[1].len() != 32 || parts[2].len() != 16 || parts[3].len() != 2 {
            return Err(Error::Protocol);
        }
        let mut trace_id = [0u8; 16];
        decode_hex(parts[1], &mut trace_id)?;
        if trace_id.iter().all(|&b| b == 0) {
            return Err(Error::Protocol);
        }
        let mut span_bytes = [0u8; 8];
        decode_hex(parts[2], &mut span_bytes)?;
        let parent_span = u64::from_be_bytes(span_bytes);
        if parent_span == 0 {
            return Err(Error::Protocol);
        }
        let mut flag_byte = [0u8; 1];
        decode_hex(parts[3], &mut flag_byte)?;
        let sampled = (flag_byte[0] & 0x01) != 0;
        let req_id = u64::from_be_bytes(trace_id[8..16].try_into().unwrap()).max(1);
        Ok(Self {
            req_id,
            trace_id,
            parent_span,
            sampled,
            tracestate: String::new(),
        })
    }

    /// Encode into compact binary payload for `CELACT07` TLV extensions.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        validate_tracestate(&self.tracestate)?;
        let mut out = Vec::with_capacity(8 + 16 + 8 + 1 + 2 + self.tracestate.len());
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&self.trace_id);
        out.extend_from_slice(&self.parent_span.to_le_bytes());
        out.push(u8::from(self.sampled));
        out.extend_from_slice(&(self.tracestate.len() as u16).to_le_bytes());
        out.extend_from_slice(self.tracestate.as_bytes());
        Ok(out)
    }

    /// Decode from compact binary payload in `CELACT07` TLV extensions.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < 35 {
            return Err(Error::Protocol);
        }
        let req_id = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let trace_id: [u8; 16] = bytes[8..24].try_into().unwrap();
        let parent_span = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let flags = bytes[32];
        if flags > 1 {
            return Err(Error::Protocol);
        }
        let sampled = flags == 1;
        let state_len = u16::from_le_bytes(bytes[33..35].try_into().unwrap()) as usize;
        if state_len > MAX_TRACESTATE_BYTES || bytes.len() != 35 + state_len {
            return Err(Error::Protocol);
        }
        let tracestate = std::str::from_utf8(&bytes[35..])
            .map_err(|_| Error::Protocol)?
            .to_owned();
        validate_tracestate(&tracestate)?;
        if trace_id.iter().all(|&b| b == 0) || parent_span == 0 {
            return Err(Error::Protocol);
        }
        Ok(Self {
            req_id,
            trace_id,
            parent_span,
            sampled,
            tracestate,
        })
    }

    /// Render a single JSON line object for structured logging / observer / crash dumps.
    pub fn to_json_line(&self) -> String {
        let mut out = format!(
            "{{\"req_id\":{},\"trace_id\":\"{}\",\"parent_span\":\"{}\",\"sampled\":{},\"traceparent\":\"{}\"",
            self.req_id,
            self.trace_id_hex(),
            self.span_id_hex(),
            self.sampled,
            self.to_traceparent()
        );
        if !self.tracestate.is_empty() {
            out.push_str(",\"tracestate\":\"");
            for ch in self.tracestate.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    _ => out.push(ch),
                }
            }
            out.push('"');
        }
        out.push('}');
        out
    }
}

fn validate_tracestate(state: &str) -> Result<(), Error> {
    if state.len() > MAX_TRACESTATE_BYTES {
        return Err(Error::Limit);
    }
    if state.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(Error::Protocol);
    }
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(hex: &str, out: &mut [u8]) -> Result<(), Error> {
    let bytes = hex.as_bytes();
    if bytes.len() != out.len() * 2 {
        return Err(Error::Protocol);
    }
    for (slot, chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        *slot = (hi << 4) | lo;
    }
    Ok(())
}

fn hex_nibble(b: u8) -> Result<u8, Error> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Error::Protocol),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_roundtrip_preserves_sampled_and_rejects_malformed() {
        let root = RequestContext::new_root(true)
            .unwrap()
            .with_tracestate("cel=node-a,vendor=1")
            .unwrap();
        let header = root.to_traceparent();
        assert_eq!(header.len(), 55);
        assert!(header.starts_with("00-"));
        assert!(header.ends_with("-01"));

        let parsed = RequestContext::parse_traceparent(&header).unwrap();
        assert_eq!(parsed.trace_id, root.trace_id);
        assert_eq!(parsed.parent_span, root.parent_span);
        assert!(parsed.sampled);

        let unsampled = RequestContext::new_root(false).unwrap();
        let parsed_unsampled = RequestContext::parse_traceparent(&unsampled.to_traceparent()).unwrap();
        assert!(!parsed_unsampled.sampled);

        let child = root.child().unwrap();
        assert_eq!(child.trace_id, root.trace_id);
        assert_eq!(child.sampled, root.sampled);
        assert_eq!(child.tracestate, root.tracestate);

        let encoded = root.encode().unwrap();
        let decoded = RequestContext::decode(&encoded).unwrap();
        assert_eq!(decoded, root);

        let json = root.to_json_line();
        assert!(json.contains(&root.trace_id_hex()));
        assert!(json.contains("\"sampled\":true"));
        assert!(json.contains("\"tracestate\":\"cel=node-a,vendor=1\""));

        // Invalid version, all-zero trace_id, all-zero span_id, bad length
        assert!(RequestContext::parse_traceparent("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_err());
        assert!(RequestContext::parse_traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_err());
        assert!(RequestContext::parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01").is_err());
        assert!(RequestContext::parse_traceparent("malformed").is_err());
    }
}
