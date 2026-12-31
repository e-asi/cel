//! Pre-indexed immutable `JsonTape` arena (`(doc_id, node_idx)` packed into 1 `u64` slot).
//!
//! Enforces `doc_id < u32::MAX` so `(doc_id << 32) | node_idx` is guaranteed `!= u64::MAX`,
//! reserving `u64::MAX` as the single-slot `Option<Json>` `None` sentinel (P0-3 / Pillar 7).
//! On boundary export (`decode_entry_value`), slices `&doc.raw[node.start..node.end]`.
//! On suspension GC, deduplicates shared `doc_id`s and slices out standalone small documents
//! whenever a `> 4 KiB` parent buffer has `< 1/8` live referenced byte span (anti-pinning).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::JitContext;

/// Maximum `doc_id` (`u32::MAX - 1`), ensuring `(doc_id << 32) | node_idx != u64::MAX`.
pub(in crate::cranelift_jit) const MAX_JSON_DOC_ID: usize = (u32::MAX - 1) as usize;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::cranelift_jit) enum JsonNodeKind {
    Null = 0,
    False = 1,
    True = 2,
    Number = 3,
    StringNoEscape = 4,
    StringHasEscape = 5,
    Array = 6,
    Object = 7,
    RawFallback = 8,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::cranelift_jit) struct JsonTapeNode {
    pub start: u32,
    pub end: u32,
    pub children_off: u32,
    pub count: u32,
    pub kind: JsonNodeKind,
}

#[derive(Clone, Debug)]
pub(in crate::cranelift_jit) struct JsonObjEntry {
    pub key: Box<str>,
    pub val_node: u32,
}

#[derive(Debug)]
pub(in crate::cranelift_jit) struct JsonTapeDoc {
    pub raw: String,
    pub nodes: Vec<JsonTapeNode>,
    pub arr_children: Vec<u32>,
    pub obj_entries: Vec<JsonObjEntry>,
}

#[derive(Default)]
pub(in crate::cranelift_jit) struct JsonArena {
    docs: Vec<Arc<JsonTapeDoc>>,
}

#[inline]
pub(in crate::cranelift_jit) fn pack_json_handle(doc_id: u32, node_idx: u32) -> u64 {
    debug_assert!(doc_id < u32::MAX);
    ((doc_id as u64) << 32) | (node_idx as u64)
}

#[inline]
pub(in crate::cranelift_jit) fn unpack_json_handle(handle: u64) -> (usize, usize) {
    ((handle >> 32) as usize, (handle & 0xFFFF_FFFF) as usize)
}

impl JsonArena {
    #[inline]
    pub const fn new() -> Self {
        Self { docs: Vec::new() }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.docs.capacity()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.docs.clear();
    }

    #[inline]
    #[allow(dead_code)]
    pub fn shrink_to_fit(&mut self) {
        self.docs.shrink_to_fit();
    }

    #[inline]
    #[allow(dead_code)]
    pub fn truncate(&mut self, len: usize) {
        self.docs.truncate(len);
    }

    #[inline]
    pub fn push_doc(&mut self, doc: Arc<JsonTapeDoc>) -> Option<u32> {
        let id = self.docs.len();
        if id > MAX_JSON_DOC_ID {
            return None;
        }
        self.docs.push(doc);
        Some(id as u32)
    }

    #[inline]
    pub fn push_handle(&mut self, doc: Arc<JsonTapeDoc>, node_idx: u32) -> Option<u64> {
        let doc_id = self.push_doc(doc)?;
        Some(pack_json_handle(doc_id, node_idx))
    }

    #[inline]
    pub fn get_doc(&self, doc_id: usize) -> Option<&Arc<JsonTapeDoc>> {
        self.docs.get(doc_id)
    }

    #[inline]
    pub fn get_node(&self, handle: u64) -> Option<(&Arc<JsonTapeDoc>, &JsonTapeNode)> {
        let (doc_id, node_idx) = unpack_json_handle(handle);
        let doc = self.docs.get(doc_id)?;
        let node = doc.nodes.get(node_idx)?;
        Some((doc, node))
    }

