use super::{max_codec_bytes, text, Result, Value as V, ValueBuiltin as B};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::HashSet;
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

fn strings<'a>(items: impl Iterator<Item = &'a str>) -> Result<V> {
    let mut out = Vec::new();
    for s in items {
        if out.len() >= crate::sum_layout::max_container_items() {
            return Err("too many text fragments".into());
        }
        out.push(V::Text(s.to_owned()));
    }
    Ok(V::Vector {
        capacity: out.len(),
        elements: out.into(),
    })
}

pub(crate) fn split_ranges(s: &str, pat: &str, mode: &str) -> Result<Vec<(usize, usize)>> {
    if !matches!(mode, "leading" | "trailing" | "all") {
        return Err("invalid split direction".into());
    }
    if pat.is_empty() {
        return Ok(vec![(0, s.len())]);
    }
    let base = s.as_ptr() as usize;
    let mut out = Vec::new();
    let mut push_sub = |sub: &str| -> Result<()> {
        if out.len() >= crate::sum_layout::max_container_items() {
            return Err("too many text fragments".into());
        }
        let start = (sub.as_ptr() as usize) - base;
        out.push((start, start + sub.len()));
        Ok(())
    };
    match mode {
        "all" => {
            for sub in s.split(pat) {
                push_sub(sub)?;
            }
        }
        "leading" => {
            for sub in s.splitn(2, pat) {
                push_sub(sub)?;
            }
        }
        _ => match s.rsplit_once(pat) {
            Some((a, b)) => {
                push_sub(a)?;
                push_sub(b)?;
            }
            None => push_sub(s)?,
        },
    }
    Ok(out)
}

pub(super) fn split(s: &str, pat: &str, mode: &str) -> Result<V> {
    if !matches!(mode, "leading" | "trailing" | "all") {
        return Err("invalid split direction".into());
    }
    if pat.is_empty() {
        return strings(std::iter::once(s));
    }
    match mode {
        "all" => strings(s.split(pat)),
        "leading" => strings(s.splitn(2, pat)),
        _ => match s.rsplit_once(pat) {
            Some((a, b)) => strings([a, b].into_iter()),
            None => strings(std::iter::once(s)),
        },
    }
}

pub(crate) fn replace_str(s: &str, pat: &str, repl: &str, mode: &str) -> Result<String> {
    if !matches!(mode, "leading" | "trailing" | "all") {
        return Err("invalid replace direction".into());
    }
    if pat.is_empty() {
        return Ok(s.into());
    }
    let count = if mode == "all" {
        s.matches(pat).count()
    } else {
        usize::from(s.contains(pat))
    };
    let len = count
        .checked_mul(repl.len())
        .and_then(|n| n.checked_add(s.len() - count * pat.len()))
        .filter(|n| *n <= max_codec_bytes())
        .ok_or("replacement exceeds text limit")?;
    let mut result = String::with_capacity(len);
    if mode == "trailing" {
        if let Some((a, b)) = s.rsplit_once(pat) {
            result.push_str(a);
            result.push_str(repl);
            result.push_str(b);
        } else {
            result.push_str(s);
        }
    } else {
        let mut last = 0;
        for (pos, _) in s.match_indices(pat).take(count) {
            result.push_str(&s[last..pos]);
            result.push_str(repl);
            last = pos + pat.len();
        }
        result.push_str(&s[last..]);
    }
    Ok(result)
}

pub(super) fn replace(s: &str, pat: &str, repl: &str, mode: &str) -> Result<V> {
    replace_str(s, pat, repl, mode).map(V::Text)
}

pub(super) fn lexemes(s: &str, separators: &[V]) -> Result<V> {
    let mut sep = HashSet::new();
    for v in separators {
        let g = text(v)?;
        if g.graphemes(true).count() != 1 {
            return Err("expected one grapheme per separator".into());
        }
        sep.insert(g);
    }
    let mut start = 0;
    let words = s
        .grapheme_indices(true)
        .filter(|(_, g)| sep.contains(g))
        .chain(std::iter::once((s.len(), "")))
        .filter_map(|(i, g)| {
            let word = &s[start..i];
            start = i + g.len();
            (!word.is_empty()).then_some(word)
        });
    strings(words)
}

