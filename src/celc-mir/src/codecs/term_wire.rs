//! UCT version 1. Nodes are in preorder. A Map stores an atom node before each value.
//! The host sees plain tokens, so no executor-specific Heap handle crosses this ABI.
use crate::sum_layout::{AtomId, FloatValue, Value, WideValue, MAX_ATOM_BYTES};
use std::collections::{HashMap, HashSet};

const MAGIC: &[u8; 4] = b"UCT\x01";
const DEFAULT_ATOMS: &[&str] = &["nil", "true", "false", "ok", "error", "undefined"];

// Enforce the same arity, ordering, key uniqueness and limits on both paths,
// including direct calls to the token primitives.
struct Container {
    remaining: usize,
    keys: Option<HashSet<AtomId>>,
}
#[derive(Default)]
struct Tree {
    stack: Vec<Container>,
    nodes: usize,
}
impl Tree {
    fn push(&mut self, tag: u8, count: u64, atom: Option<&AtomId>) -> Result<(), String> {
        while self.stack.last().is_some_and(|c| c.remaining == 0) {
            self.stack.pop();
        }
        if let Some(parent) = self.stack.last_mut() {
            if let Some(keys) = &mut parent.keys {
                if parent.remaining % 2 == 0
                    && (tag != 5 || !atom.is_some_and(|key| keys.insert(*key)))
                {
                    return Err("Term Map needs distinct atom keys".into());
                }
            }
            parent.remaining -= 1;
        } else if self.nodes != 0 {
            return Err("trailing Term data".into());
        }
        self.nodes += 1;
        if matches!(tag, 8..=10) {
            let children = count
                .checked_mul(if tag == 10 { 2 } else { 1 })
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("Term container length overflow")?;
            if children != 0 {
                self.stack.push(Container {
                    remaining: children,
                    keys: (tag == 10).then(HashSet::new),
                });
            }
        }
        Ok(())
    }
    fn finish(self) -> Result<(), String> {
        if self.nodes == 0 || self.stack.iter().any(|c| c.remaining != 0) {
            Err("truncated Term tree".into())
        } else {
            Ok(())
        }
    }
}

fn append(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
    out.extend_from_slice(bytes);
    Ok(())
}
pub(super) fn encode(tokens: &[Value]) -> Result<Vec<u8>, String> {
    let mut out = MAGIC.to_vec();
    let mut tree = Tree::default();
    for token in tokens {
        let original = match token {
            Value::Ok(original) => original,
            Value::Err(extra) => {
                let tag = encode_extra(extra, &mut out)?;
                tree.push(tag, 0, None)?;
                continue;
            }
            _ => return Err("expected Term token".into()),
        };
        let Value::Record(fields) = original.as_ref() else {
            return Err("expected Term fields".into());
        };
        let [Value::U64(tag), Value::U64(n), Value::I64(i), Value::Float(FloatValue::F64(bits)), Value::Atom(atom), Value::Text(text), Value::Bytes(bin)] =
            fields.as_slice()
        else {
            return Err("expected typed Term token".into());
        };
        let tag = u8::try_from(*tag).map_err(|_| "invalid Term tag")?;
        tree.push(tag, *n, Some(atom))?;
        append(&mut out, &[tag])?;
        match tag {
            0 => {}
            1 if *n <= 1 => append(&mut out, &[*n as u8])?,
            2 => append(&mut out, &i.to_le_bytes())?,
            3 => append(&mut out, &n.to_le_bytes())?,
            4 => append(&mut out, &bits.to_le_bytes())?,
            5..=7 => {
                let bytes = match tag {
                    5 => atom.as_bytes(),
                    6 => text.as_bytes(),
                    _ => bin,
                };
                if tag == 5 && bytes.len() > MAX_ATOM_BYTES {
                    return Err("Term atom exceeds 255 bytes".into());
                }
                let length = u32::try_from(bytes.len()).map_err(|_| "Term content too large")?;
                append(&mut out, &length.to_le_bytes())?;
                append(&mut out, bytes)?;
            }
            8..=10 => append(&mut out, &(*n as u32).to_le_bytes())?,
            _ => return Err("invalid Term tag or boolean".into()),
        }
    }
    tree.finish()?;
    Ok(out)
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
    let (value, tail) = input.split_at_checked(n).ok_or("truncated Term bytes")?;
    *input = tail;
    Ok(value)
}
fn word<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], String> {
    Ok(take(input, N)?.try_into().unwrap())
}