    /// Rebuilds the `JsonArena` from live `(old_doc_id, old_node_idx)` handles during suspension GC.
    /// Applies the anti-pinning rule: if `doc.raw.len() > 4096` and total distinct live byte span
    /// is `< doc.raw.len() / 8`, extracts standalone compact `JsonTapeDoc`s per live node.
    pub fn compact_from_live_handles(
        &mut self,
        live_handles: &[(u32, u32)],
        shrink: bool,
    ) -> (HashMap<(u32, u32), u64>, usize) {
        let mut remap: HashMap<(u32, u32), u64> = HashMap::with_capacity(live_handles.len());
        if live_handles.is_empty() {
            self.docs.clear();
            if shrink || self.docs.capacity() > 32 {
                self.docs.shrink_to(0);
            }
            return (remap, 0);
        }

        let mut by_doc: HashMap<u32, Vec<u32>> = HashMap::new();
        for &(d, n) in live_handles {
            let entry = by_doc.entry(d).or_default();
            if !entry.contains(&n) {
                entry.push(n);
            }
        }

        let mut doc_ids: Vec<u32> = by_doc.keys().copied().collect();
        doc_ids.sort_unstable();

        let mut new_docs: Vec<Arc<JsonTapeDoc>> = Vec::with_capacity(doc_ids.len());
        let mut live_bytes = 0usize;

        for old_doc_id in doc_ids {
            let Some(doc) = self.docs.get(old_doc_id as usize) else {
                continue;
            };
            let nodes_used = &by_doc[&old_doc_id];
            let mut span_bytes = 0usize;
            for &nidx in nodes_used {
                if let Some(node) = doc.nodes.get(nidx as usize) {
                    span_bytes = span_bytes.saturating_add((node.end - node.start) as usize);
                }
            }

            let should_split = doc.raw.len() > 4096 && span_bytes.saturating_mul(8) < doc.raw.len();
            if should_split {
                for &nidx in nodes_used {
                    if let Some(node) = doc.nodes.get(nidx as usize) {
                        let slice = &doc.raw[node.start as usize..node.end as usize];
                        let sub_doc = JsonTapeDoc::from_trusted_or_raw(slice);
                        if new_docs.len() <= MAX_JSON_DOC_ID {
                            let new_id = new_docs.len() as u32;
                            live_bytes = live_bytes.saturating_add(sub_doc.approx_bytes());
                            new_docs.push(sub_doc);
                            remap.insert((old_doc_id, nidx), pack_json_handle(new_id, 0));
                        }
                    }
                }
            } else if new_docs.len() <= MAX_JSON_DOC_ID {
                let new_id = new_docs.len() as u32;
                live_bytes = live_bytes.saturating_add(doc.approx_bytes());
                new_docs.push(Arc::clone(doc));
                for &nidx in nodes_used {
                    remap.insert((old_doc_id, nidx), pack_json_handle(new_id, nidx));
                }
            }
        }

        if shrink {
            new_docs.shrink_to_fit();
        }
        self.docs = new_docs;
        (remap, live_bytes)
    }
}

fn singleton_null() -> Arc<JsonTapeDoc> {
    static DOC: OnceLock<Arc<JsonTapeDoc>> = OnceLock::new();
    Arc::clone(DOC.get_or_init(|| {
        Arc::new(JsonTapeDoc {
            raw: "null".into(),
            nodes: vec![JsonTapeNode {
                start: 0,
                end: 4,
                children_off: 0,
                count: 0,
                kind: JsonNodeKind::Null,
            }],
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        })
    }))
}

