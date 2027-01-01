//! Precompiled binary search patterns (`binary::Cp`, analogous to Erlang `binary:cp()`).
//!
//! - Single 1-byte pattern: SIMD `memchr::memchr`.
//! - Single multi-byte pattern: prebuilt `memchr::memmem::Finder<'static>` (Two-Way + SIMD rare-byte pair,
//!   eliminating per-call skip-table/finder construction overhead).
//! - Multi-pattern list (`2..=256` patterns): dense `u16` Aho-Corasick DFA with 1..3-byte SIMD
//!   `memchr`/`memchr2`/`memchr3` root prefiltering + L1-resident root-skip fast loop, enforcing
//!   Erlang's exact leftmost-start, longest-at-same-start tie-breaking rule in a single forward pass.

use memchr::memmem::Finder;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, OnceLock, RwLock};

type Result<T> = std::result::Result<T, String>;

pub const MAX_CP_PATTERNS: usize = 256;
pub const MAX_CP_TOTAL_BYTES: usize = 4096;
const GLOBAL_CP_CAP: usize = 4096;

#[derive(Default)]
struct FnvHasher(u64);

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
}

type FastBuildHasher = BuildHasherDefault<FnvHasher>;

#[derive(Clone, Copy)]
enum RootPrefilter {
    None,
    Byte1(u8),
    Byte2(u8, u8),
    Byte3(u8, u8, u8),
}

#[derive(Clone, Copy, Default)]
struct AcStateMeta {
    depth: u16,
    max_out_len: u16,
    has_child: bool,
}

struct MultiAc {
    trans: Box<[[u16; 256]]>,
    meta: Box<[AcStateMeta]>,
    prefilter: RootPrefilter,
}

impl MultiAc {
    fn build(patterns: &[Vec<u8>]) -> Self {
        let total_cap: usize = patterns.iter().map(Vec::len).sum::<usize>() + 1;
        let mut trans = Vec::with_capacity(total_cap);
        let mut meta = Vec::with_capacity(total_cap);
        trans.push([0u16; 256]);
        meta.push(AcStateMeta::default());

        let mut start_bytes: Vec<u8> = Vec::with_capacity(4);
        for pat in patterns {
            if !start_bytes.contains(&pat[0]) && start_bytes.len() <= 4 {
                start_bytes.push(pat[0]);
            }
            let mut cur = 0usize;
            for (d, &b) in pat.iter().enumerate() {
                meta[cur].has_child = true;
                let nxt = trans[cur][b as usize] as usize;
                if nxt != 0 {
                    cur = nxt;
                } else {
                    let id = trans.len();
                    trans.push([0u16; 256]);
                    meta.push(AcStateMeta {
                        depth: (d + 1) as u16,
                        max_out_len: 0,
                        has_child: false,
                    });
                    trans[cur][b as usize] = id as u16;
                    cur = id;
                }
            }
            let plen = pat.len() as u16;
            if plen > meta[cur].max_out_len {
                meta[cur].max_out_len = plen;
            }
        }

        let mut fail = vec![0u16; trans.len()];
        let mut queue = VecDeque::with_capacity(trans.len());
        for &child_u16 in &trans[0] {
            let child = child_u16 as usize;
            if child != 0 {
                fail[child] = 0;
                queue.push_back(child);
            }
        }

        while let Some(u) = queue.pop_front() {
            let f = fail[u] as usize;
            if meta[f].max_out_len > meta[u].max_out_len {
                meta[u].max_out_len = meta[f].max_out_len;
            }
            for b in 0..256usize {
                let v = trans[u][b] as usize;
                let fb = trans[f][b];
                if v != 0 {
                    fail[v] = fb;
                    queue.push_back(v);
                } else {
                    trans[u][b] = fb;
                }
            }
        }

        let prefilter = match start_bytes.as_slice() {
            [b0] => RootPrefilter::Byte1(*b0),
            [b0, b1] => RootPrefilter::Byte2(*b0, *b1),
            [b0, b1, b2] => RootPrefilter::Byte3(*b0, *b1, *b2),
            _ => RootPrefilter::None,
        };

        Self {
            trans: trans.into_boxed_slice(),
            meta: meta.into_boxed_slice(),
            prefilter,
        }
    }