// Extended tokens use one of two inline tuples. Only the selected payload is written.
// Keeping the tuple alternatives separate fits the Cranelift 16-slot value ABI.
fn encode_extra(extra: &Value, out: &mut Vec<u8>) -> Result<u8, String> {
    use Value::{Char, Float, Wide, I64, U64};
    let (narrow, fields) = match extra {
        Value::Ok(tuple) => (true, tuple.as_ref()),
        Value::Err(tuple) => (false, tuple.as_ref()),
        _ => return Err("expected typed numeric Term token".into()),
    };
    let Value::Record(fields) = fields else {
        return Err("expected numeric Term fields".into());
    };
    let Some(U64(kind)) = fields.first() else {
        return Err("missing numeric Term tag".into());
    };
    let tag = u8::try_from(*kind).map_err(|_| "invalid numeric Term tag")?;
    let slot = match tag {
        11..=16 if narrow && fields.len() == 7 => usize::from(tag - 10),
        17..=20 if !narrow && fields.len() == 5 => usize::from(tag - 16),
        _ => return Err("invalid numeric Term token".into()),
    };
    append(out, &[tag])?;
    let range = "narrow Term integer out of range";
    match (tag, &fields[slot]) {
        (11, I64(n)) => append(out, &i8::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (12, U64(n)) => append(out, &u8::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (13, I64(n)) => append(out, &i16::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (14, U64(n)) => append(out, &u16::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (15, I64(n)) => append(out, &i32::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (16, U64(n)) => append(out, &u32::try_from(*n).map_err(|_| range)?.to_le_bytes())?,
        (17, Wide(WideValue::I128(n))) => append(out, &n.to_le_bytes())?,
        (18, Wide(WideValue::U128(n))) => append(out, &n.to_le_bytes())?,
        (19, Float(FloatValue::F32(bits))) => append(out, &bits.to_le_bytes())?,
        (20, Char(c)) => append(out, &u32::from(*c).to_le_bytes())?,
        _ => return Err("numeric Term payload does not match its tag".into()),
    }
    Ok(tag)
}

fn decode_extra(tag: u8, input: &mut &[u8]) -> Result<Value, String> {
    use Value::{Char, Float, Record, Wide, I64, U64};
    let kind = U64(tag.into());
    let tuple = if tag <= 16 {
        let mut fields = vec![kind, I64(0), U64(0), I64(0), U64(0), I64(0), U64(0)];
        fields[usize::from(tag - 10)] = match tag {
            11 => I64(i8::from_le_bytes(word(input)?).into()),
            12 => U64(u8::from_le_bytes(word(input)?).into()),
            13 => I64(i16::from_le_bytes(word(input)?).into()),
            14 => U64(u16::from_le_bytes(word(input)?).into()),
            15 => I64(i32::from_le_bytes(word(input)?).into()),
            16 => U64(u32::from_le_bytes(word(input)?).into()),
            _ => return Err("invalid narrow Term tag".into()),
        };
        Value::Ok(Box::new(Record(fields)))
    } else {
        let mut fields = vec![
            kind,
            Wide(WideValue::I128(0)),
            Wide(WideValue::U128(0)),
            Float(FloatValue::F32(0)),
            Char('\0'),
        ];
        fields[usize::from(tag - 16)] = match tag {
            17 => Wide(WideValue::I128(i128::from_le_bytes(word(input)?))),
            18 => Wide(WideValue::U128(u128::from_le_bytes(word(input)?))),
            19 => Float(FloatValue::F32(u32::from_le_bytes(word(input)?))),
            20 => Char(
                char::from_u32(u32::from_le_bytes(word(input)?))
                    .ok_or("invalid Unicode scalar in Term char")?,
            ),
            _ => return Err("invalid wide Term tag".into()),
        };
        Value::Err(Box::new(Record(fields)))
    };
    Ok(Value::Err(Box::new(tuple)))
}
pub(super) fn decode(input: &[u8], allowed: &[Value]) -> Result<Value, String> {
    let mut input = input
        .strip_prefix(MAGIC)
        .ok_or("unknown Term format or version")?;
    // Register built-in atom names only once. Subsequent Term decodes
    // assemble their small allow-list directly from Copy identities.
    static DEFAULT_IDS:std::sync::OnceLock<[AtomId;6]>=std::sync::OnceLock::new();
    let defaults=if let Some(ids)=DEFAULT_IDS.get(){*ids}else{
        let ids=[
            AtomId::try_intern("nil").map_err(|e|e.to_string())?,
            AtomId::try_intern("true").map_err(|e|e.to_string())?,
            AtomId::try_intern("false").map_err(|e|e.to_string())?,
            AtomId::try_intern("ok").map_err(|e|e.to_string())?,
            AtomId::try_intern("error").map_err(|e|e.to_string())?,
            AtomId::try_intern("undefined").map_err(|e|e.to_string())?,
        ];
        let _=DEFAULT_IDS.set(ids);
        ids
    };
    let nil=defaults[0];
    let mut atoms:HashMap<&str,AtomId>=HashMap::with_capacity(DEFAULT_ATOMS.len()+allowed.len());
    atoms.extend(DEFAULT_ATOMS.iter().copied().zip(defaults));
    for atom in allowed {
        let Value::Atom(name) = atom else {
            return Err("expected allowed atom".into());
        };
        atoms.insert(name.as_str(), *name);
    }
    let mut tree = Tree::default();
    let mut tokens = Vec::new();
    while !input.is_empty() {
        let tag = word::<1>(&mut input)?[0];
        if (11..=20).contains(&tag) {
            tree.push(tag, 0, None)?;
            tokens.push(decode_extra(tag, &mut input)?);
            continue;
        }
        let (mut n, mut i, mut bits) = (0, 0, 0);
        let mut atom = nil;
        let mut text = String::new();
        let mut binary = Vec::new();
        match tag {
            0 => {}
            1 => {
                n = word::<1>(&mut input)?[0].into();
                if n > 1 {
                    return Err("invalid Term boolean".into());
                }
            }
            2 => i = i64::from_le_bytes(word(&mut input)?),
            3 => n = u64::from_le_bytes(word(&mut input)?),
            4 => bits = u64::from_le_bytes(word(&mut input)?),
            5..=7 => {
                let len = u32::from_le_bytes(word(&mut input)?) as usize;
                let bytes = take(&mut input, len)?;
                match tag {
                    5 => {
                        if len > MAX_ATOM_BYTES {
                            return Err("Term atom exceeds 255 bytes".into());
                        }
                        let name =
                            std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in Term atom")?;
                        atom = atoms
                            .get(name)
                            .ok_or("Term atom outside allow-list")?
                            .to_owned();
                    }
                    6 => {
                        text = std::str::from_utf8(bytes)
                            .map_err(|_| "invalid UTF-8 in Term string")?
                            .to_owned()
                    }
                    _ => binary = bytes.to_vec(),
                }
            }
            8..=10 => n = u32::from_le_bytes(word(&mut input)?).into(),
            _ => return Err("unknown Term tag".into()),
        }
        tree.push(tag, n, Some(&atom))?;
        tokens.push(Value::Ok(Box::new(Value::Record(vec![
            Value::U64(tag.into()),
            Value::U64(n),
            Value::I64(i),
            Value::Float(FloatValue::F64(bits)),
            Value::Atom(atom),
            Value::Text(text),
            Value::Bytes(binary.into()),
        ]))));
    }
    tree.finish()?;
    Ok(Value::Vector {
        capacity: tokens.len(),
        elements: tokens.into(),
    })
}

/// Count or copy the same typed preorder stream. The size operation does not
/// allocate a flattened binary. A top-level integer alone is not iodata.
pub(super) fn iolist(tokens: &[Value], flatten: bool) -> Result<Value, String> {
    use Value::{I64, U64, Wide};
    let mut tree = Tree::default();
    let mut size = 0usize;
    let mut bytes = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let (tag, count, field) = match token {
            Value::Ok(fields) => {
                let Value::Record(v) = fields.as_ref() else { return Err("invalid iodata token".into()); };
                let [U64(tag), U64(count), int, _, _, _, bin] = v.as_slice() else { return Err("invalid iodata fields".into()); };
                (*tag, *count, match tag { 2=>Some(int),3=>Some(&v[1]),7=>Some(bin),8=>None,_=>return Err("expected byte, binary or list".into()) })
            }
            Value::Err(extra) => {
                let (min, max, fields) = match extra.as_ref() { Value::Ok(v)=>(11,16,v),Value::Err(v)=>(17,18,v),_=>return Err("invalid numeric token".into()) };
                let Value::Record(fields)=fields.as_ref() else { return Err("invalid numeric fields".into()); };
                let Some(U64(tag)) = fields.first() else { return Err("missing numeric tag".into()); };
                if !(min..=max).contains(tag) { return Err("expected integer byte".into()); }
                (*tag,0,Some(fields.get((tag-min+1) as usize).ok_or("missing numeric field")?))
            }
            _=>return Err("invalid iodata".into()),
        };
        if index==0 && !matches!(tag,7|8) { return Err("iodata root must be a list or binary".into()); }
        tree.push(tag as u8, count, None)?;
        let Some(field)=field else { continue; };
        let one: [u8;1];
        let part: &[u8] = match field {
            Value::Bytes(b)=>b,
            _=>{ one=[match field {
                I64(n)=>u8::try_from(*n), U64(n)=>u8::try_from(*n),
                Wide(WideValue::I128(n))=>u8::try_from(*n), Wide(WideValue::U128(n))=>u8::try_from(*n),
                _=>return Err("expected integer byte".into())
            }.map_err(|_|"iodata byte outside 0..255")?]; &one }
        };
        size=size.checked_add(part.len()).ok_or("iodata size overflow")?;
        if flatten {
            if size > super::max_codec_bytes() { return Err("iodata exceeds byte budget".into()); }
            bytes.extend_from_slice(part);
        }
    }
    tree.finish()?;
    Ok(if flatten {Value::bytes(bytes)} else {U64(size as u64)})
}


fn default_atom_ids() -> Result<[AtomId; 6], String> {
    static DEFAULT_IDS: std::sync::OnceLock<[AtomId; 6]> = std::sync::OnceLock::new();
    if let Some(ids) = DEFAULT_IDS.get() {
        return Ok(*ids);
    }
    let ids = [
        AtomId::try_intern("nil").map_err(|e| e.to_string())?,
        AtomId::try_intern("true").map_err(|e| e.to_string())?,
        AtomId::try_intern("false").map_err(|e| e.to_string())?,
        AtomId::try_intern("ok").map_err(|e| e.to_string())?,
        AtomId::try_intern("error").map_err(|e| e.to_string())?,
        AtomId::try_intern("undefined").map_err(|e| e.to_string())?,
    ];
    let _ = DEFAULT_IDS.set(ids);
    Ok(ids)
}

#[inline]
fn resolve_default_atom(name: &str, defaults: &[AtomId; 6]) -> Option<AtomId> {
    match name {
        "nil" => Some(defaults[0]),
        "true" => Some(defaults[1]),
        "false" => Some(defaults[2]),
        "ok" => Some(defaults[3]),
        "error" => Some(defaults[4]),
        "undefined" => Some(defaults[5]),
        _ => None,
    }
}

/// Direct UCT v1 encoder for `std::term::Term` runtime values, bypassing
/// `WireToken` flattening and Cel-side recursion.
pub(crate) fn encode_term_value<C, F>(root: &Value, unbox_child: &F) -> Result<Vec<u8>, String>
where
    C: std::ops::Deref<Target = Value>,
    F: Fn(&Value) -> Result<C, String>,
{
    let max_bytes = super::max_codec_bytes();
    let max_depth = super::max_codec_depth();
    let max_nodes = super::max_codec_nodes();
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    let mut nodes = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn encode_node<C, F>(
        value: &Value,
        depth: usize,
        nodes: &mut usize,
        max_bytes: usize,
        max_depth: usize,
        max_nodes: usize,
        out: &mut Vec<u8>,
        unbox_child: &F,
    ) -> Result<(), String>
    where
        C: std::ops::Deref<Target = Value>,
        F: Fn(&Value) -> Result<C, String>,
    {
        if depth > max_depth {
            return Err("Term exceeds maximum nesting depth".into());
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err("Term exceeds maximum node budget".into());
        }
        let Value::Variant { tag, payload } = value else {
            return Err("expected Term value".into());
        };
        let tag_u8 = u8::try_from(*tag).map_err(|_| "invalid Term tag")?;
        if out.len() >= max_bytes {
            return Err("encoded Term exceeds codec byte limit".into());
        }
        out.push(tag_u8);
        let range = "narrow Term integer out of range";
        match (tag_u8, payload.as_deref()) {
            (0, None) => {}
            (1, Some(Value::Bool(b))) => out.push(u8::from(*b)),
            (2, Some(Value::I64(i))) => out.extend_from_slice(&i.to_le_bytes()),
            (3, Some(Value::U64(n))) => out.extend_from_slice(&n.to_le_bytes()),
            (4, Some(Value::Float(FloatValue::F64(bits)))) => {
                out.extend_from_slice(&bits.to_le_bytes());
            }
            (5, Some(Value::Atom(atom))) => {
                let bytes = atom.as_bytes();
                if bytes.len() > MAX_ATOM_BYTES {
                    return Err("Term atom exceeds 255 bytes".into());
                }
                let length = u32::try_from(bytes.len()).map_err(|_| "Term content too large")?;
                out.extend_from_slice(&length.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            (6, Some(Value::Text(text))) => {
                let bytes = text.as_bytes();
                let length = u32::try_from(bytes.len()).map_err(|_| "Term content too large")?;
                if out.len().saturating_add(4 + bytes.len()) > max_bytes {
                    return Err("encoded Term exceeds codec byte limit".into());
                }
                out.extend_from_slice(&length.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            (7, Some(Value::Bytes(bin))) => {
                let length = u32::try_from(bin.len()).map_err(|_| "Term content too large")?;
                if out.len().saturating_add(4 + bin.len()) > max_bytes {
                    return Err("encoded Term exceeds codec byte limit".into());
                }
                out.extend_from_slice(&length.to_le_bytes());
                out.extend_from_slice(bin);
            }
            (8 | 9, Some(Value::Vector { elements, .. })) => {
                let count = u32::try_from(elements.len())
                    .map_err(|_| "Term container length overflow")?;
                out.extend_from_slice(&count.to_le_bytes());
                for elem in elements.as_slice() {
                    let child = unbox_child(elem)?;
                    encode_node(&child, depth + 1, nodes, max_bytes, max_depth, max_nodes, out, unbox_child)?;
                }
            }
            (10, Some(Value::Map(entries))) => {
                let count = u32::try_from(entries.len())
                    .map_err(|_| "Term container length overflow")?;
                out.extend_from_slice(&count.to_le_bytes());
                for (k, v) in entries.iter() {
                    let Value::Atom(atom) = k else {
                        return Err("Term Map needs distinct atom keys".into());
                    };
                    *nodes += 1;
                    if *nodes > max_nodes {
                        return Err("Term exceeds maximum node budget".into());
                    }
                    let bytes = atom.as_bytes();
                    if bytes.len() > MAX_ATOM_BYTES {
                        return Err("Term atom exceeds 255 bytes".into());
                    }
                    let length = u32::try_from(bytes.len()).map_err(|_| "Term content too large")?;
                    if out.len().saturating_add(5 + bytes.len()) > max_bytes {
                        return Err("encoded Term exceeds codec byte limit".into());
                    }
                    out.push(5);
                    out.extend_from_slice(&length.to_le_bytes());
                    out.extend_from_slice(bytes);
                    let child = unbox_child(v)?;
                    encode_node(&child, depth + 1, nodes, max_bytes, max_depth, max_nodes, out, unbox_child)?;
                }
            }
            (11, Some(Value::I64(n))) => out.extend_from_slice(&i8::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (12, Some(Value::U64(n))) => out.extend_from_slice(&u8::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (13, Some(Value::I64(n))) => out.extend_from_slice(&i16::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (14, Some(Value::U64(n))) => out.extend_from_slice(&u16::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (15, Some(Value::I64(n))) => out.extend_from_slice(&i32::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (16, Some(Value::U64(n))) => out.extend_from_slice(&u32::try_from(*n).map_err(|_| range)?.to_le_bytes()),
            (17, Some(Value::Wide(WideValue::I128(n)))) => out.extend_from_slice(&n.to_le_bytes()),
            (18, Some(Value::Wide(WideValue::U128(n)))) => out.extend_from_slice(&n.to_le_bytes()),
            (19, Some(Value::Float(FloatValue::F32(bits)))) => out.extend_from_slice(&bits.to_le_bytes()),
            (20, Some(Value::Char(c))) => out.extend_from_slice(&u32::from(*c).to_le_bytes()),
            _ => return Err("invalid Term tag or payload".into()),
        }
        if out.len() > max_bytes {
            return Err("encoded Term exceeds codec byte limit".into());
        }
        Ok(())
    }

    encode_node(root, 0, &mut nodes, max_bytes, max_depth, max_nodes, &mut out, unbox_child)?;
    Ok(out)
}

enum AtomAllowList<'a> {
    DefaultOnly([AtomId; 6]),
    Small([AtomId; 6], &'a [Value]),
    Map(HashMap<&'a str, AtomId>),
}

impl<'a> AtomAllowList<'a> {
    fn new(allowed: &'a [Value]) -> Result<Self, String> {
        let defaults = default_atom_ids()?;
        if allowed.is_empty() {
            return Ok(Self::DefaultOnly(defaults));
        }
        for atom in allowed {
            if !matches!(atom, Value::Atom(_)) {
                return Err("expected allowed atom".into());
            }
        }
        if allowed.len() <= 8 {
            return Ok(Self::Small(defaults, allowed));
        }
        let mut map = HashMap::with_capacity(DEFAULT_ATOMS.len() + allowed.len());
        map.extend(DEFAULT_ATOMS.iter().copied().zip(defaults));
        for atom in allowed {
            if let Value::Atom(id) = atom {
                map.insert(id.as_str(), *id);
            }
        }
        Ok(Self::Map(map))
    }

    #[inline]
    fn resolve(&self, name: &str) -> Result<AtomId, String> {
        match self {
            Self::DefaultOnly(defaults) => {
                resolve_default_atom(name, defaults).ok_or_else(|| "Term atom outside allow-list".into())
            }
            Self::Small(defaults, extra) => {
                if let Some(id) = resolve_default_atom(name, defaults) {
                    return Ok(id);
                }
                for atom in *extra {
                    if let Value::Atom(id) = atom {
                        if id.as_str() == name {
                            return Ok(*id);
                        }
                    }
                }
                Err("Term atom outside allow-list".into())
            }
            Self::Map(map) => map
                .get(name)
                .copied()
                .ok_or_else(|| "Term atom outside allow-list".into()),
        }
    }
}

/// Direct UCT v1 decoder into `std::term::Term` runtime values, bypassing
/// `WireToken` vectors and Cel-side stack reconstruction.
pub(crate) fn decode_term_value<F>(
    input: &[u8],
    allowed: &[Value],
    box_child: &mut F,
) -> Result<Value, String>
where
    F: FnMut(Value) -> Result<Value, String>,
{
    let mut input = input
        .strip_prefix(MAGIC)
        .ok_or("unknown Term format or version")?;
    let atoms = AtomAllowList::new(allowed)?;
    let max_depth = super::max_codec_depth();
    let max_nodes = super::max_codec_nodes();
    let mut nodes = 0usize;

    fn decode_node<F>(
        input: &mut &[u8],
        atoms: &AtomAllowList<'_>,
        depth: usize,
        nodes: &mut usize,
        max_depth: usize,
        max_nodes: usize,
        box_child: &mut F,
    ) -> Result<Value, String>
    where
        F: FnMut(Value) -> Result<Value, String>,
    {
        if depth > max_depth {
            return Err("Term exceeds maximum nesting depth".into());
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err("Term exceeds maximum node budget".into());
        }
        let tag = word::<1>(input)?[0];
        let payload = match tag {
            0 => None,
            1 => {
                let b = word::<1>(input)?[0];
                if b > 1 {
                    return Err("invalid Term boolean".into());
                }
                Some(Value::Bool(b == 1))
            }
            2 => Some(Value::I64(i64::from_le_bytes(word(input)?))),
            3 => Some(Value::U64(u64::from_le_bytes(word(input)?))),
            4 => Some(Value::Float(FloatValue::F64(u64::from_le_bytes(word(input)?)))),
            5 => {
                let len = u32::from_le_bytes(word(input)?) as usize;
                let bytes = take(input, len)?;
                if len > MAX_ATOM_BYTES {
                    return Err("Term atom exceeds 255 bytes".into());
                }
                let name = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in Term atom")?;
                Some(Value::Atom(atoms.resolve(name)?))
            }
            6 => {
                let len = u32::from_le_bytes(word(input)?) as usize;
                let bytes = take(input, len)?;
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| "invalid UTF-8 in Term string")?
                    .to_owned();
                Some(Value::Text(text))
            }
            7 => {
                let len = u32::from_le_bytes(word(input)?) as usize;
                let bytes = take(input, len)?;
                Some(Value::bytes(bytes.to_vec()))
            }
            8 | 9 => {
                let count = u32::from_le_bytes(word(input)?) as usize;
                if count > input.len() {
                    return Err("truncated Term tree".into());
                }
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    let child = decode_node(input, atoms, depth + 1, nodes, max_depth, max_nodes, box_child)?;
                    items.push(box_child(child)?);
                }
                Some(Value::Vector {
                    capacity: items.len(),
                    elements: items.into(),
                })
            }
            10 => {
                let count = u32::from_le_bytes(word(input)?) as usize;
                if count.saturating_mul(2) > input.len() {
                    return Err("truncated Term tree".into());
                }
                let mut map = crate::ordered_map::OrderedMap::default();
                let mut seen: Option<HashSet<AtomId>> = if count > 8 {
                    Some(HashSet::with_capacity(count))
                } else {
                    None
                };
                let mut small_keys: [Option<AtomId>; 8] = [None; 8];
                let mut small_len = 0usize;
                for _ in 0..count {
                    *nodes += 1;
                    if *nodes > max_nodes {
                        return Err("Term exceeds maximum node budget".into());
                    }
                    let key_tag = word::<1>(input)?[0];
                    if key_tag != 5 {
                        return Err("Term Map needs distinct atom keys".into());
                    }
                    let len = u32::from_le_bytes(word(input)?) as usize;
                    let bytes = take(input, len)?;
                    if len > MAX_ATOM_BYTES {
                        return Err("Term atom exceeds 255 bytes".into());
                    }
                    let name = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in Term atom")?;
                    let key_atom = atoms.resolve(name)?;
                    if let Some(ref mut set) = seen {
                        if !set.insert(key_atom) {
                            return Err("Term Map needs distinct atom keys".into());
                        }
                    } else {
                        if small_keys[..small_len].contains(&Some(key_atom)) {
                            return Err("Term Map needs distinct atom keys".into());
                        }
                        small_keys[small_len] = Some(key_atom);
                        small_len += 1;
                    }
                    let child = decode_node(input, atoms, depth + 1, nodes, max_depth, max_nodes, box_child)?;
                    let boxed = box_child(child)?;
                    map.put(Value::Atom(key_atom), boxed);
                }
                Some(Value::Map(map))
            }
            11 => Some(Value::I64(i8::from_le_bytes(word(input)?).into())),
            12 => Some(Value::U64(u8::from_le_bytes(word(input)?).into())),
            13 => Some(Value::I64(i16::from_le_bytes(word(input)?).into())),
            14 => Some(Value::U64(u16::from_le_bytes(word(input)?).into())),
            15 => Some(Value::I64(i32::from_le_bytes(word(input)?).into())),
            16 => Some(Value::U64(u32::from_le_bytes(word(input)?).into())),
            17 => Some(Value::Wide(WideValue::I128(i128::from_le_bytes(word(input)?)))),
            18 => Some(Value::Wide(WideValue::U128(u128::from_le_bytes(word(input)?)))),
            19 => Some(Value::Float(FloatValue::F32(u32::from_le_bytes(word(input)?)))),
            20 => Some(Value::Char(
                char::from_u32(u32::from_le_bytes(word(input)?))
                    .ok_or("invalid Unicode scalar in Term char")?,
            )),
            _ => return Err("unknown Term tag".into()),
        };
        Ok(Value::Variant {
            tag: u32::from(tag),
            payload: payload.map(Box::new),
        })
    }

    let root = decode_node(&mut input, &atoms, 0, &mut nodes, max_depth, max_nodes, box_child)?;
    if !input.is_empty() {
        return Err("trailing Term data".into());
    }
    Ok(root)
}

/// Direct structural equality for `std::term::Term` values without UCT serialization.
pub(crate) fn term_value_eq<C, F>(left: &Value, right: &Value, unbox_child: &F) -> Result<bool, String>
where
    C: std::ops::Deref<Target = Value>,
    F: Fn(&Value) -> Result<C, String>,
{
    let max_depth = super::max_codec_depth();
    let max_nodes = super::max_codec_nodes();
    let mut nodes = 0usize;

    fn eq_node<C, F>(
        a: &Value,
        b: &Value,
        depth: usize,
        nodes: &mut usize,
        max_depth: usize,
        max_nodes: usize,
        unbox_child: &F,
    ) -> Result<bool, String>
    where
        C: std::ops::Deref<Target = Value>,
        F: Fn(&Value) -> Result<C, String>,
    {
        if depth > max_depth {
            return Err("Term exceeds maximum nesting depth".into());
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err("Term exceeds maximum node budget".into());
        }
        let (Value::Variant { tag: ta, payload: pa }, Value::Variant { tag: tb, payload: pb }) = (a, b) else {
            return Err("expected Term value".into());
        };
        if ta != tb {
            return Ok(false);
        }
        match (*ta as u8, pa.as_deref(), pb.as_deref()) {
            (0, None, None) => Ok(true),
            (1, Some(Value::Bool(x)), Some(Value::Bool(y))) => Ok(x == y),
            (2 | 11 | 13 | 15, Some(Value::I64(x)), Some(Value::I64(y))) => Ok(x == y),
            (3 | 12 | 14 | 16, Some(Value::U64(x)), Some(Value::U64(y))) => Ok(x == y),
            (4, Some(Value::Float(FloatValue::F64(x))), Some(Value::Float(FloatValue::F64(y)))) => Ok(x == y),
            (5, Some(Value::Atom(x)), Some(Value::Atom(y))) => Ok(x == y),
            (6, Some(Value::Text(x)), Some(Value::Text(y))) => Ok(x == y),
            (7, Some(Value::Bytes(x)), Some(Value::Bytes(y))) => Ok(x == y),
            (8 | 9, Some(Value::Vector { elements: xa, .. }), Some(Value::Vector { elements: xb, .. })) => {
                if xa.len() != xb.len() {
                    return Ok(false);
                }
                for (ca, cb) in xa.iter().zip(xb.iter()) {
                    let ua = unbox_child(ca)?;
                    let ub = unbox_child(cb)?;
                    if !eq_node(&ua, &ub, depth + 1, nodes, max_depth, max_nodes, unbox_child)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (10, Some(Value::Map(ma)), Some(Value::Map(mb))) => {
                if ma.len() != mb.len() {
                    return Ok(false);
                }
                for (k, va) in ma.iter() {
                    let Some(vb) = mb.get(k) else {
                        return Ok(false);
                    };
                    let ua = unbox_child(va)?;
                    let ub = unbox_child(vb)?;
                    if !eq_node(&ua, &ub, depth + 1, nodes, max_depth, max_nodes, unbox_child)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (17, Some(Value::Wide(WideValue::I128(x))), Some(Value::Wide(WideValue::I128(y)))) => Ok(x == y),
            (18, Some(Value::Wide(WideValue::U128(x))), Some(Value::Wide(WideValue::U128(y)))) => Ok(x == y),
            (19, Some(Value::Float(FloatValue::F32(x))), Some(Value::Float(FloatValue::F32(y)))) => Ok(x == y),
            (20, Some(Value::Char(x)), Some(Value::Char(y))) => Ok(x == y),
            _ => Err("invalid Term tag or payload".into()),
        }
    }

    eq_node(left, right, 0, &mut nodes, max_depth, max_nodes, unbox_child)
}

/// Direct `iolist_size` / `iolist_to_binary` over `std::term::Term` without `WireToken` flattening.
pub(crate) fn iolist_term_value<C, F>(root: &Value, flatten: bool, unbox_child: &F) -> Result<Value, String>
where
    C: std::ops::Deref<Target = Value>,
    F: Fn(&Value) -> Result<C, String>,
{
    let max_bytes = super::max_codec_bytes();
    let max_depth = super::max_codec_depth();
    let max_nodes = super::max_codec_nodes();
    let mut nodes = 0usize;
    let mut size = 0usize;
    let mut out = Vec::new();

    let Value::Variant { tag, payload } = root else {
        return Err("expected Term value".into());
    };
    if !matches!(*tag, 7 | 8) {
        return Err("iodata root must be a list or binary".into());
    }
    let _ = payload;

    #[allow(clippy::too_many_arguments)]
    fn walk_io<C, F>(
        val: &Value,
        depth: usize,
        nodes: &mut usize,
        size: &mut usize,
        out: &mut Vec<u8>,
        flatten: bool,
        max_bytes: usize,
        max_depth: usize,
        max_nodes: usize,
        unbox_child: &F,
    ) -> Result<(), String>
    where
        C: std::ops::Deref<Target = Value>,
        F: Fn(&Value) -> Result<C, String>,
    {
        if depth > max_depth {
            return Err("Term exceeds maximum nesting depth".into());
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err("Term exceeds maximum node budget".into());
        }
        let Value::Variant { tag, payload } = val else {
            return Err("expected Term value".into());
        };
        match (*tag as u8, payload.as_deref()) {
            (7, Some(Value::Bytes(b))) => {
                *size = size.checked_add(b.len()).ok_or("iodata size overflow")?;
                if flatten {
                    if *size > max_bytes {
                        return Err("iodata exceeds byte budget".into());
                    }
                    out.extend_from_slice(b);
                }
                Ok(())
            }
            (8, Some(Value::Vector { elements, .. })) => {
                for elem in elements.iter() {
                    let child = unbox_child(elem)?;
                    walk_io(&child, depth + 1, nodes, size, out, flatten, max_bytes, max_depth, max_nodes, unbox_child)?;
                }
                Ok(())
            }
            (2 | 11 | 13 | 15, Some(Value::I64(n))) => {
                let byte = u8::try_from(*n).map_err(|_| "iodata byte outside 0..255")?;
                *size = size.checked_add(1).ok_or("iodata size overflow")?;
                if flatten {
                    if *size > max_bytes {
                        return Err("iodata exceeds byte budget".into());
                    }
                    out.push(byte);
                }
                Ok(())
            }
            (3 | 12 | 14 | 16, Some(Value::U64(n))) => {
                let byte = u8::try_from(*n).map_err(|_| "iodata byte outside 0..255")?;
                *size = size.checked_add(1).ok_or("iodata size overflow")?;
                if flatten {
                    if *size > max_bytes {
                        return Err("iodata exceeds byte budget".into());
                    }
                    out.push(byte);
                }
                Ok(())
            }
            (17, Some(Value::Wide(WideValue::I128(n)))) => {
                let byte = u8::try_from(*n).map_err(|_| "iodata byte outside 0..255")?;
                *size = size.checked_add(1).ok_or("iodata size overflow")?;
                if flatten {
                    if *size > max_bytes {
                        return Err("iodata exceeds byte budget".into());
                    }
                    out.push(byte);
                }
                Ok(())
            }
            (18, Some(Value::Wide(WideValue::U128(n)))) => {
                let byte = u8::try_from(*n).map_err(|_| "iodata byte outside 0..255")?;
                *size = size.checked_add(1).ok_or("iodata size overflow")?;
                if flatten {
                    if *size > max_bytes {
                        return Err("iodata exceeds byte budget".into());
                    }
                    out.push(byte);
                }
                Ok(())
            }
            _ => Err("expected byte, binary or list".into()),
        }
    }

    walk_io(root, 0, &mut nodes, &mut size, &mut out, flatten, max_bytes, max_depth, max_nodes, unbox_child)?;
    Ok(if flatten { Value::bytes(out) } else { Value::U64(size as u64) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(payload: &[u8]) -> Vec<u8> {
        [MAGIC.as_slice(), payload].concat()
    }
    fn roundtrip(bytes: &[u8], atoms: &[Value]) {
        let Value::Vector { elements, .. } = decode(bytes, atoms).unwrap() else {
            panic!()
        };
        assert_eq!(encode(&elements).unwrap(), bytes);
    }
    #[test]
    fn scalar_wire_vectors_preserve_numeric_types_and_float_bits() {
        for (tag, bytes) in [
            (2, i64::MIN.to_le_bytes()),
            (3, u64::MAX.to_le_bytes()),
            (4, (-0.0f64).to_le_bytes()),
            (4, 0x7ff8000000000063u64.to_le_bytes()),
        ] {
            roundtrip(&wire(&[&[tag][..], &bytes].concat()), &[]);
        }
        for p in [
            &[0][..],
            &[1, 0],
            &[1, 1],
            &[5, 2, 0, 0, 0, b'o', b'k'],
            &[6, 2, 0, 0, 0, 0xce, 0xbb],
            &[7, 2, 0, 0, 0, 0, 255],
        ] {
            roundtrip(&wire(p), &[]);
        }
    }
    #[test]
    fn version_lengths_atoms_duplicates_and_trailing_data_are_checked() {
        let custom = wire(&[5, 1, 0, 0, 0, b'x']);
        assert!(decode(&custom, &[]).is_err());
        roundtrip(&custom, &[Value::Atom("x".into())]);
        assert!(decode(&wire(&[0]), &vec![Value::Atom("ok".into()); 257]).is_ok());
        for bytes in [
            vec![],
            b"UCT\x02\x00".to_vec(),
            wire(&[]),
            wire(&[255]),
            wire(&[0, 0]),
            wire(&[1, 2]),
            wire(&[2, 0]),
            wire(&[6, 1, 0, 0, 0, 0xff]),
            wire(&[7, 255, 255, 255, 255]),
            wire(&[8, 1, 0, 0, 0]),
            wire(&[10, 1, 0, 0, 0, 0, 0]),
            wire(&[
                10, 2, 0, 0, 0, 5, 2, 0, 0, 0, b'o', b'k', 0, 5, 2, 0, 0, 0, b'o', b'k', 0,
            ]),
        ] {
            assert!(decode(&bytes, &[]).is_err(), "{bytes:?}");
        }
    }
    #[test]
    fn extended_scalars_validate_exact_width_bits_and_unicode() {
        let vectors = [
            (11, i8::MIN.to_le_bytes().to_vec()),
            (12, u8::MAX.to_le_bytes().to_vec()),
            (13, i16::MIN.to_le_bytes().to_vec()),
            (14, u16::MAX.to_le_bytes().to_vec()),
            (15, i32::MIN.to_le_bytes().to_vec()),
            (16, u32::MAX.to_le_bytes().to_vec()),
            (17, i128::MIN.to_le_bytes().to_vec()),
            (18, u128::MAX.to_le_bytes().to_vec()),
            (19, (-0.0f32).to_le_bytes().to_vec()),
            (19, 0x7fc0_07b1u32.to_le_bytes().to_vec()),
            (20, u32::from(char::MAX).to_le_bytes().to_vec()),
        ];
        for (tag, payload) in vectors {
            let bytes = wire(&[&[tag], payload.as_slice()].concat());
            roundtrip(&bytes, &[]);
            for end in MAGIC.len() + 1..bytes.len() {
                assert!(decode(&bytes[..end], &[]).is_err(), "truncated tag {tag}");
            }
        }
        for invalid in [0xd800u32, 0xdfff, 0x110000, u32::MAX] {
            assert!(decode(&wire(&[&[20][..], &invalid.to_le_bytes()].concat()), &[]).is_err());
        }
    }
    #[test]
    fn deep_nesting_large_lists_and_byte_limits_work_without_artificial_node_caps() {
        let nested = |depth| wire(&[[8, 1, 0, 0, 0].repeat(depth), vec![0]].concat());
        roundtrip(&nested(512), &[]);
        let list = |count: usize| {
            wire(
                &[
                    vec![8],
                    (count as u32).to_le_bytes().to_vec(),
                    vec![0; count],
                ]
                .concat(),
            )
        };
        roundtrip(&list(10_000), &[]);
        let size = 1024 * 1024;
        let bin = |size: usize| {
            wire(
                &[
                    vec![7],
                    (size as u32).to_le_bytes().to_vec(),
                    vec![255; size],
                ]
                .concat(),
            )
        };
        roundtrip(&bin(size), &[]);
    }
}
