//! Bounded HTTP/1.1 and WebSocket frame parsing primitives (#36: zero-copy `SmallVec` header
//! views and 8-byte `u64` word-wide WebSocket unmasking).
use smallvec::SmallVec;
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_headers: usize,
    pub max_header_bytes: usize,
    pub max_body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_headers: 1024,
            max_header_bytes: 256 * 1024,
            max_body: 64 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Invalid,
    TooLarge,
    Unsupported,
    Smuggling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub version: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Zero-copy borrowed HTTP/1.1 header span (`name` and trimmed `value` borrow directly from `input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderView<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

/// Zero-copy HTTP/1.1 request view (#36): stores up to 16 headers inline in `SmallVec` with
/// 0 per-header `String`/`BTreeMap` heap allocations, borrowing unchunked body directly from `input`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestView<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub version: &'a str,
    pub headers: SmallVec<[HeaderView<'a>; 16]>,
    pub body: Cow<'a, [u8]>,
}

impl<'a> RequestView<'a> {
    #[inline]
    pub fn header(&self, lower_name: &str) -> Option<&'a str> {
        self.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(lower_name))
            .map(|h| h.value)
    }

    pub fn into_owned(self) -> Request {
        let mut headers = BTreeMap::new();
        for h in self.headers {
            headers.insert(h.name.to_ascii_lowercase(), h.value.to_owned());
        }
        Request {
            method: self.method.to_owned(),
            target: self.target.to_owned(),
            version: self.version.to_owned(),
            headers,
            body: self.body.into_owned(),
        }
    }
}

#[inline(always)]
fn token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_|~".contains(&b) || b == 0x60
}

#[inline]
fn find_crlf(haystack: &[u8]) -> Option<usize> {
    let len = haystack.len();
    if len < 2 {
        return None;
    }
    let mut i = 0usize;
    while i + 1 < len {
        if haystack[i] == b'\r' && haystack[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_double_crlf(haystack: &[u8], max_scan: usize) -> Option<usize> {
    let limit = haystack.len().min(max_scan);
    if limit < 4 {
        return None;
    }
    let mut i = 0usize;
    while i + 3 < limit {
        if haystack[i + 3] == b'\n'
            && haystack[i] == b'\r'
            && haystack[i + 1] == b'\n'
            && haystack[i + 2] == b'\r'
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline(always)]
fn hash_ascii_lower(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= (b.to_ascii_lowercase()) as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Zero-copy HTTP/1.1 parser (#36): validates request line, header syntax, duplicate-header
/// smuggling, and framing without allocating `BTreeMap` or `String` per header.
pub fn parse_http1_view<'a>(
    input: &'a [u8],
    limits: &Limits,
) -> Result<Option<(RequestView<'a>, usize)>, Error> {
    let scan_cap = limits.max_header_bytes.saturating_add(4);
    let end = match find_double_crlf(input, scan_cap) {
        Some(offset) => offset + 4,
        None => {
            if input.len() > limits.max_header_bytes {
                return Err(Error::TooLarge);
            }
            return Ok(None);
        }
    };
    if end > limits.max_header_bytes {
        return Err(Error::TooLarge);
    }
    let header_bytes = &input[..end - 4];
    if header_bytes.contains(&0) {
        return Err(Error::Invalid);
    }
    let text = std::str::from_utf8(header_bytes).map_err(|_| Error::Invalid)?;
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or(Error::Invalid)?;
    let (method, rest) = first.split_once(' ').ok_or(Error::Invalid)?;
    let (target, version) = rest.split_once(' ').ok_or(Error::Invalid)?;
    if version.contains(' ') {
        return Err(Error::Invalid);
    }
    if method.is_empty()
        || !method.bytes().all(token)
        || target.is_empty()
        || target.bytes().any(|b| b <= 32 || b == 127)
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
    {
        return Err(Error::Invalid);
    }

    let mut headers: SmallVec<[HeaderView<'a>; 16]> = SmallVec::new();
    let mut name_hashes: SmallVec<[u64; 16]> = SmallVec::new();
    let mut has_host = false;
    let mut content_length: Option<&'a str> = None;
    let mut transfer_encoding: Option<&'a str> = None;

    for line in lines {
        if headers.len() >= limits.max_headers {
            return Err(Error::TooLarge);
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(Error::Smuggling);
        }
        let (name, value) = line.split_once(':').ok_or(Error::Invalid)?;
        if name.is_empty() || !name.bytes().all(token) {
            return Err(Error::Invalid);
        }
        let value = value.trim_matches(|c| c == ' ' || c == '\t');
        if value.bytes().any(|b| b == 0 || b == 13 || b == 10 || b == 127) {
            return Err(Error::Invalid);
        }
        let h = hash_ascii_lower(name);
        for (idx, &prev_h) in name_hashes.iter().enumerate() {
            if prev_h == h && headers[idx].name.eq_ignore_ascii_case(name) {
                return Err(Error::Smuggling);
            }
        }
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_encoding = Some(value);
        }
        name_hashes.push(h);
        headers.push(HeaderView { name, value });
    }

    if version == "HTTP/1.1" && !has_host {
        return Err(Error::Invalid);
    }
    if content_length.is_some() && transfer_encoding.is_some() {
        return Err(Error::Smuggling);
    }

    let (body, consumed) = if let Some(encoding) = transfer_encoding {
        if !encoding.eq_ignore_ascii_case("chunked") {
            return Err(Error::Unsupported);
        }
        match chunks(&input[end..], limits.max_body)? {
            Some((data, count)) => (Cow::Owned(data), end + count),
            None => return Ok(None),
        }
    } else if let Some(length) = content_length {
        if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Smuggling);
        }
        let n = length.parse::<usize>().map_err(|_| Error::TooLarge)?;
        if n > limits.max_body {
            return Err(Error::TooLarge);
        }
        let finish = end.checked_add(n).ok_or(Error::TooLarge)?;
        if input.len() < finish {
            return Ok(None);
        }
        (Cow::Borrowed(&input[end..finish]), finish)
    } else {
        (Cow::Borrowed(&[][..]), end)
    };

    Ok(Some((
        RequestView {
            method,
            target,
            version,
            headers,
            body,
        },
        consumed,
    )))
}

pub fn parse_http1(input: &[u8], limits: &Limits) -> Result<Option<(Request, usize)>, Error> {
    Ok(parse_http1_view(input, limits)?.map(|(view, consumed)| (view.into_owned(), consumed)))
}

fn chunks(input: &[u8], limit: usize) -> Result<Option<(Vec<u8>, usize)>, Error> {
    let mut pos = 0;
    let mut spans: SmallVec<[(usize, usize); 8]> = SmallVec::new();
    let mut total_len = 0usize;
    loop {
        let Some(line_end) = find_crlf(&input[pos..]) else {
            return Ok(None);
        };
        if line_end > 64 {
            return Err(Error::TooLarge);
        }
        let raw = &input[pos..pos + line_end];
        if raw.is_empty() || raw.iter().any(|b| !b.is_ascii_hexdigit()) {
            return Err(Error::Unsupported);
        }
        let count = usize::from_str_radix(
            std::str::from_utf8(raw).map_err(|_| Error::Invalid)?,
            16,
        )
        .map_err(|_| Error::TooLarge)?;
        pos = pos.checked_add(line_end + 2).ok_or(Error::TooLarge)?;
        if count == 0 {
            if input.len() < pos + 2 {
                return Ok(None);
            }
            if &input[pos..pos + 2] != b"\r\n" {
                return Err(Error::Unsupported);
            }
            let mut body = Vec::with_capacity(total_len);
            for (s, e) in spans {
                body.extend_from_slice(&input[s..e]);
            }
            return Ok(Some((body, pos + 2)));
        }
        total_len = total_len
            .checked_add(count)
            .filter(|&n| n <= limit)
            .ok_or(Error::TooLarge)?;
        let end = pos.checked_add(count + 2).ok_or(Error::TooLarge)?;
        if input.len() < end {
            return Ok(None);
        }
        if &input[pos + count..end] != b"\r\n" {
            return Err(Error::Invalid);
        }
        spans.push((pos, pos + count));
        pos = end;
    }
}

/// 8-byte `u64` word-wide WebSocket payload XOR unmasking (#36).
#[inline]
pub fn unmask_ws_payload_in_place(payload: &mut [u8], mask: [u8; 4]) {
    let mask64 = u64::from_ne_bytes([
        mask[0], mask[1], mask[2], mask[3], mask[0], mask[1], mask[2], mask[3],
    ]);
    let mut chunks = payload.chunks_exact_mut(8);
    for chunk in &mut chunks {
        let word = u64::from_ne_bytes(chunk.try_into().unwrap()) ^ mask64;
        chunk.copy_from_slice(&word.to_ne_bytes());
    }
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= mask[i & 3];
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsOpcode {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrame {
    pub fin: bool,
    pub opcode: WsOpcode,
    pub payload: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WsFrameView<'a> {
    pub fin: bool,
    pub opcode: WsOpcode,
    pub payload: &'a [u8],
}

fn parse_ws_header(
    input: &[u8],
    expect_mask: bool,
    max_payload: usize,
) -> Result<Option<(bool, WsOpcode, bool, [u8; 4], usize, usize)>, Error> {
    if input.len() < 2 {
        return Ok(None);
    }
    let fin = input[0] & 0x80 != 0;
    if input[0] & 0x70 != 0 {
        return Err(Error::Unsupported);
    }
    let opcode = match input[0] & 0x0f {
        0 => WsOpcode::Continuation,
        1 => WsOpcode::Text,
        2 => WsOpcode::Binary,
        8 => WsOpcode::Close,
        9 => WsOpcode::Ping,
        10 => WsOpcode::Pong,
        _ => return Err(Error::Unsupported),
    };
    let masked = input[1] & 0x80 != 0;
    if masked != expect_mask {
        return Err(Error::Invalid);
    }
    let mut pos = 2;
    let mut len = (input[1] & 0x7f) as u64;
    if len == 126 {
        if input.len() < 4 {
            return Ok(None);
        }
        len = u16::from_be_bytes([input[2], input[3]]) as u64;
        pos = 4;
        if len < 126 {
            return Err(Error::Invalid);
        }
    } else if len == 127 {
        if input.len() < 10 {
            return Ok(None);
        }
        len = u64::from_be_bytes(input[2..10].try_into().map_err(|_| Error::Invalid)?);
        pos = 10;
        if len < 65536 || len & (1 << 63) != 0 {
            return Err(Error::Invalid);
        }
    }
    if matches!(opcode, WsOpcode::Close | WsOpcode::Ping | WsOpcode::Pong) && (!fin || len > 125) {
        return Err(Error::Invalid);
    }
    if len > max_payload as u64 {
        return Err(Error::TooLarge);
    }
    let mask = if masked {
        if input.len() < pos + 4 {
            return Ok(None);
        }
        let bytes: [u8; 4] = input[pos..pos + 4].try_into().map_err(|_| Error::Invalid)?;
        pos += 4;
        bytes
    } else {
        [0; 4]
    };
    let len = usize::try_from(len).map_err(|_| Error::TooLarge)?;
    let end = pos.checked_add(len).ok_or(Error::TooLarge)?;
    if input.len() < end {
        return Ok(None);
    }
    Ok(Some((fin, opcode, masked, mask, pos, end)))
}

/// Zero-copy in-place WebSocket frame parser & 8B word-wide unmasker (#36).
pub fn parse_ws_frame_in_place<'a>(
    input: &'a mut [u8],
    expect_mask: bool,
    max_payload: usize,
) -> Result<Option<(WsFrameView<'a>, usize)>, Error> {
    let Some((fin, opcode, masked, mask, pos, end)) =
        parse_ws_header(input, expect_mask, max_payload)?
    else {
        return Ok(None);
    };
    let payload = &mut input[pos..end];
    if masked {
        unmask_ws_payload_in_place(payload, mask);
    }
    if opcode == WsOpcode::Text && fin && std::str::from_utf8(payload).is_err() {
        return Err(Error::Invalid);
    }
    if opcode == WsOpcode::Close && payload.len() == 1 {
        return Err(Error::Invalid);
    }
    Ok(Some((
        WsFrameView {
            fin,
            opcode,
            payload,
        },
        end,
    )))
}

pub fn parse_ws_frame(
    input: &[u8],
    expect_mask: bool,
    max_payload: usize,
) -> Result<Option<(WsFrame, usize)>, Error> {
    let Some((fin, opcode, masked, mask, pos, end)) =
        parse_ws_header(input, expect_mask, max_payload)?
    else {
        return Ok(None);
    };
    let mut payload = input[pos..end].to_vec();
    if masked {
        unmask_ws_payload_in_place(&mut payload, mask);
    }
    if opcode == WsOpcode::Text && fin && std::str::from_utf8(&payload).is_err() {
        return Err(Error::Invalid);
    }
    if opcode == WsOpcode::Close && payload.len() == 1 {
        return Err(Error::Invalid);
    }
    Ok(Some((WsFrame { fin, opcode, payload }, end)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn http_header_smuggling_rejected() {
        let valid = b"GET / HTTP/1.1\r\nHost: localhost\r\nX-Tag: v1\r\n\r\n";
        let (view, _) = parse_http1_view(valid, &Limits::default()).unwrap().unwrap();
        assert_eq!(view.method, "GET");
        assert_eq!(view.header("host"), Some("localhost"));
        assert_eq!(view.header("x-tag"), Some("v1"));
        assert_eq!(
            parse_http1(valid, &Limits::default()).unwrap().unwrap().0.method,
            "GET"
        );
        let invalid =
            b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(parse_http1(invalid, &Limits::default()), Err(Error::Smuggling));
    }
    #[test]
    fn ws_masked_text_and_word_wide_unmask() {
        let bytes = [0x81, 0x82, 1, 2, 3, 4, 0x48 ^ 1, 0x69 ^ 2];
        let (frame, read) = parse_ws_frame(&bytes, true, 128).unwrap().unwrap();
        assert_eq!(frame.payload, b"Hi");
        assert_eq!(read, bytes.len());

        // Test 29-byte multi-word payload unmasking (3 x 8B + 5B tail)
        let plain = b"0123456789abcdef_cel_ws_frame";
        let mask = [0x5A, 0xA5, 0xC3, 0x3C];
        let mut wire = vec![0x81, 0x80 | (plain.len() as u8)];
        wire.extend_from_slice(&mask);
        for (i, &b) in plain.iter().enumerate() {
            wire.push(b ^ mask[i % 4]);
        }
        let (f2, r2) = parse_ws_frame(&wire, true, 128).unwrap().unwrap();
        assert_eq!(f2.payload, plain);
        assert_eq!(r2, wire.len());
        let (fv, rv) = parse_ws_frame_in_place(&mut wire, true, 128).unwrap().unwrap();
        assert_eq!(fv.payload, plain);
        assert_eq!(rv, 2 + 4 + plain.len());
    }
}