    /// Find the leftmost match in `hay`, breaking same-start ties by longest match.
    #[inline(always)]
    fn find_first(&self, hay: &[u8]) -> Option<(usize, usize)> {
        let n = hay.len();
        if n == 0 {
            return None;
        }
        let root_row = &self.trans[0];
        let trans_slice = &*self.trans;
        let meta_slice = &*self.meta;
        let mut state: usize = 0;
        let mut best: Option<(usize, usize)> = None;
        let mut i: usize = 0;

        while i < n {
            if state == 0 && best.is_none() {
                match self.prefilter {
                    RootPrefilter::Byte1(b0) => {
                        i += memchr::memchr(b0, &hay[i..])?;
                    }
                    RootPrefilter::Byte2(b0, b1) => {
                        i += memchr::memchr2(b0, b1, &hay[i..])?;
                    }
                    RootPrefilter::Byte3(b0, b1, b2) => {
                        // Fast 4-byte local check before paying external SIMD call setup when start bytes are dense
                        let mut hit = false;
                        let quick_end = (i + 8).min(n);
                        while i < quick_end {
                            let s = root_row[hay[i] as usize] as usize;
                            if s != 0 {
                                i += 1;
                                state = s;
                                hit = true;
                                break;
                            }
                            i += 1;
                        }
                        if hit {
                            let st_meta = meta_slice[state];
                            if st_meta.max_out_len != 0 {
                                let mlen = st_meta.max_out_len as usize;
                                let mstart = i - mlen;
                                best = Some((mstart, mlen));
                                if !st_meta.has_child {
                                    return best;
                                }
                            }
                            continue;
                        }
                        if i >= n {
                            return None;
                        }
                        i += memchr::memchr3(b0, b1, b2, &hay[i..])?;
                    }
                    RootPrefilter::None => {
                        // Tight L1-resident 512-byte root table loop (4x unrolled) skipping all non-prefix bytes!
                        while i + 4 <= n {
                            let s0 = root_row[hay[i] as usize];
                            if s0 != 0 {
                                state = s0 as usize;
                                i += 1;
                                break;
                            }
                            let s1 = root_row[hay[i + 1] as usize];
                            if s1 != 0 {
                                state = s1 as usize;
                                i += 2;
                                break;
                            }
                            let s2 = root_row[hay[i + 2] as usize];
                            if s2 != 0 {
                                state = s2 as usize;
                                i += 3;
                                break;
                            }
                            let s3 = root_row[hay[i + 3] as usize];
                            if s3 != 0 {
                                state = s3 as usize;
                                i += 4;
                                break;
                            }
                            i += 4;
                        }
                        if state == 0 {
                            while i < n {
                                let s = root_row[hay[i] as usize];
                                i += 1;
                                if s != 0 {
                                    state = s as usize;
                                    break;
                                }
                            }
                            if state == 0 {
                                return None;
                            }
                        }
                        let st_meta = meta_slice[state];
                        if st_meta.max_out_len != 0 {
                            let mlen = st_meta.max_out_len as usize;
                            let mstart = i - mlen;
                            best = Some((mstart, mlen));
                            if !st_meta.has_child {
                                return best;
                            }
                        }
                        continue;
                    }
                }
            }
            let b = hay[i] as usize;
            i += 1;
            state = trans_slice[state][b] as usize;
            if state == 0 {
                if best.is_some() {
                    return best;
                }
                continue;
            }
            let st_meta = meta_slice[state];
            if st_meta.max_out_len != 0 {
                let mlen = st_meta.max_out_len as usize;
                let mstart = i - mlen;
                match best {
                    None => best = Some((mstart, mlen)),
                    Some((bs, bl)) => {
                        if mstart < bs || (mstart == bs && mlen > bl) {
                            best = Some((mstart, mlen));
                        }
                    }
                }
            }
            if let Some((bs, _)) = best {
                let earliest_in_flight = i - (st_meta.depth as usize);
                if earliest_in_flight > bs || (!st_meta.has_child && earliest_in_flight >= bs) {
                    return best;
                }
            }
        }
        best
    }
    /// Stream all non-overlapping leftmost-longest matches across `hay` in a single continuous pass,
    /// keeping aligned SIMD `memchr*_iter` state warm across matches without per-line subslice setup.
    #[inline]
    fn for_each_match(
        &self,
        hay: &[u8],
        mut on_match: impl FnMut(usize, usize) -> Result<()>,
    ) -> Result<()> {
        let n = hay.len();
        if n == 0 {
            return Ok(());
        }
        let root_row = &self.trans[0];
        let trans_slice = &*self.trans;
        let meta_slice = &*self.meta;

        let mut it1 = match self.prefilter {
            RootPrefilter::Byte1(b0) => Some(memchr::memchr_iter(b0, hay)),
            _ => None,
        };
        let mut it2 = match self.prefilter {
            RootPrefilter::Byte2(b0, b1) => Some(memchr::memchr2_iter(b0, b1, hay)),
            _ => None,
        };
        let mut it3 = match self.prefilter {
            RootPrefilter::Byte3(b0, b1, b2) => Some(memchr::memchr3_iter(b0, b1, b2, hay)),
            _ => None,
        };

        let mut base: usize = 0;
        while base < n {
            let mut i = base;
            let mut state: usize = 0;
            let mut best: Option<(usize, usize)> = None;

            while i < n {
                if state == 0 && best.is_none() {
                    if let Some(ref mut iter) = it1 {
                        let mut found_pos = None;
                        for pos in iter.by_ref() {
                            if pos >= i {
                                found_pos = Some(pos);
                                break;
                            }
                        }
                        match found_pos {
                            Some(pos) => i = pos,
                            None => return Ok(()),
                        }
                    } else if let Some(ref mut iter) = it2 {
                        let mut found_pos = None;
                        for pos in iter.by_ref() {
                            if pos >= i {
                                found_pos = Some(pos);
                                break;
                            }
                        }
                        match found_pos {
                            Some(pos) => i = pos,
                            None => return Ok(()),
                        }
                    } else if let Some(ref mut iter) = it3 {
                        let mut found_pos = None;
                        for pos in iter.by_ref() {
                            if pos >= i {
                                found_pos = Some(pos);
                                break;
                            }
                        }
                        match found_pos {
                            Some(pos) => i = pos,
                            None => return Ok(()),
                        }
                    } else {
                        while i + 4 <= n {
                            let s0 = root_row[hay[i] as usize];
                            if s0 != 0 {
                                state = s0 as usize;
                                i += 1;
                                break;
                            }
                            let s1 = root_row[hay[i + 1] as usize];
                            if s1 != 0 {
                                state = s1 as usize;
                                i += 2;
                                break;
                            }
                            let s2 = root_row[hay[i + 2] as usize];
                            if s2 != 0 {
                                state = s2 as usize;
                                i += 3;
                                break;
                            }
                            let s3 = root_row[hay[i + 3] as usize];
                            if s3 != 0 {
                                state = s3 as usize;
                                i += 4;
                                break;
                            }
                            i += 4;
                        }
                        if state == 0 {
                            while i < n {
                                let s = root_row[hay[i] as usize];
                                i += 1;
                                if s != 0 {
                                    state = s as usize;
                                    break;
                                }
                            }
                            if state == 0 {
                                return Ok(());
                            }
                        }
                        let st_meta = meta_slice[state];
                        if st_meta.max_out_len != 0 {
                            let mlen = st_meta.max_out_len as usize;
                            let mstart = i - mlen;
                            best = Some((mstart, mlen));
                            if !st_meta.has_child {
                                break;
                            }
                        }
                        continue;
                    }
                }
                let b = hay[i] as usize;
                i += 1;
                state = trans_slice[state][b] as usize;
                if state == 0 {
                    if best.is_some() {
                        break;
                    }
                    continue;
                }
                let st_meta = meta_slice[state];
                if st_meta.max_out_len != 0 {
                    let mlen = st_meta.max_out_len as usize;
                    let mstart = i - mlen;
                    match best {
                        None => best = Some((mstart, mlen)),
                        Some((bs, bl)) => {
                            if mstart < bs || (mstart == bs && mlen > bl) {
                                best = Some((mstart, mlen));
                            }
                        }
                    }
                }
                if let Some((bs, _)) = best {
                    let earliest_in_flight = i - (st_meta.depth as usize);
                    if earliest_in_flight > bs || (!st_meta.has_child && earliest_in_flight >= bs)
                    {
                        break;
                    }
                }
            }

            match best {
                Some((mstart, mlen)) => {
                    on_match(mstart, mlen)?;
                    base = mstart + mlen;
                }
                None => break,
            }
        }
        Ok(())
    }
}

