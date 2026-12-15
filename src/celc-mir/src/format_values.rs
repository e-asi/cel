//! Erlang-style printing of typed Cel values. Aggregate layouts are supplied
//! by the compiler, including the payload type on the far side of a Heap link.
use crate::sum_layout::{Value as V, ValueShape as S};
use crate::value_wire::{self, ListReader, ListTail};

type Result<T> = std::result::Result<T, String>;

struct Printer<'a> {
    out: String,
    schemas: &'a [(String, S)],
    lists: &'a [String],
    nodes: usize,
}

impl Printer<'_> {
    fn write(&mut self, s: &str) -> Result<()> {
        if s.len() > crate::codecs::max_codec_bytes().saturating_sub(self.out.len()) {
            return Err("formatted text exceeds codec byte limit".into());
        }
        self.out.push_str(s);
        Ok(())
    }

    fn character(&mut self, c: char) -> Result<()> {
        self.write(c.encode_utf8(&mut [0; 4]))
    }

    fn quoted(&mut self, s: &str, delimiter: char) -> Result<()> {
        self.character(delimiter)?;
        for c in s.chars() {
            match c {
                '\\' => self.write("\\\\")?,
                '\n' => self.write("\\n")?,
                '\r' => self.write("\\r")?,
                '\t' => self.write("\\t")?,
                '\0' => self.write("\\0")?,
                c if c == delimiter => {
                    self.write("\\")?;
                    self.character(c)?;
                }
                c if c.is_control() => self.write(&format!("\\u{{{:x}}}", c as u32))?,
                c => self.character(c)?,
            }
        }
        self.character(delimiter)
    }

    fn sequence(&mut self, shape: &S, items: &[V], depth: usize, tuple: bool) -> Result<()> {
        self.write(if tuple { "{" } else { "[" })?;
        for (i, v) in items.iter().enumerate() {
            if i != 0 {
                self.write(", ")?;
            }
            self.value(shape, v, depth)?;
        }
        self.write(if tuple { "}" } else { "]" })
    }

    fn list(&mut self, shape: &S, v: &V, depth: usize) -> Result<()> {
        self.write("[")?;
        if let Some((first, mut tail)) = ListTail::first(v).map_err(|e| e.0)? {
            let reader = ListReader::new(shape).map_err(|e| e.0)?;
            self.value(reader.head_shape, first, depth)?;
            while let Some((head, next)) = tail.next(&reader).map_err(|e| e.0)? {
                self.write(", ")?;
                self.value(reader.head_shape, &head, depth)?;
                tail = next;
            }
        }
        self.write("]")
    }

    fn value(&mut self, shape: &S, v: &V, depth: usize) -> Result<()> {
        self.nodes = self
            .nodes
            .checked_sub(1)
            .ok_or("format node limit exceeded")?;
        if depth == 0 {
            return self.write("...");
        }
        let child = depth - 1;
        match (shape, v) {
            (_, V::I64(n)) => self.write(&n.to_string()),
            (_, V::U64(n)) => self.write(&n.to_string()),
            (_, V::Wide(n)) => self.write(&n.to_string()),
            (_, V::Float(n)) => self.write(&n.to_string()),
            (_, V::Bool(b)) => self.write(if *b { "true" } else { "false" }),
            (_, V::Text(s)) => self.quoted(s, '"'),
            (_, V::Atom(a)) => self.quoted(a.as_str(), '\''),
            (_, V::Char(c)) => {
                self.write("c")?;
                self.quoted(c.encode_utf8(&mut [0; 4]), '\'')
            }
            (S::Binary, V::Bytes(bytes)) => {
                self.write("<<")?;
                for (i, b) in bytes.iter().enumerate() {
                    if i != 0 {
                        self.write(", ")?;
                    }
                    self.write(&b.to_string())?;
                }
                self.write(">>")
            }
            (_, V::None) => self.write("None"),
            (S::Option(s), V::Some(v)) => self.wrapped("Some", s, v, child),
            (S::Result(s, _), V::Ok(v)) => self.wrapped("Ok", s, v, child),
            (S::Result(_, s), V::Err(v)) => self.wrapped("Err", s, v, child),
            (S::Array(s, _), V::Array(v)) | (S::Slice(s), V::Slice(v)) => {
                self.sequence(s, v, child, false)
            }
            (S::Vector(s), V::Vector { elements, .. }) => {
                self.sequence(s, elements.as_slice(), child, false)
            }
            (S::Map(entry), V::Map(entries)) => {
                let S::Struct { fields, .. } = &**entry else {
                    return Err("invalid map entry type".into());
                };
                let [(_, k), (_, s)] = fields.as_slice() else {
                    return Err("invalid map entry type".into());
                };
                self.write("#{")?;
                for (i, (key, val)) in entries.iter().enumerate() {
                    if i != 0 {
                        self.write(", ")?;
                    }
                    self.value(k, key, child)?;
                    self.write(" => ")?;
                    self.value(s, val, child)?;
                }
                self.write("}")
            }
            (S::Struct { name, fields }, V::Record(items)) => {
                if let Some((_, payload)) = self.schemas.iter().find(|(n, _)| n == name) {
                    let node = match items.as_slice() {
                        [V::Bytes(bytes)] => value_wire::decode(payload, bytes).map_err(|e| e.0)?,
                        [V::Owned(h)] => crate::heap_codec::read_lazy_heap_value(h.raw())?,
                        _ => return Err("invalid Heap link in format argument".into()),
                    };
                    return self.value(payload, &node, child);
                }
                self.write("{")?;
                for (i, ((field, s), value)) in fields.iter().zip(items).enumerate() {
                    if i != 0 {
                        self.write(", ")?;
                    }
                    if !shape.is_tuple() {
                        self.write(field)?;
                        self.write(" = ")?;
                    }
                    self.value(s, value, child)?;
                }
                self.write("}")
            }
            (S::Enum { name, variants }, V::Variant { tag, payload }) => {
                if self.lists.contains(name) {
                    return self.list(shape, v, child);
                }
                let (variant, s) = variants.get(*tag as usize).ok_or("invalid enum tag")?;
                let term = name == "__cel_type_3_std_4_term_4_Term" || name == "__cel_builtin_Term";
                match (s, payload.as_deref()) {
                    (Some(s), Some(v)) if term => {
                        if let ("Tuple", S::Vector(inner), V::Vector { elements, .. }) =
                            (variant.as_str(), s, v)
                        {
                            return self.sequence(inner, elements.as_slice(), child, true);
                        }
                        self.value(s, v, child)
                    }
                    (Some(s), Some(v)) => self.wrapped(variant, s, v, child),
                    (None, None) => self.write(if term && variant == "Nil" {
                        "nil"
                    } else {
                        variant
                    }),
                    _ => Err("invalid enum payload".into()),
                }
            }
            _ => Err("unsupported format argument representation".into()),
        }
    }

    fn wrapped(&mut self, label: &str, shape: &S, value: &V, depth: usize) -> Result<()> {
        self.write(label)?;
        self.write("(")?;
        self.value(shape, value, depth)?;
        self.write(")")
    }
}