fn singleton_bool(v: bool) -> Arc<JsonTapeDoc> {
    static FALSE_DOC: OnceLock<Arc<JsonTapeDoc>> = OnceLock::new();
    static TRUE_DOC: OnceLock<Arc<JsonTapeDoc>> = OnceLock::new();
    if v {
        Arc::clone(TRUE_DOC.get_or_init(|| {
            Arc::new(JsonTapeDoc {
                raw: "true".into(),
                nodes: vec![JsonTapeNode {
                    start: 0,
                    end: 4,
                    children_off: 0,
                    count: 0,
                    kind: JsonNodeKind::True,
                }],
                arr_children: Vec::new(),
                obj_entries: Vec::new(),
            })
        }))
    } else {
        Arc::clone(FALSE_DOC.get_or_init(|| {
            Arc::new(JsonTapeDoc {
                raw: "false".into(),
                nodes: vec![JsonTapeNode {
                    start: 0,
                    end: 5,
                    children_off: 0,
                    count: 0,
                    kind: JsonNodeKind::False,
                }],
                arr_children: Vec::new(),
                obj_entries: Vec::new(),
            })
        }))
    }
}

fn validate_json_number(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0usize;
    if bytes[i] == b'-' {
        i += 1;
        if i == bytes.len() {
            return false;
        }
    }
    if bytes[i] == b'0' {
        i += 1;
    } else if bytes[i].is_ascii_digit() {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    } else {
        return false;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

/// Returns the byte offset of the first byte in `bytes` that is `"` (`0x22`),
/// `\` (`0x5C`), or a JSON control byte (`< 0x20`), or `bytes.len()` if none.
/// Uses unsigned `SSE2` `_mm_max_epu8(chunk, 0x1F) == 0x1F` on `x86_64` so
/// multibyte UTF-8 bytes (`>= 0x80`) are never misclassified as control bytes.
#[inline]
fn find_json_str_special(bytes: &[u8]) -> usize {
    let mut i = 0usize;
    let short_end = bytes.len().min(8);
    while i < short_end {
        let b = bytes[i];
        if b == b'"' || b == b'\\' || b < 0x20 {
            return i;
        }
        i += 1;
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        if i + 16 <= bytes.len() {
            unsafe {
                let q = _mm_set1_epi8(b'"' as i8);
                let bs = _mm_set1_epi8(b'\\' as i8);
                let c1f = _mm_set1_epi8(0x1F);
                let ptr = bytes.as_ptr();
                while i + 16 <= bytes.len() {
                    let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
                    let eq_q = _mm_cmpeq_epi8(chunk, q);
                    let eq_bs = _mm_cmpeq_epi8(chunk, bs);
                    let clamped = _mm_max_epu8(chunk, c1f);
                    let lt_20 = _mm_cmpeq_epi8(clamped, c1f);
                    let any = _mm_or_si128(_mm_or_si128(eq_q, eq_bs), lt_20);
                    let mask = _mm_movemask_epi8(any) as u32;
                    if mask != 0 {
                        return i + mask.trailing_zeros() as usize;
                    }
                    i += 16;
                }
            }
        }
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\\' || b < 0x20 {
            return i;
        }
        i += 1;
    }
    i
}

#[inline]
fn skip_json_ws_tail(bytes: &[u8]) -> usize {
    let mut i = 0usize;
    let short_end = bytes.len().min(4);
    while i < short_end {
        if !matches!(bytes[i], b' ' | b'\n' | b'\r' | b'\t') {
            return i;
        }
        i += 1;
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        if i + 16 <= bytes.len() {
            unsafe {
                let sp = _mm_set1_epi8(b' ' as i8);
                let nl = _mm_set1_epi8(b'\n' as i8);
                let cr = _mm_set1_epi8(b'\r' as i8);
                let tb = _mm_set1_epi8(b'\t' as i8);
                let ptr = bytes.as_ptr();
                while i + 16 <= bytes.len() {
                    let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
                    let m1 = _mm_or_si128(_mm_cmpeq_epi8(chunk, sp), _mm_cmpeq_epi8(chunk, nl));
                    let m2 = _mm_or_si128(_mm_cmpeq_epi8(chunk, cr), _mm_cmpeq_epi8(chunk, tb));
                    let ws = _mm_movemask_epi8(_mm_or_si128(m1, m2)) as u32;
                    let non_ws = (!ws) & 0xFFFF;
                    if non_ws != 0 {
                        return i + non_ws.trailing_zeros() as usize;
                    }
                    i += 16;
                }
            }
        }
    }
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\n' | b'\r' | b'\t') {
        i += 1;
    }
    i
}