enum PatternEngine {
    Byte1(u8),
    Single {
        finder: Box<Finder<'static>>,
        len: usize,
    },
    Multi(MultiAc),
}

pub struct CompiledBinPattern {
    engine: PatternEngine,
}

impl CompiledBinPattern {
    pub fn compile(patterns: &[&[u8]]) -> Result<Self> {
        if patterns.is_empty() {
            return Err("binary:compile_pattern requires at least one pattern".into());
        }
        if patterns.len() > MAX_CP_PATTERNS {
            return Err("binary:compile_pattern exceeds 256-pattern limit".into());
        }
        let mut total_bytes = 0usize;
        let mut unique: Vec<Vec<u8>> = Vec::with_capacity(patterns.len());
        for &p in patterns {
            if p.is_empty() {
                return Err("binary:compile_pattern rejects empty binary pattern".into());
            }
            total_bytes = total_bytes.saturating_add(p.len());
            if total_bytes > MAX_CP_TOTAL_BYTES {
                return Err("binary:compile_pattern exceeds 4096 total pattern bytes".into());
            }
            if !unique.iter().any(|u| u.as_slice() == p) {
                unique.push(p.to_vec());
            }
        }
        let engine = if unique.len() == 1 {
            let only = &unique[0];
            if only.len() == 1 {
                PatternEngine::Byte1(only[0])
            } else {
                PatternEngine::Single {
                    finder: Box::new(Finder::new(only).into_owned()),
                    len: only.len(),
                }
            }
        } else {
            PatternEngine::Multi(MultiAc::build(&unique))
        };
        Ok(Self { engine })
    }