/// Read a signed decimal prefix. The returned suffix starts at the first
/// unused byte, including an exponent marker when its digits are missing.
pub(super) fn number(s: &str, float: bool) -> Result<V> {
    let b = s.as_bytes();
    let mut i = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let digits = |i: &mut usize| {
        let start = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i != start
    };
    if !digits(&mut i) {
        return Err("missing decimal digits".into());
    }
    let value = if float {
        if b.get(i) != Some(&b'.') {
            return Err("no_float".into());
        }
        i += 1;
        if !digits(&mut i) {
            return Err("no_float".into());
        }
        if matches!(b.get(i), Some(b'e' | b'E')) {
            let mark = i;
            i += 1;
            if matches!(b.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            if !digits(&mut i) {
                i = mark;
            }
        }
        let n: f64 = s[..i].parse().map_err(|_| "invalid float")?;
        if !n.is_finite() {
            return Err("float out of range".into());
        }
        V::Float(celc_parser::float::FloatValue::F64(n.to_bits()))
    } else {
        V::I64(s[..i].parse().map_err(|_| "integer outside i64")?)
    };
    Ok(V::Record(vec![value, V::Text(s[i..].into())]))
}

fn bounded_chars(it: impl Iterator<Item = char>) -> Result<String> {
    let mut out = String::new();
    for c in it {
        if c.len_utf8() > max_codec_bytes().saturating_sub(out.len()) {
            return Err("text exceeds codec limit".into());
        }
        out.push(c);
    }
    Ok(out)
}
pub(super) fn unicode(op: B, s: &str) -> Result<V> {
    match op {
        B::UnicodeGraphemes => strings(s.graphemes(true)),
        B::UnicodeLength => Ok(V::U64(s.graphemes(true).count() as u64)),
        B::UnicodeNext => {
            Ok(super::some(s.graphemes(true).next().map(|g| {
                V::Record(vec![V::Text(g.into()), V::Text(s[g.len()..].into())])
            })))
        }
        B::UnicodeNfc => Ok(V::bytes(bounded_chars(s.nfc())?.into_bytes())),
        B::UnicodeNfd => Ok(V::bytes(bounded_chars(s.nfd())?.into_bytes())),
        B::UnicodeFold => bounded_chars(s.case_fold()).map(V::Text),
        B::UnicodeUpper => bounded_chars(s.chars().flat_map(char::to_uppercase)).map(V::Text),
        B::UnicodeLower => {
            // str::to_lowercase also implements contextual final sigma.
            let lowered = s.to_lowercase();
            if lowered.len() > max_codec_bytes() {
                return Err("text exceeds codec limit".into());
            }
            Ok(V::Text(lowered))
        }
        _ => Err("unknown Unicode operation".into()),
    }
}

pub(super) fn math(op: B, x: f64) -> Result<V> {
    let y = match op {
        B::MathSqrt => x.sqrt(),
        B::MathLog => x.ln(),
        B::MathSin => x.sin(),
        _ => return Err("unknown math operation".into()),
    };
    if !y.is_finite() {
        return Err("math argument outside domain".into());
    }
    Ok(V::Float(celc_parser::float::FloatValue::F64(y.to_bits())))
}

fn units(unit: &str) -> Result<i64> {
    match unit {
        "second" => Ok(1),
        "millisecond" => Ok(1000),
        "microsecond" => Ok(1_000_000),
        "nanosecond" => Ok(1_000_000_000),
        _ => Err("unknown time unit".into()),
    }
}
pub(super) fn convert_time(n: i64, src: &str, dst: &str) -> Result<V> {
    let scaled = (i128::from(n) * i128::from(units(dst)?)).div_euclid(i128::from(units(src)?));
    i64::try_from(scaled)
        .map(V::I64)
        .map_err(|_| "timestamp outside i64".into())
}
pub(super) fn parse_time(s: &str, unit: &str) -> Result<V> {
    let date = DateTime::parse_from_rfc3339(s).map_err(|e| e.to_string())?;
    let scale = units(unit)?;
    let fraction = i64::from(date.timestamp_subsec_nanos()) / (1_000_000_000 / scale);
    i64::try_from(i128::from(date.timestamp()) * i128::from(scale) + i128::from(fraction))
        .map(V::I64)
        .map_err(|_| "timestamp outside i64".into())
}
pub(super) fn format_time(t: i64, unit: &str) -> Result<V> {
    let scale = units(unit)?;
    let seconds = t.div_euclid(scale);
    let ns = (t.rem_euclid(scale) * (1_000_000_000 / scale)) as u32;
    let date =
        DateTime::<Utc>::from_timestamp(seconds, ns).ok_or("timestamp outside calendar range")?;
    use chrono::Datelike;
    if !(0..=9999).contains(&date.year()) {
        return Err("RFC 3339 requires a four-digit year".into());
    }
    let precision = match scale {
        1 => SecondsFormat::Secs,
        1000 => SecondsFormat::Millis,
        1_000_000 => SecondsFormat::Micros,
        _ => SecondsFormat::Nanos,
    };
    Ok(V::Text(date.to_rfc3339_opts(precision, true)))
}

fn radix(base: u64) -> Result<u32> {
    if (2..=36).contains(&base) {
        Ok(base as u32)
    } else {
        Err("base must be 2..36".into())
    }
}
pub(super) fn integer_bytes(n: i64, base: u64) -> Result<V> {
    let base = u64::from(radix(base)?);
    let mut unsigned = n.unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"[(unsigned % base) as usize]);
        unsigned /= base;
        if unsigned == 0 {
            break;
        }
    }
    if n < 0 {
        digits.push(b'-');
    }
    digits.reverse();
    Ok(V::bytes(digits))
}
pub(super) fn parse_integer(bytes: &[u8], base: u64) -> Result<V> {
    let text = std::str::from_utf8(bytes).map_err(|_| "invalid digits")?;
    i64::from_str_radix(text, radix(base)?)
        .map(V::I64)
        .map_err(|e| e.to_string())
}
fn little(order: &str) -> Result<bool> {
    match order {
        "little" => Ok(true),
        "big" => Ok(false),
        _ => Err("expected big or little".into()),
    }
}
pub(super) fn unsigned(n: u64, order: &str) -> Result<V> {
    let bytes = n.to_be_bytes();
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(7);
    let mut out = bytes[start..].to_vec();
    if little(order)? {
        out.reverse();
    }
    Ok(V::bytes(out))
}
pub(super) fn read_unsigned(bytes: &[u8], order: &str) -> Result<V> {
    let mut result = 0u64;
    let rev = little(order)?;
    for i in 0..bytes.len() {
        let byte = bytes[if rev { bytes.len() - 1 - i } else { i }];
        result = result
            .checked_mul(256)
            .ok_or("unsigned integer outside u64")?
            + u64::from(byte);
    }
    Ok(V::U64(result))
}

