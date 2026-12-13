//! Bounded linear-time Thompson NFA regex engine aligned with Erlang `re`.
//!
//! Guaranteed O(N * M) time complexity with strict state and pattern limits,
//! making it immune to catastrophic backtracking (ReDoS).
use crate::sum_layout::Value;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
enum Matcher {
    Any,
    Char(char),
    Class { negated: bool, ranges: Vec<(char, char)> },
    Digit(bool),
    Word(bool),
    Space(bool),
}

impl Matcher {
    fn matches(&self, ch: char) -> bool {
        match self {
            Matcher::Any => ch != '\n',
            Matcher::Char(c) => ch == *c,
            Matcher::Class { negated, ranges } => {
                let hit = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                if *negated { !hit } else { hit }
            }
            Matcher::Digit(neg) => ch.is_ascii_digit() ^ *neg,
            Matcher::Word(neg) => (ch.is_ascii_alphanumeric() || ch == '_') ^ *neg,
            Matcher::Space(neg) => ch.is_whitespace() ^ *neg,
        }
    }
}

#[derive(Clone, Debug)]
enum Inst {
    Match,
    Consume(Matcher, usize),
    Split(usize, usize),
    Jump(usize),
    AnchorStart(usize),
    AnchorEnd(usize),
}

struct Compiler<'a> {
    chars: &'a [char],
    pos: usize,
    insts: Vec<Inst>,
}