    #[inline]
    pub fn find_first(&self, slice: &[u8]) -> Option<(usize, usize)> {
        match &self.engine {
            PatternEngine::Byte1(b) => memchr::memchr(*b, slice).map(|pos| (pos, 1)),
            PatternEngine::Single { finder, len } => finder.find(slice).map(|pos| (pos, *len)),
            PatternEngine::Multi(ac) => ac.find_first(slice),
        }
    }

    pub fn find_all_in_scope(
        &self,
        subject: &[u8],
        scope_pos: usize,
        scope_len: usize,
        max_items: usize,
    ) -> Result<Vec<(u64, u64)>> {
        let end = scope_pos + scope_len;
        let mut out = Vec::new();
        match &self.engine {
            PatternEngine::Byte1(b) => {
                for rel in memchr::memchr_iter(*b, &subject[scope_pos..end]) {
                    if out.len() >= max_items {
                        return Err("too many binary pattern matches".into());
                    }
                    out.push(((scope_pos + rel) as u64, 1));
                }
            }
            PatternEngine::Single { finder, len } => {
                for rel in finder.find_iter(&subject[scope_pos..end]) {
                    if out.len() >= max_items {
                        return Err("too many binary pattern matches".into());
                    }
                    out.push(((scope_pos + rel) as u64, *len as u64));
                }
            }
            PatternEngine::Multi(ac) => {
                ac.for_each_match(&subject[scope_pos..end], |rel, mlen| {
                    if out.len() >= max_items {
                        return Err("too many binary pattern matches".into());
                    }
                    out.push(((scope_pos + rel) as u64, mlen as u64));
                    Ok(())
                })?;
            }
        }
        Ok(out)
    }

