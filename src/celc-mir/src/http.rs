//! Bounded HTTP/1.1 message parsing and response serialization.
//!
//! Pure functions only: no I/O, no host handles, no incremental parser state.
//! Every limit is enforced on the input before any allocation proportional to
//! the message, and protocol ambiguities (folded headers, `Transfer-Encoding`,
//! conflicting `Content-Length`) are rejected instead of guessed.
use serde_json::{json, Map, Value as Json};
use std::result::Result;

type Failure = String;
use std::sync::OnceLock;

const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_HEADER_BYTES: usize = 256 * 1024;
const DEFAULT_MAX_HEADERS: usize = 1024;
const DEFAULT_MAX_CHUNKS: usize = 1_048_576;
const MAX_TARGET: usize = 64 * 1024;

fn env_limit(primary: &str, legacy: &str, default: usize) -> usize {
    std::env::var(primary)
        .or_else(|_| std::env::var(legacy))
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

pub fn max_http_header_bytes() -> usize {
    static VAL: OnceLock<usize> = OnceLock::new();
    *VAL.get_or_init(|| env_limit("CEL_HTTP_MAX_HEADER_BYTES", "UCELL_HTTP_MAX_HEADER_BYTES", DEFAULT_MAX_HEADER_BYTES))
}

pub fn max_http_headers() -> usize {
    static VAL: OnceLock<usize> = OnceLock::new();
    *VAL.get_or_init(|| env_limit("CEL_HTTP_MAX_HEADERS", "UCELL_HTTP_MAX_HEADERS", DEFAULT_MAX_HEADERS))
}

pub fn max_http_chunks() -> usize {
    static VAL: OnceLock<usize> = OnceLock::new();
    *VAL.get_or_init(|| env_limit("CEL_HTTP_MAX_CHUNKS", "UCELL_HTTP_MAX_CHUNKS", DEFAULT_MAX_CHUNKS))
}

fn split_head(bytes: &[u8]) -> Option<(&[u8], &[u8], usize)> {
    // Take the earliest terminator: preferring CRLF would swallow a message
    // that mixes bare-LF headers with a later CRLF block.
    let candidate = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| (at, 4))
        .into_iter()
        .chain(bytes.windows(2).position(|window| window == b"\n\n").map(|at| (at, 2)))
        .min_by_key(|(at, _)| *at)?;
    let (at, length) = candidate;
    Some((&bytes[..at], &bytes[at + length..], at + length))
}

fn lines(head: &[u8]) -> impl Iterator<Item = &[u8]> {
    head.split_inclusive(|byte| *byte == b'\n').map(|line| {
        match line.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => line,
        }
    })
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// A field value may not carry control bytes other than horizontal tab.
fn valid_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (byte >= 0x20 && byte != 0x7f))
}

fn header_block(head: &[u8]) -> Result<Map<String, Json>, Failure> {
    let mut headers = Map::new();
    let mut count = 0usize;
    for line in lines(head).skip(1) {
        if line.is_empty() {
            return Err("unexpected empty line in HTTP header block".into());
        }
        count += 1;
        if count > max_http_headers() {
            return Err(format!("HTTP message exceeds {} headers", max_http_headers()));
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            return Err("folded HTTP headers are not supported".into());
        }
        let colon = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or_else(|| "HTTP header line needs ':'".to_owned())?;
        let name = std::str::from_utf8(&line[..colon])
            .map_err(|_| "HTTP header name must be ASCII".to_owned())?;
        if !is_token(name) {
            return Err(format!("invalid HTTP header name '{name}'"));
        }
        let value = std::str::from_utf8(&line[colon + 1..])
            .map_err(|_| "HTTP header value must be UTF-8".to_owned())?;
        if !valid_value(value) {
            return Err("HTTP header value contains a control byte".into());
        }
        let value = value.trim_matches([' ', '\t']);
        let key = name.to_ascii_lowercase();
        // Repeated fields are combined with ", " as RFC 9110 allows; the
        // result stays a single string so callers cannot see a hidden list.
        match headers.get_mut(&key) {
            Some(Json::String(existing)) => {
                existing.push_str(", ");
                existing.push_str(value);
            }
            _ => {
                headers.insert(key, Json::String(value.into()));
            }
        }
    }
    Ok(headers)
}

/// `chunked` is the only transfer coding this library can decode, and only
/// `parse_head` accepts it, because the caller has to read chunks itself.
fn transfer_encoding(headers: &Map<String, Json>) -> Result<Option<String>, Failure> {
    if headers.contains_key("transfer-encoding") && headers.contains_key("content-length") {
        return Err("HTTP message contains both Transfer-Encoding and Content-Length".into());
    }
    match headers.get("transfer-encoding") {
        None => Ok(None),
        Some(Json::String(value)) => {
            let value = value.to_ascii_lowercase();
            if value != "chunked" {
                return Err(format!("unsupported HTTP Transfer-Encoding '{value}'"));
            }
            Ok(Some(value))
        }
        _ => Err("invalid HTTP Transfer-Encoding".into()),
    }
}