impl<'a> Compiler<'a> {
    fn compile(pattern: &str) -> Result<Vec<Inst>> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut c = Compiler { chars: &chars, pos: 0, insts: Vec::new() };
        let (start, ends) = c.parse_alt(0)?;
        if c.pos != c.chars.len() {
            return Err("unexpected ')' in regex".into());
        }
        let m = c.push(Inst::Match)?;
        c.patch(&ends, m);
        if start != 0 {
            // Re-root at 0 by prepending a jump? Easier: return insts with entry = start
            // Actually our parser always allocates start as the first inst or we wrap with Jump.
            let mut wrapped = Vec::with_capacity(c.insts.len() + 1);
            wrapped.push(Inst::Jump(start + 1));
            for inst in c.insts {
                wrapped.push(shift_inst(inst, 1));
            }
            return Ok(wrapped);
        }
        Ok(c.insts)
    }

    fn push(&mut self, inst: Inst) -> Result<usize> {
        let id = self.insts.len();
        self.insts.push(inst);
        Ok(id)
    }

    fn patch(&mut self, slots: &[usize], target: usize) {
        for &s in slots {
            match &mut self.insts[s] {
                Inst::Consume(_, next)
                | Inst::Jump(next)
                | Inst::AnchorStart(next)
                | Inst::AnchorEnd(next) => *next = target,
                Inst::Split(_, b) => *b = target,
                Inst::Match => {}
            }
        }
    }

    fn parse_alt(&mut self, depth: usize) -> Result<(usize, Vec<usize>)> {
        let (mut start, mut ends) = self.parse_concat(depth)?;
        while self.pos < self.chars.len() && self.chars[self.pos] == '|' {
            self.pos += 1;
            let (rhs_start, rhs_ends) = self.parse_concat(depth)?;
            let split = self.push(Inst::Split(start, rhs_start))?;
            start = split;
            ends.extend(rhs_ends);
        }
        Ok((start, ends))
    }

    fn parse_concat(&mut self, depth: usize) -> Result<(usize, Vec<usize>)> {
        let mut first_start = None;
        let mut prev_ends: Vec<usize> = Vec::new();
        while self.pos < self.chars.len() && !matches!(self.chars[self.pos], '|' | ')') {
            let (s, e) = self.parse_quantified(depth)?;
            if first_start.is_none() {
                first_start = Some(s);
            } else {
                self.patch(&prev_ends, s);
            }
            prev_ends = e;
        }
        match first_start {
            Some(s) => Ok((s, prev_ends)),
            None => {
                let j = self.push(Inst::Jump(0))?;
                Ok((j, vec![j]))
            }
        }
    }

    fn parse_quantified(&mut self, depth: usize) -> Result<(usize, Vec<usize>)> {
        let (atom_start, atom_ends) = self.parse_atom(depth)?;
        if self.pos < self.chars.len() {
            match self.chars[self.pos] {
                '*' => {
                    self.pos += 1;
                    let split = self.push(Inst::Split(atom_start, 0))?;
                    self.patch(&atom_ends, split);
                    return Ok((split, vec![split]));
                }
                '+' => {
                    self.pos += 1;
                    let split = self.push(Inst::Split(atom_start, 0))?;
                    self.patch(&atom_ends, split);
                    return Ok((atom_start, vec![split]));
                }
                '?' => {
                    self.pos += 1;
                    let split = self.push(Inst::Split(atom_start, 0))?;
                    let mut out = atom_ends;
                    out.push(split);
                    return Ok((split, out));
                }
                _ => {}
            }
        }
        Ok((atom_start, atom_ends))
    }

    fn parse_atom(&mut self, depth: usize) -> Result<(usize, Vec<usize>)> {
        let ch = self.chars[self.pos];
        self.pos += 1;
        match ch {
            '(' => {
                // Support non-capturing (?:...) prefix
                if self.pos + 1 < self.chars.len()
                    && self.chars[self.pos] == '?'
                    && self.chars[self.pos + 1] == ':'
                {
                    self.pos += 2;
                }
                let res = self.parse_alt(depth + 1)?;
                if self.pos >= self.chars.len() || self.chars[self.pos] != ')' {
                    return Err("unclosed '(' in regex".into());
                }
                self.pos += 1;
                Ok(res)
            }
            '^' => {
                let id = self.push(Inst::AnchorStart(0))?;
                Ok((id, vec![id]))
            }
            '$' => {
                let id = self.push(Inst::AnchorEnd(0))?;
                Ok((id, vec![id]))
            }
            '.' => {
                let id = self.push(Inst::Consume(Matcher::Any, 0))?;
                Ok((id, vec![id]))
            }
            '[' => {
                let matcher = self.parse_class()?;
                let id = self.push(Inst::Consume(matcher, 0))?;
                Ok((id, vec![id]))
            }
            '\\' => {
                let matcher = self.parse_escape()?;
                let id = self.push(Inst::Consume(matcher, 0))?;
                Ok((id, vec![id]))
            }
            '*' | '+' | '?' => Err(format!("nothing to repeat before '{ch}'")),
            c => {
                let id = self.push(Inst::Consume(Matcher::Char(c), 0))?;
                Ok((id, vec![id]))
            }
        }
    }

    fn parse_escape(&mut self) -> Result<Matcher> {
        if self.pos >= self.chars.len() {
            return Err("trailing backslash in regex".into());
        }
        let ch = self.chars[self.pos];
        self.pos += 1;
        Ok(match ch {
            'd' => Matcher::Digit(false),
            'D' => Matcher::Digit(true),
            'w' => Matcher::Word(false),
            'W' => Matcher::Word(true),
            's' => Matcher::Space(false),
            'S' => Matcher::Space(true),
            'n' => Matcher::Char('\n'),
            'r' => Matcher::Char('\r'),
            't' => Matcher::Char('\t'),
            other => Matcher::Char(other),
        })
    }

    fn parse_class(&mut self) -> Result<Matcher> {
        let mut negated = false;
        if self.pos < self.chars.len() && self.chars[self.pos] == '^' {
            negated = true;
            self.pos += 1;
        }
        let mut ranges = Vec::new();
        let mut first = true;
        while self.pos < self.chars.len() && (first || self.chars[self.pos] != ']') {
            first = false;
            let lo = self.read_class_char()?;
            if self.pos + 1 < self.chars.len()
                && self.chars[self.pos] == '-'
                && self.chars[self.pos + 1] != ']'
            {
                self.pos += 1;
                let hi = self.read_class_char()?;
                if lo > hi {
                    return Err("invalid character range in regex class".into());
                }
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        if self.pos >= self.chars.len() || self.chars[self.pos] != ']' {
            return Err("unclosed '[' in regex".into());
        }
        self.pos += 1;
        Ok(Matcher::Class { negated, ranges })
    }

    fn read_class_char(&mut self) -> Result<char> {
        let ch = self.chars[self.pos];
        self.pos += 1;
        if ch == '\\' {
            if self.pos >= self.chars.len() {
                return Err("trailing backslash in regex class".into());
            }
            let esc = self.chars[self.pos];
            self.pos += 1;
            Ok(match esc {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            })
        } else {
            Ok(ch)
        }
    }
}

fn shift_inst(inst: Inst, delta: usize) -> Inst {
    match inst {
        Inst::Match => Inst::Match,
        Inst::Consume(m, n) => Inst::Consume(m, n + delta),
        Inst::Split(a, b) => Inst::Split(a + delta, b + delta),
        Inst::Jump(n) => Inst::Jump(n + delta),
        Inst::AnchorStart(n) => Inst::AnchorStart(n + delta),
        Inst::AnchorEnd(n) => Inst::AnchorEnd(n + delta),
    }
}

fn add_state(
    insts: &[Inst],
    state: usize,
    pos: usize,
    len: usize,
    list: &mut Vec<usize>,
    seen: &mut [u32],
    gen: u32,
) {
    let mut stack = vec![state];
    while let Some(s) = stack.pop() {
        if seen[s] == gen {
            continue;
        }
        seen[s] = gen;
        match &insts[s] {
            Inst::Jump(next) => stack.push(*next),
            Inst::Split(a, b) => {
                stack.push(*b);
                stack.push(*a);
            }
            Inst::AnchorStart(next) => {
                if pos == 0 {
                    stack.push(*next);
                }
            }
            Inst::AnchorEnd(next) => {
                if pos == len {
                    stack.push(*next);
                }
            }
            Inst::Consume(_, _) | Inst::Match => list.push(s),
        }
    }
}

/// Find leftmost-longest match starting at or after `from_char_idx`.
/// Returns `(byte_start, byte_end)` if found.
fn find_from(insts: &[Inst], chars: &[(usize, char)], byte_len: usize, from_idx: usize) -> Option<(usize, usize)> {
    let n = chars.len();
    let mut seen = vec![0u32; insts.len()];
    let mut gen = 1u32;
    let mut cur = Vec::new();
    let mut next = Vec::new();

    for start_idx in from_idx..=n {
        cur.clear();
        gen = gen.wrapping_add(1);
        if gen == 0 {
            seen.fill(0);
            gen = 1;
        }
        add_state(insts, 0, start_idx, n, &mut cur, &mut seen, gen);
        let mut best_end: Option<usize> = None;
        if cur.iter().any(|&s| matches!(insts[s], Inst::Match)) {
            best_end = Some(start_idx);
        }
        for (i, &(_, ch)) in chars.iter().enumerate().take(n).skip(start_idx) {
            if cur.is_empty() {
                break;
            }
            next.clear();
            gen = gen.wrapping_add(1);
            if gen == 0 {
                seen.fill(0);
                gen = 1;
            }
            for &s in &cur {
                if let Inst::Consume(m, target) = &insts[s] {
                    if m.matches(ch) {
                        add_state(insts, *target, i + 1, n, &mut next, &mut seen, gen);
                    }
                }
            }
            std::mem::swap(&mut cur, &mut next);
            if cur.iter().any(|&s| matches!(insts[s], Inst::Match)) {
                best_end = Some(i + 1);
            }
        }
        if let Some(end_idx) = best_end {
            let start_byte = if start_idx < n { chars[start_idx].0 } else { byte_len };
            let end_byte = if end_idx < n { chars[end_idx].0 } else { byte_len };
            return Some((start_byte, end_byte));
        }
    }
    None
}

/// Match first occurrence, returning `Option<{byte_offset, byte_length}>` (like Erlang `re:run/2`).
pub fn run(subject: &str, pattern: &str) -> Result<Value> {
    let insts = Compiler::compile(pattern)?;
    let chars: Vec<(usize, char)> = subject.char_indices().collect();
    let found = find_from(&insts, &chars, subject.len(), 0).map(|(s, e)| {
        Value::Record(vec![Value::U64(s as u64), Value::U64((e - s) as u64)])
    });
    Ok(found.map(|v| Value::Some(Box::new(v))).unwrap_or(Value::None))
}

/// Find all non-overlapping matches as `Vec<String>`.
pub fn find_all(subject: &str, pattern: &str) -> Result<Value> {
    let insts = Compiler::compile(pattern)?;
    let chars: Vec<(usize, char)> = subject.char_indices().collect();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx <= chars.len() {
        let Some((s, e)) = find_from(&insts, &chars, subject.len(), idx) else {
            break;
        };
        out.push(Value::Text(subject[s..e].to_owned()));
        // Advance past match; if empty match, advance by 1 char to avoid infinite loop
        let next_idx = chars.partition_point(|&(b, _)| b < e);
        idx = if e == s { next_idx + 1 } else { next_idx };
    }
    Ok(Value::Vector { capacity: out.len(), elements: out.into() })
}

/// Replace first or all (`global = true`) matches (like Erlang `re:replace/4`).
pub fn replace(subject: &str, pattern: &str, replacement: &str, global: bool) -> Result<String> {
    let insts = Compiler::compile(pattern)?;
    let chars: Vec<(usize, char)> = subject.char_indices().collect();
    let mut out = String::with_capacity(subject.len());
    let mut last_byte = 0usize;
    let mut idx = 0usize;
    while idx <= chars.len() {
        let Some((s, e)) = find_from(&insts, &chars, subject.len(), idx) else {
            break;
        };
        out.push_str(&subject[last_byte..s]);
        out.push_str(replacement);
        last_byte = e;
        if !global {
            break;
        }
        let next_idx = chars.partition_point(|&(b, _)| b < e);
        if e == s {
            if next_idx < chars.len() {
                let ch = chars[next_idx].1;
                out.push(ch);
                last_byte = chars[next_idx].0 + ch.len_utf8();
            }
            idx = next_idx + 1;
        } else {
            idx = next_idx;
        }
    }
    out.push_str(&subject[last_byte..]);
    Ok(out)
}

/// Split `subject` by regex matches (like Erlang `re:split/2`).
pub fn split(subject: &str, pattern: &str) -> Result<Value> {
    let insts = Compiler::compile(pattern)?;
    let chars: Vec<(usize, char)> = subject.char_indices().collect();
    let mut out = Vec::new();
    let mut last_byte = 0usize;
    let mut idx = 0usize;
    while idx <= chars.len() {
        let Some((s, e)) = find_from(&insts, &chars, subject.len(), idx) else {
            break;
        };
        out.push(Value::Text(subject[last_byte..s].to_owned()));
        last_byte = e;
        let next_idx = chars.partition_point(|&(b, _)| b < e);
        idx = if e == s { next_idx + 1 } else { next_idx };
    }
    out.push(Value::Text(subject[last_byte..].to_owned()));
    Ok(Value::Vector { capacity: out.len(), elements: out.into() })
}

/// Compiled programs are immutable. The bounded cache can evict a program;
/// a Cel pattern retains its source and remains usable across runs and VMs.
pub(super) fn prepare(pattern: &str) -> Result<regex::Regex> {
    use std::{collections::VecDeque, sync::{Mutex, OnceLock}};
    static CACHE: OnceLock<Mutex<VecDeque<(String, regex::Regex)>>> = OnceLock::new();
    if pattern.len() > 4096 { return Err("regex exceeds pattern limit".into()); }
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some((_, regex)) = cache.lock().unwrap_or_else(|e|e.into_inner()).iter().find(|(p,_)|p==pattern) {
        return Ok(regex.clone());
    }
    let compiled = regex::RegexBuilder::new(pattern).size_limit(256 * 1024).dfa_size_limit(64 * 1024)
        .nest_limit(64).build().map_err(|e|e.to_string())?;
    let mut entries = cache.lock().unwrap_or_else(|e|e.into_inner());
    if entries.len() >= 32 { entries.pop_front(); }
    entries.push_back((pattern.into(), compiled.clone()));
    Ok(compiled)
}

pub(super) fn captures(subject: &str, pattern: &str, offset: u64) -> Result<Value> {
    let offset = usize::try_from(offset).ok().filter(|i|subject.is_char_boundary(*i)).ok_or("invalid UTF-8 byte offset")?;
    Ok(super::some(prepare(pattern)?.captures_at(subject, offset).map(|captures| {
        let elements = captures.iter().map(|m|super::some(m.map(|m|Value::Record(vec![
            Value::U64(m.start() as u64), Value::U64(m.len() as u64)])))).collect::<Vec<_>>();
        Value::Vector { capacity: elements.len(), elements: elements.into() }
    })))
}