    pub fn split_ranges(
        &self,
        subject: &[u8],
        global: bool,
        max_items: usize,
    ) -> Result<Vec<(usize, usize)>> {
        if !global {
            return match self.find_first(subject) {
                Some((pos, mlen)) => Ok(vec![(0, pos), (pos + mlen, subject.len())]),
                None => Ok(vec![(0, subject.len())]),
            };
        }
        let mut out = Vec::new();
        let mut pos = 0usize;
        match &self.engine {
            PatternEngine::Byte1(b) => {
                for hit in memchr::memchr_iter(*b, subject) {
                    if out.len() >= max_items {
                        return Err("too many binary split fragments".into());
                    }
                    out.push((pos, hit));
                    pos = hit + 1;
                }
            }
            PatternEngine::Single { finder, len } => {
                for hit in finder.find_iter(subject) {
                    if out.len() >= max_items {
                        return Err("too many binary split fragments".into());
                    }
                    out.push((pos, hit));
                    pos = hit + *len;
                }
            }
            PatternEngine::Multi(ac) => {
                ac.for_each_match(subject, |abs, mlen| {
                    if out.len() >= max_items {
                        return Err("too many binary split fragments".into());
                    }
                    out.push((pos, abs));
                    pos = abs + mlen;
                    Ok(())
                })?;
            }
        }
        if out.len() >= max_items {
            return Err("too many binary split fragments".into());
        }
        out.push((pos, subject.len()));
        Ok(out)
    }

    pub fn replace_bytes(
        &self,
        subject: &[u8],
        replacement: &[u8],
        global: bool,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        if !global {
            let Some((pos, mlen)) = self.find_first(subject) else {
                return Ok(subject.to_vec());
            };
            let total = subject
                .len()
                .saturating_sub(mlen)
                .checked_add(replacement.len())
                .ok_or_else(|| String::from("replaced binary overflows"))?;
            if total > max_bytes {
                return Err("replaced binary exceeds codec byte limit".into());
            }
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(&subject[..pos]);
            out.extend_from_slice(replacement);
            out.extend_from_slice(&subject[pos + mlen..]);
            return Ok(out);
        }

        let mut out = Vec::with_capacity(subject.len());
        let mut pos = 0usize;
        let append_checked = |out: &mut Vec<u8>, chunk: &[u8]| -> Result<()> {
            let next = out
                .len()
                .checked_add(chunk.len())
                .ok_or_else(|| String::from("replaced binary overflows"))?;
            if next > max_bytes {
                return Err("replaced binary exceeds codec byte limit".into());
            }
            out.extend_from_slice(chunk);
            Ok(())
        };

        match &self.engine {
            PatternEngine::Byte1(b) => {
                for hit in memchr::memchr_iter(*b, subject) {
                    append_checked(&mut out, &subject[pos..hit])?;
                    append_checked(&mut out, replacement)?;
                    pos = hit + 1;
                }
            }
            PatternEngine::Single { finder, len } => {
                for hit in finder.find_iter(subject) {
                    append_checked(&mut out, &subject[pos..hit])?;
                    append_checked(&mut out, replacement)?;
                    pos = hit + *len;
                }
            }
            PatternEngine::Multi(ac) => {
                ac.for_each_match(subject, |abs, mlen| {
                    append_checked(&mut out, &subject[pos..abs])?;
                    append_checked(&mut out, replacement)?;
                    pos = abs + mlen;
                    Ok(())
                })?;
            }
        }
        append_checked(&mut out, &subject[pos..])?;
        Ok(out)
    }
}

const GLOBAL_CP_MAX_BYTES: usize = 32 * 1024 * 1024;
const TLS_FALLBACK_LRU_CAP: usize = 16;