fn content_length_value(headers: &Map<String, Json>) -> Result<usize, Failure> {
    let Some(Json::String(declared)) = headers.get("content-length") else {
        return Ok(0);
    };
    if declared.is_empty() || !declared.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid HTTP Content-Length".into());
    }
    declared.parse::<usize>()
        .map_err(|_| "invalid HTTP Content-Length".to_owned())
}

fn content_length(headers: &Map<String, Json>) -> Result<usize, Failure> {
    if headers.contains_key("transfer-encoding") {
        return Err("HTTP Transfer-Encoding is not supported".into());
    }
    content_length_value(headers)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        write!(out, "{byte:02x}").expect("writing into a String cannot fail");
    }
    out
}

fn body_of(rest: &[u8], length: usize) -> Result<(&[u8], usize), Failure> {
    if rest.len() < length {
        return Err(format!(
            "HTTP body is incomplete: expected {length} bytes, got {}",
            rest.len()
        ));
    }
    Ok((&rest[..length], length))
}

/// Parse only the header block of a request, without requiring the body to be
/// present. This is the entry point for streaming servers: read up to the
/// `\r\n\r\n` terminator, parse the head, then decide whether to read a body.
/// Drops a single trailing blank line so a head read with its terminator parses
/// exactly like a head read without one.
fn head_body(bytes: &[u8]) -> Result<&[u8], Failure> {
    match split_head(bytes) {
        Some((head, [], _)) => Ok(head),
        Some(_) => Err("unexpected data after HTTP header block".into()),
        None => Ok(bytes),
    }
}

fn status_line(head: &[u8]) -> Result<(&str, u64, &str), Failure> {
    let status = lines(head)
        .next()
        .ok_or_else(|| "HTTP status line is missing".to_owned())?;
    let status = std::str::from_utf8(status).map_err(|_| "HTTP status line must be ASCII")?;
    let mut fields = status.splitn(3, ' ');
    let (Some(version), Some(code)) = (fields.next(), fields.next()) else {
        return Err("HTTP status line needs version and status code".into());
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("unsupported HTTP version '{version}'"));
    }
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid HTTP status code".into());
    }
    let code: u64 = code
        .parse()
        .map_err(|_| "invalid HTTP status code".to_owned())?;
    if !(100..=599).contains(&code) {
        return Err("HTTP status code must be 100..=599".into());
    }
    let reason = fields.next().unwrap_or("");
    if !valid_value(reason) {
        return Err("HTTP reason phrase contains a control byte".into());
    }
    Ok((version, code, reason))
}
fn keep_alive(version:&str,headers:&Map<String,Json>)->bool{
    let tokens=headers.get("connection").and_then(Json::as_str).unwrap_or("").split(',').map(str::trim).collect::<Vec<_>>();
    !tokens.iter().any(|s|s.eq_ignore_ascii_case("close")) && (version=="HTTP/1.1"||tokens.iter().any(|s|s.eq_ignore_ascii_case("keep-alive")))
}

/// Parses only a response head, for callers that stream the body themselves.
///
/// `content_length` is authoritative here and `transfer_encoding` is reported
/// rather than decoded, because a chunked body has to be read incrementally.
pub fn parse_response_head(bytes: &[u8]) -> Result<Json, Failure> {
    parse_response_head_limited(bytes, max_http_header_bytes())
}

pub fn parse_response_head_limited(bytes: &[u8], max_bytes: usize) -> Result<Json, Failure> {
    if bytes.len() > max_bytes {
        return Err(format!("HTTP headers exceed {max_bytes} bytes"));
    }
    let head = head_body(bytes)?;
    let (version, code, reason) = status_line(head)?;
    let headers = header_block(head)?;
    let encoding = transfer_encoding(&headers)?;
    let declared = match encoding {
        Some(_) => 0,
        None => content_length_value(&headers)?,
    };
    let persistent=keep_alive(version,&headers);
    Ok(json!({
        "version": version,
        "status": code,
        "keep_alive": persistent,
        "reason": reason,
        "headers": Json::Object(headers),
        "content_length": declared as u64,
        "transfer_encoding": encoding,
        "length": bytes.len(),
    }))
}

pub fn parse_head(bytes: &[u8]) -> Result<Json, Failure> {
    parse_head_limited(bytes, max_http_header_bytes())
}