pub(super) fn format(pattern: &str, args: &V, schema: &S, lists: &[String]) -> Result<String> {
    let S::Struct { fields, .. } = schema else {
        return Err("missing formatter layout".into());
    };
    let ((_, shape), schemas) = fields.split_first().ok_or("missing argument layout")?;
    // A variable passed as the argument list keeps its List<T> representation.
    // Keep at most one value per possible directive, then reject excess input.
    let mut linked = Vec::new();
    let mut head = None;
    if matches!(shape, S::Enum { name, .. } if lists.contains(name)) {
        let reader = ListReader::new(shape).map_err(|e| e.0)?;
        head = Some(reader.head_shape);
        let limit = pattern.len().min(value_wire::max_wire_nodes());
        if let Some((first, mut tail)) = ListTail::first(args).map_err(|e| e.0)? {
            linked.push(first.clone());
            while let Some((value, next)) = tail.next(&reader).map_err(|e| e.0)? {
                if linked.len() >= limit {
                    return Err("too many format arguments".into());
                }
                linked.push(value);
                tail = next;
            }
        }
    }
    let mut args: Box<dyn Iterator<Item = (&S, &V)> + '_> = match (shape, args) {
        (S::Struct { fields, .. }, V::Record(items)) if shape.is_tuple() => {
            Box::new(fields.iter().map(|(_, s)| s).zip(items.iter()))
        }
        (S::Array(s, _), V::Array(items)) | (S::Slice(s), V::Slice(items)) => {
            Box::new(items.iter().map(|v| (&**s, v)))
        }
        (S::Vector(s), V::Vector { elements, .. }) => {
            Box::new(elements.as_slice().iter().map(|v| (&**s, v)))
        }
        _ if head.is_some() => Box::new(
            linked
                .iter()
                .map(|v| (head.expect("linked-list element type"), v)),
        ),
        _ => return Err("format arguments must be a sequence".into()),
    };
    let mut out = Printer {
        out: String::new(),
        schemas,
        lists,
        nodes: value_wire::max_wire_nodes(),
    };
    let max_depth = value_wire::max_wire_depth().min(128);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '~' {
            out.character(c)?;
            continue;
        }
        match chars.next().ok_or("incomplete format directive")? {
            '~' => out.write("~")?,
            'n' => out.write("\n")?,
            op @ ('p' | 'P' | 's' | 'B') => {
                let (s, v) = args.next().ok_or("too few format arguments")?;
                match (op, v) {
                    ('s', V::Text(text)) => out.write(text)?,
                    ('s', V::Atom(a)) => out.write(a.as_str())?,
                    ('s', V::Char(c)) => out.character(*c)?,
                    ('B', _) if s.is_integer() => out.value(s, v, max_depth)?,
                    ('p', _) => out.value(s, v, max_depth)?,
                    ('P', _) => {
                        let depth = match args.next().map(|(_, v)| v) {
                            Some(V::I64(n)) => u64::try_from(*n).unwrap_or(u64::MAX),
                            Some(V::U64(n)) => *n,
                            _ => return Err("~P needs an integer depth".into()),
                        };
                        out.value(s, v, depth.min(max_depth as u64) as usize)?;
                    }
                    _ => return Err(format!("invalid argument for ~{op}")),
                }
            }
            other => return Err(format!("unknown format directive ~{other}")),
        }
    }
    if args.next().is_some() {
        return Err("too many format arguments".into());
    }
    Ok(out.out)
}