impl CompiledBinPattern {
    fn estimated_heap_bytes(&self) -> usize {
        match &self.engine {
            PatternEngine::Byte1(_) => 64,
            PatternEngine::Single { len, .. } => 128 + *len,
            PatternEngine::Multi(ac) => {
                ac.trans.len() * std::mem::size_of::<[u16; 256]>()
                    + ac.meta.len() * std::mem::size_of::<AcStateMeta>()
                    + 128
            }
        }
    }
}

struct CpIdTable {
    by_id: Vec<Arc<CompiledBinPattern>>,
    by_key: HashMap<Vec<Vec<u8>>, u64, FastBuildHasher>,
    total_bytes: usize,
}

fn cp_table() -> &'static RwLock<CpIdTable> {
    static TABLE: OnceLock<RwLock<CpIdTable>> = OnceLock::new();
    TABLE.get_or_init(|| {
        RwLock::new(CpIdTable {
            by_id: Vec::new(),
            by_key: HashMap::with_hasher(FastBuildHasher::default()),
            total_bytes: 0,
        })
    })
}

type FallbackLruEntry = (Vec<Vec<u8>>, Arc<CompiledBinPattern>);

thread_local! {
    static TLS_CP_SLOTS: RefCell<Vec<Option<Arc<CompiledBinPattern>>>> = const { RefCell::new(Vec::new()) };
    static TLS_FALLBACK_LRU: RefCell<VecDeque<FallbackLruEntry>> = const { RefCell::new(VecDeque::new()) };
}

fn validate_patterns_fast(patterns: &[&[u8]]) -> Result<usize> {
    if patterns.is_empty() {
        return Err("binary:compile_pattern requires a non-empty pattern list".into());
    }
    if patterns.len() > MAX_CP_PATTERNS {
        return Err("binary:compile_pattern exceeds maximum pattern count".into());
    }
    let mut total = 0usize;
    for p in patterns {
        if p.is_empty() {
            return Err("binary:compile_pattern rejects empty pattern binary".into());
        }
        total = total.saturating_add(p.len());
        if total > MAX_CP_TOTAL_BYTES {
            return Err("binary:compile_pattern exceeds maximum total pattern bytes".into());
        }
    }
    Ok(total)
}

pub fn compile_id(patterns: &[&[u8]]) -> Result<u64> {
    let _ = validate_patterns_fast(patterns)?;
    let key: Vec<Vec<u8>> = patterns.iter().map(|p| p.to_vec()).collect();
    {
        let rguard = cp_table().read().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = rguard.by_key.get(&key) {
            return Ok(id);
        }
        if rguard.by_id.len() >= GLOBAL_CP_CAP || rguard.total_bytes >= GLOBAL_CP_MAX_BYTES {
            return Ok(0);
        }
    }
    let compiled = Arc::new(CompiledBinPattern::compile(patterns)?);
    let est_bytes = compiled.estimated_heap_bytes();
    let mut wguard = cp_table().write().unwrap_or_else(|e| e.into_inner());
    if let Some(&id) = wguard.by_key.get(&key) {
        return Ok(id);
    }
    if wguard.by_id.len() >= GLOBAL_CP_CAP
        || wguard.total_bytes.saturating_add(est_bytes) > GLOBAL_CP_MAX_BYTES
    {
        drop(wguard);
        TLS_FALLBACK_LRU.with(|cell| {
            let mut lru = cell.borrow_mut();
            if lru.len() >= TLS_FALLBACK_LRU_CAP {
                lru.pop_back();
            }
            lru.push_front((key, compiled));
        });
        return Ok(0);
    }
    let id = (wguard.by_id.len() + 1) as u64;
    wguard.total_bytes = wguard.total_bytes.saturating_add(est_bytes);
    wguard.by_id.push(Arc::clone(&compiled));
    wguard.by_key.insert(key, id);
    drop(wguard);
    TLS_CP_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let idx = id as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(compiled);
    });
    Ok(id)
}