pub fn parse_head_limited(bytes: &[u8], max_bytes: usize) -> Result<Json, Failure> {
    if bytes.len() > max_bytes {
        return Err(format!("HTTP headers exceed {max_bytes} bytes"));
    }
    let head = head_body(bytes)?;
    let mut start = lines(head);
    let request = start
        .next()
        .ok_or_else(|| "HTTP request line is missing".to_owned())?;
    let request = std::str::from_utf8(request).map_err(|_| "HTTP request line must be ASCII")?;
    let mut fields = request.split(' ');
    let (Some(method), Some(target), Some(version)) = (fields.next(), fields.next(), fields.next())
    else {
        return Err("HTTP request line needs method, target and version".into());
    };
    if fields.next().is_some() {
        return Err("HTTP request line has trailing fields".into());
    }
    if !is_token(method) {
        return Err(format!("invalid HTTP method '{method}'"));
    }
    if target.is_empty()
        || target.len() > MAX_TARGET
        || target.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
    {
        return Err("invalid HTTP request target".into());
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("unsupported HTTP version '{version}'"));
    }
    let headers = header_block(head)?;
    let encoding = transfer_encoding(&headers)?;
    let declared = match encoding {
        Some(_) => 0,
        None => content_length_value(&headers)?,
    };
    let persistent=keep_alive(version,&headers);
    Ok(json!({
        "method": method,
        "keep_alive": persistent,
        "target": target,
        "version": version,
        "headers": Json::Object(headers),
        "content_length": declared as u64,
        "transfer_encoding": encoding,
        "length": bytes.len(),
    }))
}

pub fn parse_request(bytes: &[u8]) -> Result<Json, Failure> {
    if bytes.len() > MAX_MESSAGE {
        return Err(format!("HTTP message exceeds {MAX_MESSAGE} bytes"));
    }
    let (head, rest, head_bytes) =
        split_head(bytes).ok_or_else(|| "HTTP message needs a complete header block".to_owned())?;
    if head.len() > max_http_header_bytes() {
        return Err(format!("HTTP headers exceed {} bytes", max_http_header_bytes()));
    }
    let mut start = lines(head);
    let request = start
        .next()
        .ok_or_else(|| "HTTP request line is missing".to_owned())?;
    let request = std::str::from_utf8(request).map_err(|_| "HTTP request line must be ASCII")?;
    let mut fields = request.split(' ');
    let (Some(method), Some(target), Some(version)) = (fields.next(), fields.next(), fields.next())
    else {
        return Err("HTTP request line needs method, target and version".into());
    };
    if fields.next().is_some() {
        return Err("HTTP request line has trailing fields".into());
    }
    if !is_token(method) {
        return Err(format!("invalid HTTP method '{method}'"));
    }
    if target.is_empty() || target.len() > MAX_TARGET || target.bytes().any(|byte| byte <= 0x20 || byte == 0x7f) {
        return Err("invalid HTTP request target".into());
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("unsupported HTTP version '{version}'"));
    }
    let headers = header_block(head)?;
    let declared = content_length(&headers)?;
    let (body, consumed) = body_of(rest, declared)?;
    Ok(json!({
        "method": method,
        "target": target,
        "version": version,
        "headers": Json::Object(headers),
        "body": hex(body),
        "length": head_bytes + consumed,
    }))
}

pub fn parse_response(bytes: &[u8]) -> Result<Json, Failure> {
    if bytes.len() > MAX_MESSAGE + max_http_header_bytes() {
        return Err("HTTP response exceeds the message budget".into());
    }
    let (head, rest, head_bytes) =
        split_head(bytes).ok_or_else(|| "HTTP message needs a complete header block".to_owned())?;
    if head_bytes > max_http_header_bytes() {
        return Err(format!("HTTP headers exceed {} bytes", max_http_header_bytes()));
    }
    let (version, code, reason) = status_line(head)?;
    let headers = header_block(head)?;
    let declared = content_length(&headers)?;
    if declared > MAX_MESSAGE {
        return Err(format!("HTTP body exceeds {MAX_MESSAGE} bytes"));
    }
    let (body, consumed) = body_of(rest, declared)?;
    Ok(json!({
        "version": version,
        "status": code,
        "reason": reason,
        "headers": Json::Object(headers),
        "body": hex(body),
        "length": head_bytes + consumed,
    }))
}

pub fn reason(status: u64) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// Build an HTTP/1.1 request in origin form (or OPTIONS *). The caller
/// supplies an authority for Host, including the port when needed.
pub fn build_request(
    method: &str,
    target: &str,
    host: &str,
    headers: &Json,
    body: &[u8],
) -> Result<Vec<u8>, Failure> {
    use std::io::Write;
    if !is_token(method) || method.len() > 64 || method.eq_ignore_ascii_case("CONNECT") {
        return Err("unsupported HTTP request method".into());
    }
    if target.len() > MAX_TARGET
        || !(target.starts_with('/') || (method == "OPTIONS" && target == "*"))
        || !target.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'#')
    {
        return Err("HTTP target must be an origin-form path or OPTIONS *".into());
    }
    if !request_authority(host) {
        return Err("invalid HTTP Host authority".into());
    }
    if body.len() > MAX_MESSAGE {
        return Err(format!("HTTP body exceeds {MAX_MESSAGE} bytes"));
    }
    let Json::Object(headers) = headers else {
        return Err("HTTP request headers must be an object".into());
    };
    // Host and Content-Length consume two of the available header fields.
    if headers.len() > max_http_headers() - 2 {
        return Err(format!("HTTP message exceeds {} headers", max_http_headers()));
    }
    let mut out = Vec::with_capacity(256);
    write!(out, "{method} {target} HTTP/1.1\r\nhost: {host}\r\ncontent-length: {}\r\n", body.len())
        .expect("writing to Vec cannot fail");
    let mut names = std::collections::HashSet::with_capacity(headers.len());
    for (name, value) in headers {
        if !is_token(name) {
            return Err("invalid HTTP request header name".into());
        }
        let lower = name.to_ascii_lowercase();
        if matches!(lower.as_str(), "host" | "content-length" | "transfer-encoding")
            || !names.insert(lower)
        {
            return Err(format!("duplicate or managed HTTP request header '{name}'"));
        }
        let Some(value) = value.as_str().filter(|value| valid_value(value)) else {
            return Err(format!("invalid HTTP request header value for '{name}'"));
        };
        if out.len() + name.len() + value.len() + 6 > max_http_header_bytes() {
            return Err(format!("HTTP headers exceed {} bytes", max_http_header_bytes()));
        }
        write!(out, "{name}: {value}\r\n").expect("writing to Vec cannot fail");
    }
    out.extend_from_slice(b"\r\n");
    if out.len() + body.len() > MAX_MESSAGE {
        return Err(format!("HTTP request exceeds {MAX_MESSAGE} bytes"));
    }
    out.extend_from_slice(body);
    Ok(out)
}