/// Appends JSON-escaped string literal (including quotes) to `out`; returns `(has_escape, ok)`.
pub(in crate::cranelift_jit) fn write_escaped_json_str(
    s: &str,
    out: &mut String,
    max_bytes: usize,
) -> Result<bool, String> {
    let needs_escape = find_json_str_special(s.as_bytes()) < s.len();
    if !needs_escape {
        let add = s.len() + 2;
        if out.len().saturating_add(add) > max_bytes {
            return Err("encoded value exceeds codec byte limit".into());
        }
        out.push('"');
        out.push_str(s);
        out.push('"');
        return Ok(false);
    }
    let encoded = celc_mir::codecs::json_escape_str(s)?;
    if out.len().saturating_add(encoded.len()) > max_bytes {
        return Err("encoded value exceeds codec byte limit".into());
    }
    out.push_str(&encoded);
    Ok(true)
}

struct TapeBuilder<'a> {
    bytes: &'a [u8],
    at: usize,
    node_budget: usize,
    max_bytes: usize,
    max_depth: usize,
    max_nodes: usize,
    out: Vec<u8>,
    nodes: Vec<JsonTapeNode>,
    arr_children: Vec<u32>,
    obj_entries: Vec<JsonObjEntry>,
}

impl<'a> TapeBuilder<'a> {
    #[inline]
    fn space(&mut self) {
        if self.at >= self.bytes.len()
            || !matches!(self.bytes[self.at], b' ' | b'\n' | b'\r' | b'\t')
        {
            return;
        }
        self.at += 1;
        if self.at < self.bytes.len()
            && matches!(self.bytes[self.at], b' ' | b'\n' | b'\r' | b'\t')
        {
            self.at += skip_json_ws_tail(&self.bytes[self.at..]);
        }
    }

    #[inline]
    fn push_bytes(&mut self, s: &[u8]) -> Result<(), String> {
        if self.out.len() + s.len() > self.max_bytes {
            return Err("encoded value exceeds codec byte limit".into());
        }
        self.out.extend_from_slice(s);
        Ok(())
    }

    fn scan_string(&mut self) -> Result<(&'a str, bool), String> {
        let start = self.at;
        if self.bytes.get(self.at) != Some(&b'"') {
            return Err("JSON object key must be a string".into());
        }
        self.at += 1;
        let mut has_escape = false;
        while self.at < self.bytes.len() {
            let rel = find_json_str_special(&self.bytes[self.at..]);
            self.at += rel;
            if self.at >= self.bytes.len() {
                break;
            }
            let b = self.bytes[self.at];
            if b == b'"' {
                self.at += 1;
                let raw = unsafe { std::str::from_utf8_unchecked(&self.bytes[start..self.at]) };
                return Ok((raw, has_escape));
            }
            if b == b'\\' {
                has_escape = true;
                self.at += 2;
                continue;
            }
            return Err("control character in JSON string".into());
        }
        Err("unterminated JSON string".into())
    }

    fn emit_string(&mut self, raw: &'a str, has_escape: bool) -> Result<(Cow<'a, str>, bool), String> {
        if !has_escape {
            self.push_bytes(raw.as_bytes())?;
            return Ok((Cow::Borrowed(&raw[1..raw.len() - 1]), false));
        }
        let decoded: String = celc_mir::codecs::json_unescape_str(raw)?;
        let re_encoded = celc_mir::codecs::json_escape_str(&decoded)?;
        let still_escaped = re_encoded.as_bytes()[1..re_encoded.len() - 1].contains(&b'\\');
        self.push_bytes(re_encoded.as_bytes())?;
        Ok((Cow::Owned(decoded), still_escaped))
    }

