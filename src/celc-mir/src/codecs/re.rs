//! Bounded linear-time regex engine aligned with Erlang `re`.
//!
//! Backed by `regex::Regex` with strict pattern/size/DFA/nesting limits (guaranteed
//! linear-time O(N * M), immune to catastrophic backtracking / ReDoS) and a bounded
//! thread-local + shared compiled-program cache.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use crate::sum_layout::Value;

type Result<T> = std::result::Result<T, String>;

const MAX_PATTERN_BYTES: usize = 4096;
const TLS_CACHE_CAP: usize = 64;
const GLOBAL_CACHE_CAP: usize = 512;

thread_local! {
    static TLS_CACHE: RefCell<VecDeque<(String, regex::Regex)>> = const { RefCell::new(VecDeque::new()) };
}

fn with_compiled<T>(pattern: &str, f: impl FnOnce(&regex::Regex) -> T) -> Result<T> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err("regex exceeds pattern limit".into());
    }
    let mut f = Some(f);
    let tls_res = TLS_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|(p, _)| p == pattern) {
            let res = (f.take().unwrap())(&cache[pos].1);
            if pos + 1 < cache.len() {
                if let Some(entry) = cache.remove(pos) {
                    cache.push_back(entry);
                }
            }
            Some(res)
        } else {
            None
        }
    });
    if let Some(res) = tls_res {
        return Ok(res);
    }

    static GLOBAL_CACHE: OnceLock<Mutex<VecDeque<(String, regex::Regex)>>> = OnceLock::new();
    let global = GLOBAL_CACHE.get_or_init(Mutex::default);
    let global_hit = {
        let guard = global.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().find(|(p, _)| p == pattern).map(|(_, r)| r.clone())
    };
    let compiled = if let Some(re) = global_hit {
        re
    } else {
        let built = regex::RegexBuilder::new(pattern)
            .size_limit(256 * 1024)
            .dfa_size_limit(64 * 1024)
            .nest_limit(64)
            .build()
            .map_err(|e| e.to_string())?;
        let mut entries = global.lock().unwrap_or_else(|e| e.into_inner());
        if !entries.iter().any(|(p, _)| p == pattern) {
            if entries.len() >= GLOBAL_CACHE_CAP {
                entries.pop_front();
            }
            entries.push_back((pattern.into(), built.clone()));
        }
        built
    };

    let out = (f.take().unwrap())(&compiled);
    TLS_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if !cache.iter().any(|(p, _)| p == pattern) {
            if cache.len() >= TLS_CACHE_CAP {
                cache.pop_front();
            }
            cache.push_back((pattern.into(), compiled));
        }
    });
    Ok(out)
}

/// Compiled programs are immutable. The bounded cache can evict a program;
/// a Cel pattern retains its source and remains usable across runs and VMs.
pub(super) fn prepare(pattern: &str) -> Result<regex::Regex> {
    with_compiled(pattern, |re| re.clone())
}

/// Match first occurrence, returning `Option<{byte_offset, byte_length}>` (like Erlang `re:run/2`).
pub fn run(subject: &str, pattern: &str) -> Result<Value> {
    with_compiled(pattern, |re| {
        let found = re.find(subject).map(|m| {
            Value::Record(vec![Value::U64(m.start() as u64), Value::U64(m.len() as u64)])
        });
        found.map(|v| Value::Some(Box::new(v))).unwrap_or(Value::None)
    })
}

/// Find all non-overlapping matches as `Vec<String>`.
pub fn find_all(subject: &str, pattern: &str) -> Result<Value> {
    with_compiled(pattern, |re| {
        let out: Vec<Value> = re.find_iter(subject).map(|m| Value::Text(m.as_str().to_owned())).collect();
        Value::Vector { capacity: out.len(), elements: out.into() }
    })
}

/// Replace first or all (`global = true`) matches literally (like Erlang `re:replace/4`).
/// Uses `find` / `find_iter` directly to bypass capture-group overhead.
pub fn replace(subject: &str, pattern: &str, replacement: &str, global: bool) -> Result<String> {
    with_compiled(pattern, |re| {
        if !global {
            return match re.find(subject) {
                Some(m) => {
                    let mut out = String::with_capacity(subject.len() - m.len() + replacement.len());
                    out.push_str(&subject[..m.start()]);
                    out.push_str(replacement);
                    out.push_str(&subject[m.end()..]);
                    out
                }
                None => subject.to_owned(),
            };
        }
        let mut out = String::with_capacity(subject.len());
        let mut last = 0usize;
        for m in re.find_iter(subject) {
            out.push_str(&subject[last..m.start()]);
            out.push_str(replacement);
            last = m.end();
        }
        if last == 0 {
            return subject.to_owned();
        }
        out.push_str(&subject[last..]);
        out
    })
}

/// Split `subject` by regex matches (like Erlang `re:split/2`).
pub fn split(subject: &str, pattern: &str) -> Result<Value> {
    with_compiled(pattern, |re| {
        let out: Vec<Value> = re.split(subject).map(|s| Value::Text(s.to_owned())).collect();
        Value::Vector { capacity: out.len(), elements: out.into() }
    })
}

pub(super) fn captures(subject: &str, pattern: &str, offset: u64) -> Result<Value> {
    let offset = usize::try_from(offset)
        .ok()
        .filter(|i| subject.is_char_boundary(*i))
        .ok_or("invalid UTF-8 byte offset")?;
    with_compiled(pattern, |re| {
        super::some(re.captures_at(subject, offset).map(|captures| {
            let elements = captures
                .iter()
                .map(|m| {
                    super::some(m.map(|m| {
                        Value::Record(vec![Value::U64(m.start() as u64), Value::U64(m.len() as u64)])
                    }))
                })
                .collect::<Vec<_>>();
            Value::Vector { capacity: elements.len(), elements: elements.into() }
        }))
    })
}