fn request_authority(host: &str) -> bool {
    if host.is_empty() || host.len() > 261 {
        return false;
    }
    let valid_port = |port: &str| {
        !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    };
    if let Some(bracketed) = host.strip_prefix('[') {
        return bracketed.split_once(']').is_some_and(|(address, rest)| {
            address.parse::<std::net::Ipv6Addr>().is_ok()
                && (rest.is_empty() || rest.strip_prefix(':').is_some_and(valid_port))
        });
    }
    let (name, port) = host.split_once(':').map_or((host, None), |(name, port)| (name, Some(port)));
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        && port.is_none_or(valid_port)
}

pub fn build_response(status: u64, headers: &Json, body: &[u8]) -> Result<Vec<u8>, Failure> {
    use std::io::Write;
    if !(100..=599).contains(&status) {
        return Err("HTTP status code must be 100..=599".into());
    }
    if body.len() > MAX_MESSAGE {
        return Err(format!("HTTP body exceeds {MAX_MESSAGE} bytes"));
    }
    let Json::Object(entries) = headers else {
        return Err("HTTP response headers must be an object".into());
    };
    // Content-Length and Connection occupy two fields in the output. A
    // supplied Connection value configures the managed field.
    if entries.len() > max_http_headers() - 1 {
        return Err(format!("HTTP message exceeds {} headers", max_http_headers()));
    }
    let mut out = Vec::with_capacity(256);
    let mut connection = None;
    let mut names = std::collections::HashSet::with_capacity(entries.len());
    let length = format!("content-length: {}\r\n", body.len());
    const KEEP_ALIVE: &[u8] = b"connection: keep-alive\r\n\r\n";
    const CLOSE: &[u8] = b"connection: close\r\n\r\n";
    let parse_connection = |value: &str| {
        let value = value.trim_matches([' ', '\t']);
        if value.eq_ignore_ascii_case("keep-alive") {
            Ok(KEEP_ALIVE)
        } else if value.eq_ignore_ascii_case("close") {
            Ok(CLOSE)
        } else {
            Err("Connection response header must be close or keep-alive".to_owned())
        }
    };
    for (name, value) in entries {
        if name.eq_ignore_ascii_case("connection") {
            if connection.is_some() {
                return Err("duplicate Connection response header".into());
            }
            let value = value.as_str().filter(|value| valid_value(value))
                .ok_or("invalid Connection response header")?;
            connection = Some(parse_connection(value)?);
        }
    }
    let connection_bytes = connection.unwrap_or(KEEP_ALIVE);
    let framing_bytes = length.len() + connection_bytes.len();
    if entries.len() - usize::from(connection.is_some()) > max_http_headers() - 2 {
        return Err(format!("HTTP message exceeds {} headers", max_http_headers()));
    }
    write!(out, "HTTP/1.1 {status} {}\r\n", reason(status)).expect("writing to Vec cannot fail");
    for (name, value) in entries {
        if name.eq_ignore_ascii_case("connection") {
            continue;
        }
        if !is_token(name) {
            return Err(format!("invalid HTTP header name '{name}'"));
        }
        let Some(value) = value.as_str().filter(|value| valid_value(value)) else {
            return Err(format!("invalid HTTP response header value for '{name}'"));
        };
        if name.len().saturating_add(value.len()).saturating_add(out.len() + 4 + framing_bytes) > max_http_header_bytes() {
            return Err(format!("HTTP headers exceed {} bytes", max_http_header_bytes()));
        }
        let lower = name.to_ascii_lowercase();
        if matches!(lower.as_str(), "content-length" | "transfer-encoding") || !names.insert(lower.clone()) {
            return Err(format!("duplicate or managed HTTP response header '{name}'"));
        }
        write!(out, "{lower}: {value}\r\n").expect("writing to Vec cannot fail");
    }
    out.reserve(framing_bytes + body.len());
    out.extend_from_slice(length.as_bytes());
    out.extend_from_slice(connection_bytes);
    out.extend_from_slice(body);
    Ok(out)
}