    fn parse_value(&mut self, depth: usize) -> Result<u32, String> {
        self.space();
        self.node_budget += 1;
        if depth > self.max_depth || self.node_budget > self.max_nodes {
            return Err("JSON exceeds configured depth or node limit".into());
        }
        let node_idx = u32::try_from(self.nodes.len())
            .map_err(|_| "JSON exceeds configured depth or node limit".to_string())?;
        self.nodes.push(JsonTapeNode {
            start: self.out.len() as u32,
            end: 0,
            children_off: 0,
            count: 0,
            kind: JsonNodeKind::Null,
        });

        match self.bytes.get(self.at) {
            Some(b'{') => {
                self.at += 1;
                self.push_bytes(b"{")?;
                self.space();
                if self.bytes.get(self.at) == Some(&b'}') {
                    self.at += 1;
                    self.push_bytes(b"}")?;
                    let end = self.out.len() as u32;
                    self.nodes[node_idx as usize].end = end;
                    self.nodes[node_idx as usize].kind = JsonNodeKind::Object;
                    return Ok(node_idx);
                }
                let mut local_entries: Vec<JsonObjEntry> = Vec::with_capacity(8);
                let mut first = true;
                loop {
                    if !first {
                        self.push_bytes(b",")?;
                    }
                    first = false;
                    self.space();
                    let (raw_k, has_esc) = self.scan_string()?;
                    let (key, _) = self.emit_string(raw_k, has_esc)?;
                    self.space();
                    if self.bytes.get(self.at) != Some(&b':') {
                        return Err("JSON object needs ':'".into());
                    }
                    self.at += 1;
                    self.push_bytes(b":")?;
                    let val_node = self.parse_value(depth + 1)?;
                    local_entries.push(JsonObjEntry {
                        key: key.into_owned().into_boxed_str(),
                        val_node,
                    });
                    self.space();
                    match self.bytes.get(self.at) {
                        Some(b'}') => {
                            self.at += 1;
                            self.push_bytes(b"}")?;
                            break;
                        }
                        Some(b',') => {
                            self.at += 1;
                        }
                        _ => return Err("JSON object needs ',' or '}'".into()),
                    }
                }
                local_entries.sort_by(|a, b| a.key.cmp(&b.key));
                for pair in local_entries.windows(2) {
                    if pair[0].key == pair[1].key {
                        return Err("duplicate JSON object key".into());
                    }
                }
                let off = u32::try_from(self.obj_entries.len())
                    .map_err(|_| "JSON exceeds configured depth or node limit".to_string())?;
                let count = local_entries.len() as u32;
                self.obj_entries.extend(local_entries);
                let end = self.out.len() as u32;
                let slot = &mut self.nodes[node_idx as usize];
                slot.end = end;
                slot.children_off = off;
                slot.count = count;
                slot.kind = JsonNodeKind::Object;
                Ok(node_idx)
            }
            Some(b'[') => {
                self.at += 1;
                self.push_bytes(b"[")?;
                self.space();
                if self.bytes.get(self.at) == Some(&b']') {
                    self.at += 1;
                    self.push_bytes(b"]")?;
                    let end = self.out.len() as u32;
                    self.nodes[node_idx as usize].end = end;
                    self.nodes[node_idx as usize].kind = JsonNodeKind::Array;
                    return Ok(node_idx);
                }
                let mut local_children: Vec<u32> = Vec::with_capacity(8);
                let mut first = true;
                loop {
                    if !first {
                        self.push_bytes(b",")?;
                    }
                    first = false;
                    let child = self.parse_value(depth + 1)?;
                    local_children.push(child);
                    self.space();
                    match self.bytes.get(self.at) {
                        Some(b']') => {
                            self.at += 1;
                            self.push_bytes(b"]")?;
                            break;
                        }
                        Some(b',') => {
                            self.at += 1;
                        }
                        _ => return Err("JSON array needs ',' or ']'".into()),
                    }
                }
                let off = u32::try_from(self.arr_children.len())
                    .map_err(|_| "JSON exceeds configured depth or node limit".to_string())?;
                let count = local_children.len() as u32;
                self.arr_children.extend(local_children);
                let end = self.out.len() as u32;
                let slot = &mut self.nodes[node_idx as usize];
                slot.end = end;
                slot.children_off = off;
                slot.count = count;
                slot.kind = JsonNodeKind::Array;
                Ok(node_idx)
            }
            Some(b'"') => {
                let (raw, has_esc) = self.scan_string()?;
                let (_, still_escaped) = self.emit_string(raw, has_esc)?;
                let end = self.out.len() as u32;
                let slot = &mut self.nodes[node_idx as usize];
                slot.end = end;
                slot.kind = if still_escaped {
                    JsonNodeKind::StringHasEscape
                } else {
                    JsonNodeKind::StringNoEscape
                };
                Ok(node_idx)
            }
            Some(_) => {
                let start = self.at;
                while self.at < self.bytes.len()
                    && !matches!(
                        self.bytes[self.at],
                        b' ' | b'\n' | b'\r' | b'\t' | b',' | b']' | b'}'
                    )
                {
                    self.at += 1;
                }
                if self.at == start {
                    return Err("invalid JSON value".into());
                }
                let tok = &self.bytes[start..self.at];
                let kind = match tok {
                    b"null" => JsonNodeKind::Null,
                    b"true" => JsonNodeKind::True,
                    b"false" => JsonNodeKind::False,
                    _ => {
                        if !validate_json_number(tok) {
                            return Err("invalid JSON number".into());
                        }
                        JsonNodeKind::Number
                    }
                };
                self.push_bytes(tok)?;
                let end = self.out.len() as u32;
                let slot = &mut self.nodes[node_idx as usize];
                slot.end = end;
                slot.kind = kind;
                Ok(node_idx)
            }
            None => Err("missing JSON value".into()),
        }
    }
}