pub(super) fn uri(reference: &str, base: Option<&str>) -> Result<V> {
    use iri_string::types::{UriAbsoluteStr, UriReferenceStr, UriStr};
    let result = match base {
        Some(base) => {
            let base = UriAbsoluteStr::new(base).map_err(|e| e.to_string())?;
            let uri = UriReferenceStr::new(reference)
                .map_err(|e| e.to_string())?
                .resolve_against(base);
            uri.ensure_rfc3986_normalizable()
                .map_err(|e| e.to_string())?;
            uri.to_string()
        }
        None => {
            let uri = UriStr::new(reference)
                .map_err(|e| e.to_string())?
                .normalize();
            uri.ensure_rfc3986_normalizable()
                .map_err(|e| e.to_string())?;
            uri.to_string()
        }
    };
    if result.len() > max_codec_bytes() {
        return Err("URI exceeds byte budget".into());
    }
    Ok(V::Text(result))
}

#[inline]
fn is_uri_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

#[inline]
fn from_hex_u8(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub(crate) fn percent_encode_into(input: &[u8], out: &mut String) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input {
        let extra = if is_uri_unreserved(b) { 1 } else { 3 };
        if out.len() + extra > max_codec_bytes() {
            return Err("percent-encoded URI exceeds codec byte limit".into());
        }
        if is_uri_unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    Ok(())
}

pub(crate) fn percent_encode_str(input: &str) -> Result<String> {
    if input.bytes().all(is_uri_unreserved) {
        if input.len() > max_codec_bytes() {
            return Err("percent-encoded URI exceeds codec byte limit".into());
        }
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len() + 16);
    percent_encode_into(input.as_bytes(), &mut out)?;
    Ok(out)
}

pub(crate) fn percent_decode_bytes(bytes: &[u8]) -> Result<String> {
    if bytes.len() > max_codec_bytes() {
        return Err("URI exceeds codec byte limit".into());
    }
    if !bytes.contains(&b'%') {
        return std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| "invalid UTF-8 byte sequence".into());
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err("truncated percent escape".into());
            }
            let Some(v1) = from_hex_u8(bytes[i + 1]) else {
                return Err("invalid percent escape".into());
            };
            let Some(v2) = from_hex_u8(bytes[i + 2]) else {
                return Err("invalid percent escape".into());
            };
            out.push((v1 << 4) | v2);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 byte sequence".into())
}

pub(crate) fn dissect_query_pairs(query: &str) -> Result<Vec<(String, String)>> {
    if query.len() > max_codec_bytes() {
        return Err("URI query exceeds codec byte limit".into());
    }
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for seg in query.as_bytes().split(|&b| b == b'&') {
        if out.len() >= crate::sum_layout::max_container_items() {
            return Err("too many URI query parameters".into());
        }
        let (k, v) = match seg.iter().position(|&b| b == b'=') {
            Some(eq) => (percent_decode_bytes(&seg[..eq])?, percent_decode_bytes(&seg[eq + 1..])?),
            None => (percent_decode_bytes(seg)?, String::new()),
        };
        out.push((k, v));
    }
    Ok(out)
}