/// Fast path lookup by `cache_id` alone (returns `None` only if `cache_id` is 0 or unallocated).
#[inline]
pub fn try_with_cached_id<T>(
    cache_id: u64,
    f: impl FnOnce(&CompiledBinPattern) -> T,
) -> Option<T> {
    if cache_id == 0 || (cache_id as usize) > GLOBAL_CP_CAP {
        return None;
    }
    let idx = cache_id as usize;
    let mut f_opt = Some(f);
    let tls_hit = TLS_CP_SLOTS.with(|cell| {
        let slots = cell.borrow();
        slots
            .get(idx)
            .and_then(|opt| opt.as_deref())
            .map(|cp| (f_opt.take().unwrap())(cp))
    });
    if tls_hit.is_some() {
        return tls_hit;
    }
    let arc_cp = {
        let rguard = cp_table().read().unwrap_or_else(|e| e.into_inner());
        rguard.by_id.get(idx - 1).cloned()
    }?;
    let out = (f_opt.take().unwrap())(&arc_cp);
    TLS_CP_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(arc_cp);
    });
    Some(out)
}

pub fn with_compiled_or_fallback<T>(
    cache_id: u64,
    fallback_patterns: &[&[u8]],
    f: impl FnOnce(&CompiledBinPattern) -> Result<T>,
) -> Result<T> {
    let mut f_opt = Some(f);
    if let Some(res) = try_with_cached_id(cache_id, |cp| (f_opt.take().unwrap())(cp)) {
        return res;
    }
    let lru_hit = TLS_FALLBACK_LRU.with(|cell| {
        let mut lru = cell.borrow_mut();
        let pos = lru.iter().position(|(k, _)| {
            k.len() == fallback_patterns.len()
                && k.iter().zip(fallback_patterns.iter()).all(|(a, b)| a.as_slice() == *b)
        })?;
        if pos > 0 {
            let entry = lru.remove(pos).unwrap();
            lru.push_front(entry);
        }
        Some(Arc::clone(&lru[0].1))
    });
    if let Some(cp) = lru_hit {
        return (f_opt.take().unwrap())(&cp);
    }
    let compiled = Arc::new(CompiledBinPattern::compile(fallback_patterns)?);
    let key: Vec<Vec<u8>> = fallback_patterns.iter().map(|p| p.to_vec()).collect();
    TLS_FALLBACK_LRU.with(|cell| {
        let mut lru = cell.borrow_mut();
        if lru.len() >= TLS_FALLBACK_LRU_CAP {
            lru.pop_back();
        }
        lru.push_front((key, Arc::clone(&compiled)));
    });
    (f_opt.take().unwrap())(&compiled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_pattern_aho_corasick_enforces_erlang_leftmost_longest_rules() {
        let cp1 = CompiledBinPattern::compile(&[b"ab", b"abc", b"bc"]).unwrap();
        assert_eq!(cp1.find_first(b"abcde"), Some((0, 3)));

        let cp2 = CompiledBinPattern::compile(&[b"bc", b"abcde"]).unwrap();
        assert_eq!(cp2.find_first(b"abcde"), Some((0, 5)));
        assert_eq!(cp2.find_first(b"abcdx"), Some((1, 2)));

        let crlf_lf = CompiledBinPattern::compile(&[b"\r\n", b"\n"]).unwrap();
        assert_eq!(
            crlf_lf.split_ranges(b"a\r\nb\nc\r\n", true, 1024).unwrap(),
            vec![(0, 1), (3, 4), (5, 6), (8, 8)]
        );
        assert_eq!(
            crlf_lf.replace_bytes(b"a\r\nb\nc", b"|", true, 1024).unwrap(),
            b"a|b|c"
        );
    }

    #[test]
    fn compile_pattern_rejects_empty_list_or_empty_pattern() {
        assert!(CompiledBinPattern::compile(&[]).is_err());
        assert!(CompiledBinPattern::compile(&[b"ok", b""]).is_err());
    }
}