impl JsonTapeDoc {
    #[inline]
    pub fn approx_bytes(&self) -> usize {
        self.raw.len()
            + self.nodes.len() * std::mem::size_of::<JsonTapeNode>()
            + self.arr_children.len() * 4
            + self.obj_entries.len() * std::mem::size_of::<JsonObjEntry>()
    }

    pub fn parse_canonical(input: &str) -> Result<Arc<Self>, String> {
        let max_bytes = celc_mir::codecs::max_codec_bytes();
        if input.len() > max_bytes {
            return Err("JSON exceeds codec byte limit".into());
        }
        let max_depth = celc_mir::sum_layout::max_type_depth();
        let max_nodes = celc_mir::value_wire::max_wire_nodes();
        let mut b = TapeBuilder {
            bytes: input.as_bytes(),
            at: 0,
            node_budget: 0,
            max_bytes,
            max_depth,
            max_nodes,
            out: Vec::with_capacity(input.len()),
            nodes: Vec::with_capacity((input.len() / 8).clamp(1, 64)),
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        };
        let _ = b.parse_value(0)?;
        b.space();
        if b.at != input.len() {
            return Err("trailing JSON data".into());
        }
        let raw = unsafe { String::from_utf8_unchecked(b.out) };
        Ok(Arc::new(Self {
            raw,
            nodes: b.nodes,
            arr_children: b.arr_children,
            obj_entries: b.obj_entries,
        }))
    }