fn next_line(bytes: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let rest = bytes.get(at..)?;
    let index = rest.iter().position(|byte| *byte == b'\n')?;
    if index==0||rest[index-1]!=b'\r'||rest[..index-1].contains(&b'\r'){return None;}
    Some((&rest[..index-1], at + index + 1))
}

/// Size of one chunk, taken from the hex prefix of a chunk header line.
/// Chunk extensions after `;` are ignored as RFC 9112 allows.
pub fn chunk_size(line: &[u8]) -> Result<u64, Failure> {
    let line = line
        .strip_suffix(b"\r\n".as_slice())
        .or_else(|| line.strip_suffix(b"\n".as_slice()))
        .unwrap_or(line);
    let token = line.split(|byte| *byte == b';').next().unwrap_or(line);
    let token = std::str::from_utf8(token)
        .map_err(|_| "chunk size must be ASCII".to_owned())?
        .trim();
    if token.is_empty() || token.len() > 16 || !token.bytes().all(|b|b.is_ascii_hexdigit()) {
        return Err("invalid chunk size".into());
    }
    u64::from_str_radix(token, 16).map_err(|_| format!("invalid chunk size '{token}'"))
}

/// Encode a complete chunked wire body, ending with an empty trailer section.
pub fn encode_chunked(body: &[u8]) -> Result<Vec<u8>, Failure> {
    if body.len() > MAX_MESSAGE {
        return Err(format!("HTTP body exceeds {MAX_MESSAGE} bytes"));
    }
    if body.is_empty() {
        return Ok(b"0\r\n\r\n".to_vec());
    }
    let header = format!("{:x}\r\n", body.len());
    let mut wire = Vec::with_capacity(header.len() + body.len() + 7);
    wire.extend_from_slice(header.as_bytes());
    wire.extend_from_slice(body);
    wire.extend_from_slice(b"\r\n0\r\n\r\n");
    Ok(wire)
}

/// Decode a complete chunked body, including its terminator and trailers.
pub fn decode_chunked(body: &[u8], max: u64) -> Result<Vec<u8>, Failure> {
    if body.len()>MAX_MESSAGE+2*max_http_header_bytes(){return Err("chunked wire body exceeds the metadata budget".into());}
    let limit = usize::try_from(max)
        .map_err(|_| "chunked limit is too large".to_owned())?
        .min(MAX_MESSAGE);
    let mut at = 0usize;
    let mut out = Vec::new();
    let mut chunks=0;let mut metadata=0;
    loop {
        let (line, next) = next_line(body, at).ok_or_else(|| "chunk header needs CRLF".to_owned())?;
        metadata+=next-at;if metadata>max_http_header_bytes(){return Err("chunk headers exceed the metadata budget".into());}
        let size = chunk_size(line)?;
        at = next;
        if size == 0 {
            let start=at;let mut trailers=0;
            loop {
                let (line, next) =
                    next_line(body, at).ok_or_else(|| "chunked trailer needs CRLF".to_owned())?;
                at = next;
                if at-start>max_http_header_bytes(){return Err("chunk trailers exceed the metadata budget".into());}
                if line.is_empty() {
                    break;
                }
                trailers+=1;if trailers>max_http_headers(){return Err("too many chunk trailer fields".into());}
                let (name,value)=line.split_at(line.iter().position(|b|*b==b':').ok_or("chunk trailer needs ':'")?);
                let name=std::str::from_utf8(name).map_err(|_|"invalid chunk trailer name")?;
                let value=std::str::from_utf8(&value[1..]).map_err(|_|"invalid chunk trailer value")?;
                if !is_token(name)||!valid_value(value){return Err("invalid chunk trailer field".into());}
                if matches!(name.to_ascii_lowercase().as_str(),"content-length"|"transfer-encoding"|"host"|"connection"|"trailer"){return Err("chunk trailer cannot change framing or routing".into());}
            }
            if at != body.len() {
                return Err("trailing data after the last chunk".into());
            }
            return Ok(out);
        }
        chunks+=1;let max_chunks=max_http_chunks();if chunks>max_chunks{return Err(format!("chunk count exceeds {max_chunks}"));}
        let size = usize::try_from(size).map_err(|_| "chunk is too large".to_owned())?;
        if size > limit || out.len().checked_add(size).is_none_or(|total| total > limit) {
            return Err("chunked body exceeds the limit".into());
        }
        let end = at.checked_add(size).ok_or_else(|| "chunk length overflows".to_owned())?;
        if end > body.len() {
            return Err("chunk data is truncated".into());
        }
        out.extend_from_slice(&body[at..end]);
        at = end;
        let (line, next) =
            next_line(body, at).ok_or_else(|| "chunk data needs a terminating CRLF".to_owned())?;
        if !line.is_empty() {
            return Err("chunk data is not followed by CRLF".into());
        }
        at = next;
    }
}