    pub fn from_trusted_or_raw(s: &str) -> Arc<Self> {
        match Self::parse_canonical(s) {
            Ok(doc) => doc,
            Err(_) => Arc::new(Self {
                raw: s.to_owned(),
                nodes: vec![JsonTapeNode {
                    start: 0,
                    end: u32::try_from(s.len()).unwrap_or(u32::MAX),
                    children_off: 0,
                    count: 0,
                    kind: JsonNodeKind::RawFallback,
                }],
                arr_children: Vec::new(),
                obj_entries: Vec::new(),
            }),
        }
    }

    #[inline]
    pub fn from_null() -> Arc<Self> {
        singleton_null()
    }

    #[inline]
    pub fn from_bool(v: bool) -> Arc<Self> {
        singleton_bool(v)
    }

    pub fn from_i64(v: i64) -> Arc<Self> {
        let raw = v.to_string();
        let len = raw.len() as u32;
        Arc::new(Self {
            raw,
            nodes: vec![JsonTapeNode {
                start: 0,
                end: len,
                children_off: 0,
                count: 0,
                kind: JsonNodeKind::Number,
            }],
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        })
    }

    pub fn from_u64(v: u64) -> Arc<Self> {
        let raw = v.to_string();
        let len = raw.len() as u32;
        Arc::new(Self {
            raw,
            nodes: vec![JsonTapeNode {
                start: 0,
                end: len,
                children_off: 0,
                count: 0,
                kind: JsonNodeKind::Number,
            }],
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        })
    }

    pub fn from_f64(bits: u64) -> Result<Arc<Self>, String> {
        let raw = celc_mir::codecs::json_format_f64(bits)?;
        let len = raw.len() as u32;
        Ok(Arc::new(Self {
            raw,
            nodes: vec![JsonTapeNode {
                start: 0,
                end: len,
                children_off: 0,
                count: 0,
                kind: JsonNodeKind::Number,
            }],
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        }))
    }

    pub fn from_str_val(s: &str) -> Result<Arc<Self>, String> {
        let max_bytes = celc_mir::codecs::max_codec_bytes();
        let mut raw = String::with_capacity(s.len() + 2);
        let has_esc = write_escaped_json_str(s, &mut raw, max_bytes)?;
        let len = raw.len() as u32;
        Ok(Arc::new(Self {
            raw,
            nodes: vec![JsonTapeNode {
                start: 0,
                end: len,
                children_off: 0,
                count: 0,
                kind: if has_esc {
                    JsonNodeKind::StringHasEscape
                } else {
                    JsonNodeKind::StringNoEscape
                },
            }],
            arr_children: Vec::new(),
            obj_entries: Vec::new(),
        }))
    }
}

pub(in crate::cranelift_jit) fn build_array_doc(
    ctx: &JitContext,
    elem_handles: &[u64],
) -> Result<Arc<JsonTapeDoc>, String> {
    let max_bytes = celc_mir::codecs::max_codec_bytes();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();
    if elem_handles.len().saturating_add(1) > max_nodes {
        return Err("JSON exceeds configured depth or node limit".into());
    }
    let mut total_bytes = 2usize + elem_handles.len().saturating_sub(1);
    for &h in elem_handles {
        let len = resolve_len(ctx, h).ok_or_else(|| "invalid Json element".to_string())?;
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| "encoded value exceeds codec byte limit".to_string())?;
        if total_bytes > max_bytes {
            return Err("encoded value exceeds codec byte limit".into());
        }
    }
    let mut s = String::with_capacity(total_bytes);
    s.push('[');
    for (i, &h) in elem_handles.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let sub = resolve_raw(ctx, h).ok_or_else(|| "invalid Json element".to_string())?;
        s.push_str(sub);
    }
    s.push(']');
    JsonTapeDoc::parse_canonical(&s)
}

pub(in crate::cranelift_jit) fn build_object_doc(
    ctx: &JitContext,
    mut pairs: Vec<(&str, u64)>,
) -> Result<Arc<JsonTapeDoc>, String> {
    let max_bytes = celc_mir::codecs::max_codec_bytes();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();
    if pairs.len().saturating_add(1) > max_nodes {
        return Err("JSON exceeds configured depth or node limit".into());
    }
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    for w in pairs.windows(2) {
        if w[0].0 == w[1].0 {
            return Err("duplicate JSON object key".into());
        }
    }
    let mut s = String::with_capacity(2 + pairs.len() * 8);
    s.push('{');
    for (i, (k, vh)) in pairs.iter().enumerate() {
        if i > 0 {
            if s.len() + 1 > max_bytes {
                return Err("encoded value exceeds codec byte limit".into());
            }
            s.push(',');
        }
        let _ = write_escaped_json_str(k, &mut s, max_bytes)?;
        if s.len() + 1 > max_bytes {
            return Err("encoded value exceeds codec byte limit".into());
        }
        s.push(':');
        let sub = resolve_raw(ctx, *vh).ok_or_else(|| "invalid Json value".to_string())?;
        if s.len().saturating_add(sub.len()) > max_bytes {
            return Err("encoded value exceeds codec byte limit".into());
        }
        s.push_str(sub);
    }
    if s.len() + 1 > max_bytes {
        return Err("encoded value exceeds codec byte limit".into());
    }
    s.push('}');
    JsonTapeDoc::parse_canonical(&s)
}

#[inline]
pub(in crate::cranelift_jit) fn resolve_raw<'a>(ctx: &'a JitContext, handle: u64) -> Option<&'a str> {
    let (doc, node) = ctx.jsons.get_node(handle)?;
    doc.raw.get(node.start as usize..node.end as usize)
}

#[inline]
pub(in crate::cranelift_jit) fn resolve_len(ctx: &JitContext, handle: u64) -> Option<usize> {
    let (_, node) = ctx.jsons.get_node(handle)?;
    Some((node.end - node.start) as usize)
}

#[inline]
pub(in crate::cranelift_jit) fn get_field(ctx: &JitContext, handle: u64, key: &str) -> Option<Option<u64>> {
    let (doc_id, node_idx) = unpack_json_handle(handle);
    let doc = ctx.jsons.get_doc(doc_id)?;
    let node = doc.nodes.get(node_idx)?;
    match node.kind {
        JsonNodeKind::Object => {
            let start = node.children_off as usize;
            let entries = doc.obj_entries.get(start..start + node.count as usize)?;
            match entries.binary_search_by(|e| e.key.as_ref().cmp(key)) {
                Ok(pos) => Some(Some(pack_json_handle(doc_id as u32, entries[pos].val_node))),
                Err(_) => Some(None),
            }
        }
        JsonNodeKind::RawFallback => {
            let raw = doc.raw.get(node.start as usize..node.end as usize)?;
            if celc_mir::codecs::json_get_raw(raw, key).is_some() {
                None
            } else {
                Some(None)
            }
        }
        _ => Some(None),
    }
}

#[inline]
pub(in crate::cranelift_jit) fn at_index(ctx: &JitContext, handle: u64, index: u64) -> Option<Option<u64>> {
    let (doc_id, node_idx) = unpack_json_handle(handle);
    let doc = ctx.jsons.get_doc(doc_id)?;
    let node = doc.nodes.get(node_idx)?;
    match node.kind {
        JsonNodeKind::Array => {
            let idx = usize::try_from(index).ok();
            let Some(i) = idx.filter(|&i| i < node.count as usize) else {
                return Some(None);
            };
            let child_node = *doc.arr_children.get(node.children_off as usize + i)?;
            Some(Some(pack_json_handle(doc_id as u32, child_node)))
        }
        JsonNodeKind::RawFallback => None,
        _ => Some(None),
    }
}

pub(super) extern "C" fn jit_json_eq(ctx: *mut JitContext, left: u64, right: u64) -> u8 {
    if left == right {
        return 1;
    }
    let ctx = unsafe { &*ctx };
    match (resolve_raw(ctx, left), resolve_raw(ctx, right)) {
        (Some(a), Some(b)) => u8::from(a == b),
        _ => 0,
    }
}