pub fn header(message: &Json, name: &str) -> Option<String> {
    let Json::Object(headers) = message.get("headers")? else {
        return None;
    };
    match headers.get(&name.to_ascii_lowercase()) {
        Some(Json::String(value)) => Some(value.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
 #[test]
 fn request_builder_roundtrips_binary_body_and_owns_framing() {
    let body = [0, 255, 13, 10];
    let wire = build_request("POST", "/path?q=%20", "[::1]:8080", &json!({"X-Test":"yes"}), &body).unwrap();
    let parsed = parse_request(&wire).unwrap();
    assert_eq!(parsed["target"], "/path?q=%20");
    assert_eq!(parsed["body"], "00ff0d0a");
    assert_eq!(header(&parsed, "Host").as_deref(), Some("[::1]:8080"));
    assert_eq!(header(&parsed, "Content-Length").as_deref(), Some("4"));
    assert_eq!(parsed["length"], wire.len());
    for (method, target, host, headers) in [
        ("POST", "/a", "example.test", json!({"Content-Length":"1"})),
        ("POST", "/a", "example.test", json!({"X-Test":"a","x-test":"b"})),
        ("POST", "/a", "example.test", json!({"X-Test":"a\r\nb"})),
        ("GET", "/a", "bad host", json!({})),
        ("GET", "/path#fragment", "example.test", json!({})),
        ("GET", "/a", "[::1]:65536", json!({})),
    ] {
        assert!(build_request(method, target, host, &headers, &[]).is_err());
    }
    assert!(build_request("GET", "/", "example.test", &json!({"x": "a".repeat(max_http_header_bytes())}), &[]).is_err());
 }
 #[test]
 fn head_parsers_reject_ambiguous_framing_and_invalid_lengths() {
    for fields in [
        "Transfer-Encoding: chunked\r\nContent-Length: 1\r\n",
        "Content-Length : 1\r\n",
        "Content-Length: +1\r\n",
    ] {
        assert!(parse_head(format!("POST / HTTP/1.1\r\n{fields}\r\n").as_bytes()).is_err());
        assert!(parse_response_head(format!("HTTP/1.1 200 OK\r\n{fields}\r\n").as_bytes()).is_err());
    }
 }
 #[test]
 fn frozen_service_connection_policy_and_framing_headers(){
  use super::*;
  assert_eq!(parse_head(b"GET / HTTP/1.0\r\n\r\n").unwrap()["keep_alive"],false);
  assert_eq!(parse_head(b"GET / HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n").unwrap()["keep_alive"],true);
  assert_eq!(parse_head(b"GET / HTTP/1.1\r\nConnection: keep-alive, CloSE\r\n\r\n").unwrap()["keep_alive"],false);
  let response=build_response(400,&serde_json::json!({"Connection":"close"}),b"bad").unwrap();
  assert_eq!(parse_response_head(response.split_at(response.len()-3).0).unwrap()["keep_alive"],false);
  assert!(build_response(200,&serde_json::json!({"Connection":"close","connection":"keep-alive"}),b"").is_err());
  assert!(build_response(200,&serde_json::json!({"Connection":"close, upgrade"}),b"").is_err());
  assert!(build_response(200,&serde_json::json!({"Transfer-Encoding":"chunked"}),b"").is_err());
 }
 #[test]
 fn frozen_service_chunk_wire_and_trailer_limits(){
  use super::*;
  for wire in [b"1\na\n0\n\n".as_slice(),b"1\r\naXX0\r\n\r\n",b"0\r\nBroken\r\n\r\n",b"0\r\nContent-Length: 7\r\n\r\n",b"0\r\n bad: x\r\n\r\n",b"0\r\nbad name: x\r\n\r\n",b"0\r\nx: y\x00\r\n\r\n"]{assert!(decode_chunked(wire,65536).is_err(),"{wire:?}");}
  assert_eq!(decode_chunked(b"1\r\na\r\n0\r\nX-Sum: 1\r\n\r\n",1).unwrap(),b"a");
  assert!(decode_chunked(format!("0\r\n{}\r\n","x: a\r\n".repeat(max_http_headers()+1)).as_bytes(),65536).is_err());
  assert_eq!(decode_chunked(format!("{}0\r\n\r\n","1\r\na\r\n".repeat(1025)).as_bytes(),65536).unwrap().len(),1025);
  assert!(decode_chunked(&vec![b'x';MAX_MESSAGE+2*max_http_header_bytes()+1],65536).is_err());
  assert!(chunk_size(b"+1").is_err());
 }
 use super::*;
 #[test]
 fn request_parsing_is_bounded_and_case_insensitive(){
  let message=b"GET /items?x=1 HTTP/1.1\r\nHost: example.test\r\nX-Trace: a\r\nx-trace: b\r\n\r\n";
  let parsed=parse_request(message).unwrap();
  assert_eq!(parsed["method"],"GET");
  assert_eq!(parsed["target"],"/items?x=1");
  assert_eq!(parsed["version"],"HTTP/1.1");
  assert_eq!(parsed["headers"]["host"],"example.test");
  assert_eq!(parsed["headers"]["x-trace"],"a, b");
  assert_eq!(parsed["body"],"");
  assert_eq!(parsed["length"].as_u64(),Some(message.len() as u64));
  assert_eq!(header(&parsed,"X-TRACE").as_deref(),Some("a, b"));
  assert_eq!(header(&parsed,"absent"),None);
 }
 #[test]
 fn request_bodies_use_content_length_and_leave_pipelined_bytes(){
  let message=b"POST /a HTTP/1.1\ncontent-length: 3\n\nhi!GET /b HTTP/1.1\r\n\r\n";
  let parsed=parse_request(message).unwrap();
  assert_eq!(parsed["body"],"686921");
  assert_eq!(parsed["length"].as_u64(),Some((message.len()-"GET /b HTTP/1.1\r\n\r\n".len()) as u64));
  let rest=&message[parsed["length"].as_u64().unwrap() as usize..];
  assert_eq!(parse_request(rest).unwrap()["target"],"/b");
 }
 #[test]
 fn ambiguous_or_truncated_requests_fail_closed(){
  assert!(parse_request(b"GET / HTTP/1.1\r\nHost: a\r\n X: y\r\n\r\n").is_err());
  assert!(parse_request(b"POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n").is_err());
  assert!(parse_request(b"POST / HTTP/1.1\r\ncontent-length: 5\r\n\r\nhi").is_err());
  assert!(parse_request(b"GET / HTTP/1.1\r\ncontent-length: x\r\n\r\n").is_err());
  assert!(parse_request(b"GET / HTTP/2.0\r\n\r\n").is_err());
  assert!(parse_request(b"GET / HTTP/1.1").is_err());
  assert!(parse_request(b"GET /a/b HTTP/1.1 extra\r\n\r\n").is_err());
  assert!(parse_request(&vec![b'G';MAX_MESSAGE+1]).is_err());
  let many=(0..max_http_headers()+1).map(|index|format!("x-{index}: v\r\n")).collect::<String>();
  assert!(parse_request(format!("GET / HTTP/1.1\r\n{many}\r\n").as_bytes()).is_err());
 }
 #[test]
 fn responses_are_serialized_with_managed_framing(){
  let headers=serde_json::json!({"Content-Type":"application/json","X-Server":"cel"});
  let raw=build_response(200,&headers,b"{\"ok\":true}").unwrap();
  let text=std::str::from_utf8(&raw).unwrap();
  assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
  assert!(text.contains("content-length: 11\r\n"));
  assert!(text.contains("connection: keep-alive\r\n"));
  assert!(text.contains("content-type: application/json\r\n"));
  assert!(text.ends_with("{\"ok\":true}"));
  let parsed=parse_response(&raw).unwrap();
  assert_eq!(parsed["status"],200);
  assert_eq!(parsed["body"],"7b226f6b223a747275657d");
  assert_eq!(header(&parsed,"Content-Type").as_deref(),Some("application/json"));
  assert!(build_response(200,&serde_json::json!({"content-length":"1"}),b"").is_err());
  assert!(build_response(99,&serde_json::json!({}),b"").is_err());
  assert!(build_response(200,&serde_json::json!({"x":"a\r\nb"}),b"").is_err());
  assert!(build_response(200,&serde_json::json!({"bad name":"v"}),b"").is_err());
  assert_eq!(reason(418),"");
 }
 #[test]
 fn head_only_parsing_accepts_a_body_that_was_not_read_yet(){
  let head=b"POST /x HTTP/1.1\r\nContent-Length: 3\r\n\r\n";
  let parsed=parse_head(head).unwrap();
  assert_eq!(parsed["method"],"POST");
  assert_eq!(parsed["content_length"],3);
  assert_eq!(parsed["length"].as_u64(),Some(head.len() as u64));
  assert_eq!(parsed["body"],serde_json::Value::Null,"head parsing must not invent a body");
  assert_eq!(parse_head(b"GET / HTTP/1.1\r\nHost: a").unwrap()["target"],"/");
  assert!(parse_head(b"GET").is_err());
  // A streaming server parses the head first, so chunked is reported rather
  // than rejected; only complete-message parsing insists on a known length.
  let chunked=parse_head(b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
  assert_eq!(chunked["transfer_encoding"],"chunked");
  assert_eq!(chunked["content_length"],0);
  assert!(parse_head(b"GET / HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n").is_err());
  assert!(parse_request(b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
 }
 #[test]
 fn chunked_bodies_decode_strictly_within_bounds(){
  assert_eq!(decode_chunked(b"5\r\nhello\r\n1\r\n!\r\n0\r\n\r\n",1024).unwrap(),b"hello!".to_vec());
  assert_eq!(decode_chunked(b"3;a=b\r\nabc\r\n0\r\nX-Trailer: v\r\n\r\n",1024).unwrap(),b"abc".to_vec());
  assert_eq!(decode_chunked(b"0\r\n\r\n",1024).unwrap(),Vec::<u8>::new());
  assert_eq!(chunk_size(b"1f").unwrap(),31);
  assert_eq!(chunk_size(b"5;ext=1").unwrap(),5);
  assert_eq!(chunk_size(b" A \r\n").unwrap(),10);
  for bad in [&b""[..],b"zz",b"12345678901234567",b"-1"]{assert!(chunk_size(bad).is_err(),"{:?}",bad);}
  assert!(decode_chunked(b"5\r\nhel",1024).is_err(),"truncated chunk data");
  assert!(decode_chunked(b"5\r\nhello\r\n1\r\n!\r\n0\r\n\r\n",4).is_err(),"limit must bound the sum");
  assert!(decode_chunked(b"1\r\na\r\n0\r\n\r\nextra",1024).is_err(),"trailing data after the terminator");
  assert!(decode_chunked(b"1\r\naX\r\n0\r\n\r\n",1024).is_err(),"chunk data must end with CRLF");
  assert!(decode_chunked(b"1\r\na\r\n",1024).is_err(),"a body without its last chunk is incomplete");
 }
 #[test]
 fn head_parsers_and_response_builder_enforce_field_boundaries() {
    for value in ["test\r", "\x0btest", "test\x0c"] {
        let request = format!("GET / HTTP/1.1\r\nx-test: {value}\r\n\r\n");
        let response = format!("HTTP/1.1 200 OK\r\nx-test: {value}\r\n\r\n");
        assert!(parse_head(request.as_bytes()).is_err());
        assert!(parse_response_head(response.as_bytes()).is_err());
    }
    let head = parse_response_head(b"HTTP/1.1 200 OK\r\nx-test: \tvalue \t\r\n\r\n").unwrap();
    assert_eq!(header(&head, "x-test").as_deref(), Some("value"));
    assert!(parse_head(b"GET / HTTP/1.1\r\n\r\nx-test: value").is_err());
    assert!(parse_response_head(b"HTTP/1.1 200 OK\r\n\r\nx-test: value").is_err());
    for line in ["+200 OK", "0200 OK", "200 O\x0bK"] {
        let response = format!("HTTP/1.1 {line}\r\n\r\n");
        assert!(parse_response(response.as_bytes()).is_err());
    }

    let mut fields = (0..max_http_headers() - 2)
        .map(|i| (format!("x-{i}"), Json::String("v".into())))
        .collect::<Map<_, _>>();
    fields.insert("Connection".into(), Json::String("close".into()));
    let response = build_response(200, &Json::Object(fields.clone()), &[]).unwrap();
    assert!(parse_response(&response).is_ok());
    fields.insert("x-over".into(), Json::String("v".into()));
    assert!(build_response(200, &Json::Object(fields), &[]).is_err());
    for fields in [json!({"x": "v", "X": "w"}), json!({" x": "v"}),
        json!({"x": "v".repeat(max_http_header_bytes())})] {
        assert!(build_response(200, &fields, &[]).is_err());
    }
    let largest = build_response(200, &json!({}), &vec![0; MAX_MESSAGE]).unwrap();
    assert!(parse_response(&largest).is_ok());
    assert!(build_response(200, &json!({}), &vec![0; MAX_MESSAGE + 1]).is_err());
 }

 #[test]
 fn response_heads_parse_without_the_body_being_present(){
  let raw=b"HTTP/1.1 204 No Content\r\nX-Trace: 1\r\n\r\n";
  let parsed=parse_response_head(raw).unwrap();
  assert_eq!(parsed["status"],204);
  assert_eq!(parsed["reason"],"No Content");
  assert_eq!(header(&parsed,"X-TRACE").as_deref(),Some("1"));
  assert_eq!(parsed["content_length"].as_u64(),Some(0));
  assert_eq!(parsed["length"].as_u64(),Some(raw.len() as u64));
  assert_eq!(parsed["transfer_encoding"],Json::Null);
  // A declared body is a promise about bytes that have not arrived yet.
  let raw=b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n";
  let parsed=parse_response_head(raw).unwrap();
  assert_eq!(parsed["content_length"].as_u64(),Some(11));
  assert!(parse_response(raw).is_err(),"a short body must still fail a whole-message parse");
  // Chunked is reported, never silently decoded.
  let parsed=parse_response_head(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n").unwrap();
  assert_eq!(parsed["transfer_encoding"],"chunked");
  assert_eq!(parsed["content_length"].as_u64(),Some(0));
  assert!(parse_response_head(b"HTTP/2.0 200 OK\r\n\r\n").is_err());
  assert!(parse_response_head(b"HTTP/1.1 999 Odd\r\n\r\n").is_err());
  assert!(parse_response_head(b"HTTP/1.1\r\n\r\n").is_err());
  assert!(parse_head(b"HTTP/1.1 200 OK\r\n\r\n").is_err(),"a status line is not a request line");
  assert!(parse_response_head(b"GET / HTTP/1.1\r\n\r\n").is_err(),"a request line is not a status line");
 }
}
