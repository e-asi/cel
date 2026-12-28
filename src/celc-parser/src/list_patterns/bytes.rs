use super::seg_spec::{
    bit_slices_in_group, encode_utf16_str, encode_utf32_str, float_literal_expr, SegKind, SegSize, SegSpec,
};
use super::*;

#[derive(Clone)]
enum BytePattern {
    Binding(String),
    Literal(u8),
}

#[derive(Clone)]
enum MatchSegment {
    LiteralBytes(Vec<u8>),
    LiteralInt { signed_val: i64, unsigned_val: Option<u64>, spec: SegSpec },
    LiteralFloat { value: f64, spec: SegSpec },
    Binding { name: String, spec: SegSpec },
}

#[derive(Clone, Copy, Debug, Default)]
struct SegBitLayout {
    /// Bit offset (`0..`) within the enclosing minimal byte-aligned integer bitfield group.
    bit_offset: usize,
    /// On the first segment of an integer bitfield group (or any fixed-byte segment),
    /// total bytes required for that group/segment; `0` on continuation bitfields or dynamic segments.
    group_first_bytes: usize,
    /// Bytes to advance the byte cursor AFTER processing this segment (`G` on the last segment
    /// of an integer bitfield group or on a fixed-byte segment; `0` otherwise).
    byte_advance: usize,
}

fn compute_seg_layouts(segs: &[MatchSegment]) -> Vec<SegBitLayout> {
    let mut layouts = vec![SegBitLayout::default(); segs.len()];
    let mut i = 0usize;
    while i < segs.len() {
        let int_bits = match &segs[i] {
            MatchSegment::LiteralInt { spec, .. } => Some(spec.fixed_bit_width().unwrap_or(8)),
            MatchSegment::Binding { spec, .. } if spec.kind == SegKind::Integer => {
                Some(spec.fixed_bit_width().unwrap_or(8))
            }
            _ => None,
        };
        if int_bits.is_some() {
            let start = i;
            let mut bit_acc = 0usize;
            let mut j = start;
            while j < segs.len() {
                let w = match &segs[j] {
                    MatchSegment::LiteralInt { spec, .. } => spec.fixed_bit_width().unwrap_or(8),
                    MatchSegment::Binding { spec, .. } if spec.kind == SegKind::Integer => {
                        spec.fixed_bit_width().unwrap_or(8)
                    }
                    _ => unreachable!("validated byte-aligned integer bitfield group"),
                };
                layouts[j].bit_offset = bit_acc;
                bit_acc += w;
                if bit_acc.is_multiple_of(8) {
                    let group_bytes = bit_acc / 8;
                    layouts[start].group_first_bytes = group_bytes;
                    layouts[j].byte_advance = group_bytes;
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            continue;
        }

        match &segs[i] {
            MatchSegment::LiteralBytes(raw) => {
                layouts[i].group_first_bytes = raw.len();
                layouts[i].byte_advance = raw.len();
            }
            MatchSegment::LiteralFloat { spec, .. } => {
                let b = spec.fixed_byte_width().unwrap_or(8);
                layouts[i].group_first_bytes = b;
                layouts[i].byte_advance = b;
            }
            MatchSegment::Binding { spec, .. } => match spec.kind {
                SegKind::Float => {
                    let b = spec.fixed_byte_width().unwrap_or(8);
                    layouts[i].group_first_bytes = b;
                    layouts[i].byte_advance = b;
                }
                SegKind::Binary => {
                    if let Some(b) = spec.fixed_byte_width() {
                        layouts[i].group_first_bytes = b;
                        layouts[i].byte_advance = b;
                    }
                }
                SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 | SegKind::Integer => {}
            },
            MatchSegment::LiteralInt { .. } => unreachable!(),
        }
        i += 1;
    }
    layouts
}

#[derive(Clone)]
pub(crate) struct BinaryPattern {
    prefix: Vec<BytePattern>,
    tail: Option<String>,
    segments: Option<Vec<MatchSegment>>,
    id: String,
}

impl BinaryPattern {
    pub(super) fn clone_bytes(&self) -> usize {
        fn spec_bytes(spec: &SegSpec) -> usize {
            match &spec.size {
                Some(SegSize::Var(name)) => name.len(),
                _ => 0,
            }
        }
        let mut bytes = std::mem::size_of::<Self>() + self.id.len() + self.tail.as_ref().map_or(0, String::len);
        for byte in &self.prefix {
            bytes = bytes.saturating_add(
                std::mem::size_of::<BytePattern>()
                    + match byte {
                        BytePattern::Binding(s) => s.len(),
                        _ => 0,
                    },
            );
        }
        if let Some(segments) = &self.segments {
            for segment in segments {
                let extra = match segment {
                    MatchSegment::LiteralBytes(raw) => raw.len(),
                    MatchSegment::LiteralInt { spec, .. } | MatchSegment::LiteralFloat { spec, .. } => spec_bytes(spec),
                    MatchSegment::Binding { name, spec } => name.len() + spec_bytes(spec),
                };
                bytes = bytes.saturating_add(std::mem::size_of::<MatchSegment>() + extra);
            }
        }
        bytes
    }

    /// Validate that this binary pattern is non-empty and bounded (no unsized `/binary` tail),
    /// return its ordered unique bindings `(name, static_type)`, and append a synthetic
    /// `tail_name/binary` rest capture for segmented binary comprehension generators (`<<...>> <= bin`).
    pub(crate) fn prepare_for_generator(&mut self, tail_name: String) -> Result<Vec<(String, Type)>, &'static str> {
        if self.tail.is_some() {
            return Err("binary generator pattern cannot end with an unsized /binary tail");
        }
        if let Some(segs) = &mut self.segments {
            if segs.is_empty() {
                return Err("binary generator pattern cannot be empty");
            }
            if segs.iter().any(|s| matches!(s, MatchSegment::Binding { spec, .. } if spec.kind == SegKind::Binary && spec.size.is_none())) {
                return Err("binary generator pattern cannot end with an unsized /binary tail");
            }
            let mut seen = HashSet::new();
            let mut bindings = Vec::new();
            for seg in segs.iter() {
                if let MatchSegment::Binding { name, spec } = seg {
                    if name != "_" && seen.insert(name.clone()) {
                        let ty_name = match spec.kind {
                            SegKind::Integer if spec.signed => "i64",
                            SegKind::Integer | SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => "u64",
                            SegKind::Float => "f64",
                            SegKind::Binary => "Binary",
                        };
                        bindings.push((name.clone(), Type { name: ty_name.into(), arguments: vec![] }));
                    }
                }
            }
            segs.push(MatchSegment::Binding {
                name: tail_name.clone(),
                spec: SegSpec {
                    kind: SegKind::Binary,
                    size: None,
                    signed: false,
                    little: false,
                    unit: 8,
                },
            });
            self.tail = Some(tail_name);
            Ok(bindings)
        } else {
            if self.prefix.is_empty() {
                return Err("binary generator pattern cannot be empty");
            }
            let mut seen = HashSet::new();
            let mut bindings = Vec::new();
            for b in &self.prefix {
                if let BytePattern::Binding(name) = b {
                    if name != "_" && seen.insert(name.clone()) {
                        bindings.push((name.clone(), Type { name: "u64".into(), arguments: vec![] }));
                    }
                }
            }
            self.tail = Some(tail_name);
            Ok(bindings)
        }
    }
}

impl Parser<'_> {
    pub(crate) fn binary_pattern(&mut self) -> Result<BinaryPattern, Diagnostic> {
        let id = self.binding_id();
        self.expect("<<")?;
        let mut prefix = Vec::new();
        let mut tail = None;
        let mut segments = Vec::new();
        let mut is_segmented = false;

        if !self.eat(">>") {
            loop {
                match self.current().kind.clone() {
                    Kind::String(text) => {
                        self.advance();
                        let (spec, saw_spec) = self.parse_binary_seg_spec(true)?;
                        let raw: Vec<u8> = match spec.kind {
                            SegKind::Utf8 => text.bytes().collect(),
                            SegKind::Utf16 => encode_utf16_str(&text, spec.little),
                            SegKind::Utf32 => encode_utf32_str(&text, spec.little),
                            _ => return self.fail("string segment in binary pattern must use /utf8, /utf16, or /utf32"),
                        };
                        if saw_spec || spec.kind != SegKind::Utf8 {
                            is_segmented = true;
                        }
                        prefix.extend(raw.iter().copied().map(BytePattern::Literal));
                        segments.push(MatchSegment::LiteralBytes(raw));
                    }
                    Kind::Float(_) | Kind::Integer(_) | Kind::UnsignedInteger(_) | Kind::WideInteger(_) | Kind::TypedInteger { .. } | Kind::Symbol("-") => {
                        let neg = self.eat("-");
                        if let Kind::Float(raw_float) = self.current().kind.clone() {
                            self.advance();
                            let (spec, _) = self.parse_binary_seg_spec(false)?;
                            if spec.kind != SegKind::Float {
                                return self.fail("float literal in binary pattern requires /float");
                            }
                            let value = match float_pattern_literal(&raw_float, &spec) {
                                Ok(value) => if neg { -value } else { value },
                                Err(msg) => return self.fail(msg),
                            };
                            is_segmented = true;
                            segments.push(MatchSegment::LiteralFloat { value, spec });
                            if self.eat(">>") {
                                break;
                            }
                            self.expect(",")?;
                            continue;
                        }
                        let (signed_val, unsigned_val) = match self.current().kind {
                            Kind::Integer(v) => {
                                self.advance();
                                if neg {
                                    let Some(n) = v.checked_neg() else {
                                        return self.fail("integer literal overflow");
                                    };
                                    (n, None)
                                } else {
                                    (v, u64::try_from(v).ok())
                                }
                            }
                            Kind::UnsignedInteger(v) => {
                                self.advance();
                                if neg {
                                    if v == i64::MAX as u64 + 1 {
                                        (i64::MIN, None)
                                    } else {
                                        return self.fail("signed integer literal out of i64 range");
                                    }
                                } else {
                                    (v as i64, Some(v))
                                }
                            }
                            Kind::TypedInteger { value, suffix } => {
                                self.advance();
                                if neg && suffix.starts_with('u') {
                                    return self.fail("cannot negate unsigned integer literal in binary pattern");
                                }
                                if neg {
                                    if value == (1u128 << 63) {
                                        (i64::MIN, None)
                                    } else if let Ok(v) = i64::try_from(value) {
                                        (-v, None)
                                    } else {
                                        return self.fail("signed integer literal out of i64 range");
                                    }
                                } else if let Ok(v) = u64::try_from(value) {
                                    (v as i64, Some(v))
                                } else {
                                    return self.fail("integer literal out of 64-bit binary pattern range");
                                }
                            }
                            _ => return self.fail("expected numeric literal in binary pattern"),
                        };
                        let (spec, saw_spec) = self.parse_binary_seg_spec(false)?;
                        if spec.kind == SegKind::Binary {
                            return self.fail("integer literal cannot use /binary in binary pattern");
                        }
                        if spec.kind == SegKind::Float {
                            let text = unsigned_val.map_or_else(|| signed_val.to_string(), |v| v.to_string());
                            let value = match float_pattern_literal(&text, &spec) {
                                Ok(v) => v,
                                Err(msg) => return self.fail(msg),
                            };
                            is_segmented = true;
                            segments.push(MatchSegment::LiteralFloat { value, spec });
                        } else if matches!(spec.kind, SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32) {
                            let Some(cp) = (!neg)
                                .then_some(unsigned_val)
                                .flatten()
                                .and_then(|v| u32::try_from(v).ok())
                                .and_then(char::from_u32)
                            else {
                                let kname = match spec.kind {
                                    SegKind::Utf8 => "utf8",
                                    SegKind::Utf16 => "utf16",
                                    _ => "utf32",
                                };
                                return self.fail(format!(
                                    "invalid Unicode scalar value for /{kname} binary pattern literal"
                                ));
                            };
                            let raw = match spec.kind {
                                SegKind::Utf8 => {
                                    let mut buf = [0u8; 4];
                                    cp.encode_utf8(&mut buf).as_bytes().to_vec()
                                }
                                SegKind::Utf16 => {
                                    let mut units = [0u16; 2];
                                    let enc = cp.encode_utf16(&mut units);
                                    let mut out = Vec::with_capacity(enc.len() * 2);
                                    for u in enc.iter().copied() {
                                        out.extend_from_slice(&if spec.little {
                                            u.to_le_bytes()
                                        } else {
                                            u.to_be_bytes()
                                        });
                                    }
                                    out
                                }
                                SegKind::Utf32 => {
                                    let u = cp as u32;
                                    (if spec.little { u.to_le_bytes() } else { u.to_be_bytes() }).to_vec()
                                }
                                _ => unreachable!(),
                            };
                            is_segmented = true;
                            segments.push(MatchSegment::LiteralBytes(raw));
                        } else if !saw_spec && spec.is_plain_u8() {
                            if neg || unsigned_val.is_none_or(|v| v > 255) {
                                return self.fail("binary pattern byte must be an integer from 0 to 255");
                            }
                            let byte = unsigned_val.unwrap() as u8;
                            prefix.push(BytePattern::Literal(byte));
                            segments.push(MatchSegment::LiteralBytes(vec![byte]));
                        } else {
                            if spec.kind == SegKind::Integer && !spec.signed && neg {
                                return self.fail("negative literal requires /signed in binary pattern");
                            }
                            is_segmented = true;
                            segments.push(MatchSegment::LiteralInt { signed_val, unsigned_val, spec });
                        }
                    }
                    Kind::Ident(ref name) if !matches!(name.as_str(), "true" | "false") => {
                        let name = self.binding_name()?;
                        let (spec, saw_spec) = self.parse_binary_seg_spec(false)?;
                        if spec.kind == SegKind::Binary && spec.size.is_none() {
                            tail = Some(name.clone());
                            segments.push(MatchSegment::Binding { name, spec });
                            self.expect(">>")?;
                            break;
                        }
                        if !saw_spec && spec.is_plain_u8() {
                            prefix.push(BytePattern::Binding(name.clone()));
                        } else {
                            is_segmented = true;
                        }
                        segments.push(MatchSegment::Binding { name, spec });
                    }
                    _ => return self.fail("expected a byte, UTF-8/16/32 string, binding, or binary segment"),
                }
                if self.eat(">>") {
                    break;
                }
                self.expect(",")?;
            }
        }

        if is_segmented {
            let mut bit_rem = 0usize;
            for seg in &segments {
                let int_bits = match seg {
                    MatchSegment::LiteralInt { spec, .. } => Some(spec.fixed_bit_width().unwrap_or(8)),
                    MatchSegment::Binding { spec, .. } if spec.kind == SegKind::Integer => {
                        Some(spec.fixed_bit_width().unwrap_or(8))
                    }
                    _ => None,
                };
                if let Some(bits) = int_bits {
                    bit_rem = (bit_rem + bits) % 8;
                } else if bit_rem != 0 {
                    return self.fail(format!(
                        "unaligned bitfield group in binary pattern ({bit_rem} trailing bits before non-integer segment; must align to 8-bit byte boundary)"
                    ));
                }
            }
            if bit_rem != 0 {
                return self.fail(format!(
                    "unaligned binary pattern (total bit width has {bit_rem} trailing bits; must be a multiple of 8 bits)"
                ));
            }

            let mut non_unsigned_bindings = std::collections::HashSet::new();
            for seg in &segments {
                if let MatchSegment::Binding { name, spec } = seg {
                    if let Some(SegSize::Var(var)) = &spec.size {
                        if non_unsigned_bindings.contains(var.as_str()) {
                            return self.fail("binary pattern size variable must be an unsigned integer binding");
                        }
                    }
                    if !matches!(spec.kind, SegKind::Integer | SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32)
                        || spec.signed
                    {
                        non_unsigned_bindings.insert(name.as_str());
                    } else {
                        non_unsigned_bindings.remove(name.as_str());
                    }
                }
            }
        }
        Ok(BinaryPattern {
            prefix,
            tail,
            segments: is_segmented.then_some(segments),
            id,
        })
    }
}

fn float_pattern_literal(text: &str, spec: &SegSpec) -> Result<f64, &'static str> {
    use crate::float::{FloatKind, FloatValue};
    let kind = match spec.fixed_bit_width().unwrap_or(64) {
        32 => FloatKind::F32,
        64 => FloatKind::F64,
        _ => return Err("/float binary pattern supports 32 or 64 bits"),
    };
    match kind.parse_literal(text) {
        Some(FloatValue::F32(bits)) => Ok(f64::from(f32::from_bits(bits))),
        Some(FloatValue::F64(bits)) => Ok(f64::from_bits(bits)),
        None if kind == FloatKind::F32 => Err("32-bit /float binary pattern literal out of range"),
        None => Err("non-finite float literal is not supported in /float binary pattern"),
    }
}

fn offset(value: usize) -> Expr {
    Expr::UnsignedInteger(value as u64)
}

fn byte_at(subject: &str, position: usize) -> Expr {
    call(MATCH_INDEXED_ITEM, vec![Expr::Variable(subject.into()), offset(position)])
}

fn byte_at_expr(subject: &str, pos: Expr) -> Expr {
    call(MATCH_INDEXED_ITEM, vec![Expr::Variable(subject.into()), pos])
}

fn add_u64(base: Expr, delta: usize) -> Expr {
    if delta == 0 {
        base
    } else {
        binary("+", base, offset(delta))
    }
}

/// Decode an arbitrary `1..=64`-bit unsigned integer starting at bit `bit_offset`
/// within the byte-aligned bitfield group rooted at byte `group_base_pos`.
fn decode_bitfield_u64(
    subject: &str,
    group_base_pos: Expr,
    bit_offset: usize,
    bits: usize,
    little: bool,
) -> Expr {
    let mut expr: Option<Expr> = None;
    for sl in bit_slices_in_group(bit_offset, bits, little) {
        let b = byte_at_expr(subject, add_u64(group_base_pos.clone(), sl.byte_offset));
        let shifted = if sl.byte_shift == 0 {
            b
        } else {
            binary("bsr", b, Expr::UnsignedInteger(u64::from(sl.byte_shift)))
        };
        let masked = if sl.width == 8 {
            shifted
        } else {
            let mask = (1u64 << sl.width) - 1;
            binary("band", shifted, Expr::UnsignedInteger(mask))
        };
        let term = if sl.val_shift == 0 {
            masked
        } else {
            binary("bsl", masked, Expr::UnsignedInteger(u64::from(sl.val_shift)))
        };
        expr = Some(match expr {
            None => term,
            Some(acc) => binary("bor", acc, term),
        });
    }
    expr.unwrap_or(Expr::UnsignedInteger(0))
}

fn sign_extend_u64_expr(u_expr: Expr, bits: usize, tag: &str) -> Expr {
    debug_assert!((1..=64).contains(&bits));
    let as_i64 = |e: Expr| Expr::Unary { operator: "as?i64".into(), operand: Box::new(e) };
    // Fast 2-instruction arithmetic shift path for all 1..=63-bit fields (`u <= 2^63 - 1 == i64::MAX` always):
    // compiles directly to Cranelift `ishl_imm` + `sshr_imm` with zero codec calls and zero `clone`.
    if bits < 64 {
        let pos_var = format!("{PREFIX}_sext_p_{tag}");
        let shift = (64 - bits) as i64;
        let raw_i = Expr::Case {
            scrutinee: Box::new(as_i64(u_expr)),
            arms: vec![
                MatchArm {
                    pattern: Pattern::Variant { name: "Some".into(), binding: Some(pos_var.clone()) },
                    body: vec![Statement::Expr(Expr::Variable(pos_var))],
                },
                MatchArm {
                    pattern: Pattern::Variant { name: "None".into(), binding: None },
                    body: vec![Statement::Expr(Expr::Integer(0))],
                },
            ],
        };
        return binary(
            "bsr",
            binary("bsl", raw_i, Expr::Integer(shift)),
            Expr::Integer(shift),
        );
    }

    let u_var = format!("{PREFIX}_sext_u_{tag}");
    let pos_var = format!("{PREFIX}_sext_p_{tag}");
    let neg_var = format!("{PREFIX}_sext_n_{tag}");
    let sign_bit = 1u64 << 63;
    let bnot = |e: Expr| Expr::Unary { operator: "bnot".into(), operand: Box::new(e) };

    let pos_case = Expr::Case {
        scrutinee: Box::new(as_i64(Expr::Variable(u_var.clone()))),
        arms: vec![
            MatchArm {
                pattern: Pattern::Variant { name: "Some".into(), binding: Some(pos_var.clone()) },
                body: vec![Statement::Expr(Expr::Variable(pos_var))],
            },
            MatchArm {
                pattern: Pattern::Variant { name: "None".into(), binding: None },
                body: vec![Statement::Expr(Expr::Integer(0))],
            },
        ],
    };
    let neg_case = Expr::Case {
        scrutinee: Box::new(as_i64(binary(
            "bxor",
            Expr::Variable(u_var.clone()),
            Expr::UnsignedInteger(u64::MAX),
        ))),
        arms: vec![
            MatchArm {
                pattern: Pattern::Variant { name: "Some".into(), binding: Some(neg_var.clone()) },
                body: vec![Statement::Expr(bnot(Expr::Variable(neg_var)))],
            },
            MatchArm {
                pattern: Pattern::Variant { name: "None".into(), binding: None },
                body: vec![Statement::Expr(Expr::Integer(0))],
            },
        ],
    };
    let branch = Expr::Case {
        scrutinee: Box::new(binary(
            "==",
            binary("band", Expr::Variable(u_var.clone()), Expr::UnsignedInteger(sign_bit)),
            Expr::UnsignedInteger(0),
        )),
        arms: vec![
            MatchArm {
                pattern: Pattern::Bool(true),
                body: vec![Statement::Expr(pos_case)],
            },
            MatchArm {
                pattern: Pattern::Wildcard,
                body: vec![Statement::Expr(neg_case)],
            },
        ],
    };
    scoped(
        vec![Statement::Let {
            name: u_var,
            ty: Some(Type { name: "u64".into(), arguments: vec![] }),
            value: u_expr,
        }],
        branch,
    )
}

fn decode_bitfield_signed(
    subject: &str,
    group_base_pos: Expr,
    bit_offset: usize,
    bits: usize,
    little: bool,
    tag: &str,
) -> Expr {
    let u_expr = decode_bitfield_u64(subject, group_base_pos, bit_offset, bits, little);
    sign_extend_u64_expr(u_expr, bits, tag)
}

fn decode_float(subject: &str, pos: Expr, bits: usize, little: bool) -> Expr {
    call(
        "std::binary::read_f64",
        vec![
            call("clone", vec![Expr::Variable(subject.into())]),
            pos,
            Expr::UnsignedInteger(bits as u64),
            Expr::Boolean(little),
        ],
    )
}

/// Emit pure inline byte-indexed UTF-8 (RFC 3629), UTF-16 (BE/LE), or UTF-32 (BE/LE) validation
/// and cursor advancement for `BinaryPattern::test` without `clone(subject)` or C-ABI codec calls.
#[allow(clippy::too_many_arguments)]
fn emit_inline_utf_test(
    kind: SegKind,
    little: bool,
    subject: &str,
    pos_var: &str,
    len_var: &str,
    ok_var: &str,
    bname: &str,
    sizes: &mut PatternSizes,
    tag: &str,
) -> Statement {
    let u64_let = |name: String, value: Expr| Statement::Let {
        name,
        ty: Some(Type { name: "u64".into(), arguments: vec![] }),
        value,
    };
    let set_fail = || vec![Statement::Expr(binary("=", Expr::Variable(ok_var.into()), Expr::Boolean(false)))];
    let adv_pos = |n: usize| {
        Statement::Expr(binary(
            "=",
            Expr::Variable(pos_var.into()),
            add_u64(Expr::Variable(pos_var.into()), n),
        ))
    };
    let rem_expr = || binary("-", Expr::Variable(len_var.into()), Expr::Variable(pos_var.into()));
    let size_slot = sizes.bind(bname);
    let store_cp = |slot: &Option<String>, val: Expr, out: &mut Vec<Statement>| {
        if let Some(s) = slot {
            out.push(Statement::Expr(binary("=", Expr::Variable(s.clone()), val)));
        }
    };

    match kind {
        SegKind::Utf32 => {
            let cp_v = format!("{PREFIX}_u32_{tag}");
            let mut valid_body = Vec::new();
            store_cp(&size_slot, Expr::Variable(cp_v.clone()), &mut valid_body);
            valid_body.push(adv_pos(4));
            let is_scalar = binary(
                "&&",
                binary("<=", Expr::Variable(cp_v.clone()), Expr::UnsignedInteger(0x10FFFF)),
                binary(
                    "||",
                    binary("<", Expr::Variable(cp_v.clone()), Expr::UnsignedInteger(0xD800)),
                    binary(">", Expr::Variable(cp_v.clone()), Expr::UnsignedInteger(0xDFFF)),
                ),
            );
            Statement::If {
                condition: binary("&&", Expr::Variable(ok_var.into()), binary("<=", offset(4), rem_expr())),
                then_body: vec![
                    u64_let(cp_v, decode_bitfield_u64(subject, Expr::Variable(pos_var.into()), 0, 32, little)),
                    Statement::If {
                        condition: is_scalar,
                        then_body: valid_body,
                        else_body: set_fail(),
                    },
                ],
                else_body: set_fail(),
            }
        }
        SegKind::Utf16 => {
            let u1_v = format!("{PREFIX}_u16a_{tag}");
            let u2_v = format!("{PREFIX}_u16b_{tag}");
            let mut bmp_body = Vec::new();
            store_cp(&size_slot, Expr::Variable(u1_v.clone()), &mut bmp_body);
            bmp_body.push(adv_pos(2));

            let mut pair_ok_body = Vec::new();
            if size_slot.is_some() {
                let cp_expr = binary(
                    "+",
                    Expr::UnsignedInteger(0x10000),
                    binary(
                        "bor",
                        binary(
                            "bsl",
                            binary("-", Expr::Variable(u1_v.clone()), Expr::UnsignedInteger(0xD800)),
                            Expr::UnsignedInteger(10),
                        ),
                        binary("-", Expr::Variable(u2_v.clone()), Expr::UnsignedInteger(0xDC00)),
                    ),
                );
                store_cp(&size_slot, cp_expr, &mut pair_ok_body);
            }
            pair_ok_body.push(adv_pos(4));

            let surrogate_branch = Statement::If {
                condition: binary(
                    "&&",
                    binary("<=", Expr::Variable(u1_v.clone()), Expr::UnsignedInteger(0xDBFF)),
                    binary("<=", offset(4), rem_expr()),
                ),
                then_body: vec![
                    u64_let(
                        u2_v.clone(),
                        decode_bitfield_u64(subject, add_u64(Expr::Variable(pos_var.into()), 2), 0, 16, little),
                    ),
                    Statement::If {
                        condition: binary(
                            "&&",
                            binary(">=", Expr::Variable(u2_v.clone()), Expr::UnsignedInteger(0xDC00)),
                            binary("<=", Expr::Variable(u2_v), Expr::UnsignedInteger(0xDFFF)),
                        ),
                        then_body: pair_ok_body,
                        else_body: set_fail(),
                    },
                ],
                else_body: set_fail(),
            };

            Statement::If {
                condition: binary("&&", Expr::Variable(ok_var.into()), binary("<=", offset(2), rem_expr())),
                then_body: vec![
                    u64_let(u1_v.clone(), decode_bitfield_u64(subject, Expr::Variable(pos_var.into()), 0, 16, little)),
                    Statement::If {
                        condition: binary(
                            "||",
                            binary("<", Expr::Variable(u1_v.clone()), Expr::UnsignedInteger(0xD800)),
                            binary(">", Expr::Variable(u1_v), Expr::UnsignedInteger(0xDFFF)),
                        ),
                        then_body: bmp_body,
                        else_body: vec![surrogate_branch],
                    },
                ],
                else_body: set_fail(),
            }
        }
        SegKind::Utf8 => {
            let b0 = format!("{PREFIX}_u8_0_{tag}");
            let b1 = format!("{PREFIX}_u8_1_{tag}");
            let b2 = format!("{PREFIX}_u8_2_{tag}");
            let b3 = format!("{PREFIX}_u8_3_{tag}");
            let cp3 = format!("{PREFIX}_u8_c3_{tag}");
            let cp4 = format!("{PREFIX}_u8_c4_{tag}");
            let is_cont = |v: &str| {
                binary(
                    "==",
                    binary("band", Expr::Variable(v.into()), Expr::UnsignedInteger(0xC0)),
                    Expr::UnsignedInteger(0x80),
                )
            };

            let mut ascii_body = Vec::new();
            store_cp(&size_slot, Expr::Variable(b0.clone()), &mut ascii_body);
            ascii_body.push(adv_pos(1));

            let mut two_ok = Vec::new();
            if size_slot.is_some() {
                let cp2_expr = binary(
                    "bor",
                    binary(
                        "bsl",
                        binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x1F)),
                        Expr::UnsignedInteger(6),
                    ),
                    binary("band", Expr::Variable(b1.clone()), Expr::UnsignedInteger(0x3F)),
                );
                store_cp(&size_slot, cp2_expr, &mut two_ok);
            }
            two_ok.push(adv_pos(2));

            let mut three_ok = Vec::new();
            store_cp(&size_slot, Expr::Variable(cp3.clone()), &mut three_ok);
            three_ok.push(adv_pos(3));

            let mut four_ok = Vec::new();
            store_cp(&size_slot, Expr::Variable(cp4.clone()), &mut four_ok);
            four_ok.push(adv_pos(4));

            let four_branch = Statement::If {
                condition: binary(
                    "&&",
                    binary(">=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xF0)),
                    binary(
                        "&&",
                        binary("<=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xF4)),
                        binary("<=", offset(4), rem_expr()),
                    ),
                ),
                then_body: vec![
                    u64_let(b1.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 1))),
                    u64_let(b2.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 2))),
                    u64_let(b3.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 3))),
                    u64_let(
                        cp4.clone(),
                        binary(
                            "bor",
                            binary(
                                "bsl",
                                binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x07)),
                                Expr::UnsignedInteger(18),
                            ),
                            binary(
                                "bor",
                                binary(
                                    "bsl",
                                    binary("band", Expr::Variable(b1.clone()), Expr::UnsignedInteger(0x3F)),
                                    Expr::UnsignedInteger(12),
                                ),
                                binary(
                                    "bor",
                                    binary(
                                        "bsl",
                                        binary("band", Expr::Variable(b2.clone()), Expr::UnsignedInteger(0x3F)),
                                        Expr::UnsignedInteger(6),
                                    ),
                                    binary("band", Expr::Variable(b3.clone()), Expr::UnsignedInteger(0x3F)),
                                ),
                            ),
                        ),
                    ),
                    Statement::If {
                        condition: binary(
                            "&&",
                            is_cont(&b1),
                            binary(
                                "&&",
                                is_cont(&b2),
                                binary(
                                    "&&",
                                    is_cont(&b3),
                                    binary(
                                        "&&",
                                        binary(">=", Expr::Variable(cp4.clone()), Expr::UnsignedInteger(0x10000)),
                                        binary("<=", Expr::Variable(cp4), Expr::UnsignedInteger(0x10FFFF)),
                                    ),
                                ),
                            ),
                        ),
                        then_body: four_ok,
                        else_body: set_fail(),
                    },
                ],
                else_body: set_fail(),
            };

            let three_branch = Statement::If {
                condition: binary(
                    "&&",
                    binary(">=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xE0)),
                    binary("<=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xEF)),
                ),
                then_body: vec![Statement::If {
                    condition: binary("<=", offset(3), rem_expr()),
                    then_body: vec![
                        u64_let(b1.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 1))),
                        u64_let(b2.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 2))),
                        u64_let(
                            cp3.clone(),
                            binary(
                                "bor",
                                binary(
                                    "bsl",
                                    binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x0F)),
                                    Expr::UnsignedInteger(12),
                                ),
                                binary(
                                    "bor",
                                    binary(
                                        "bsl",
                                        binary("band", Expr::Variable(b1.clone()), Expr::UnsignedInteger(0x3F)),
                                        Expr::UnsignedInteger(6),
                                    ),
                                    binary("band", Expr::Variable(b2.clone()), Expr::UnsignedInteger(0x3F)),
                                ),
                            ),
                        ),
                        Statement::If {
                            condition: binary(
                                "&&",
                                is_cont(&b1),
                                binary(
                                    "&&",
                                    is_cont(&b2),
                                    binary(
                                        "&&",
                                        binary(">=", Expr::Variable(cp3.clone()), Expr::UnsignedInteger(0x800)),
                                        binary(
                                            "||",
                                            binary("<", Expr::Variable(cp3.clone()), Expr::UnsignedInteger(0xD800)),
                                            binary(">", Expr::Variable(cp3), Expr::UnsignedInteger(0xDFFF)),
                                        ),
                                    ),
                                ),
                            ),
                            then_body: three_ok,
                            else_body: set_fail(),
                        },
                    ],
                    else_body: set_fail(),
                }],
                else_body: vec![four_branch],
            };

            let two_branch = Statement::If {
                condition: binary(
                    "&&",
                    binary(">=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xC2)),
                    binary("<=", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xDF)),
                ),
                then_body: vec![Statement::If {
                    condition: binary("<=", offset(2), rem_expr()),
                    then_body: vec![
                        u64_let(b1.clone(), byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), 1))),
                        Statement::If {
                            condition: is_cont(&b1),
                            then_body: two_ok,
                            else_body: set_fail(),
                        },
                    ],
                    else_body: set_fail(),
                }],
                else_body: vec![three_branch],
            };

            Statement::If {
                condition: binary("&&", Expr::Variable(ok_var.into()), binary("<=", offset(1), rem_expr())),
                then_body: vec![
                    u64_let(b0.clone(), byte_at_expr(subject, Expr::Variable(pos_var.into()))),
                    Statement::If {
                        condition: binary("<", Expr::Variable(b0), Expr::UnsignedInteger(0x80)),
                        then_body: ascii_body,
                        else_body: vec![two_branch],
                    },
                ],
                else_body: set_fail(),
            }
        }
        _ => unreachable!(),
    }
}

/// Emit pure inline UTF-8/16/32 codepoint extraction and cursor advancement for `BinaryPattern::capture`
/// (where `test()` has already validated bounds and Unicode scalar well-formedness).
#[allow(clippy::too_many_arguments)]
fn emit_inline_utf_capture<'a>(
    kind: SegKind,
    little: bool,
    subject: &str,
    bname: &'a str,
    pos_var: &str,
    static_pos: &mut Option<usize>,
    pos_var_declared: &mut bool,
    capture: &mut Capture<'a>,
    tag: &str,
) {
    let u64_let = |name: String, value: Expr| Statement::Let {
        name,
        ty: Some(Type { name: "u64".into(), arguments: vec![] }),
        value,
    };
    let adv_pos = |n: usize| {
        Statement::Expr(binary(
            "=",
            Expr::Variable(pos_var.into()),
            add_u64(Expr::Variable(pos_var.into()), n),
        ))
    };

    if kind == SegKind::Utf32 {
        let cur_pos = match *static_pos {
            Some(p) => offset(p),
            None => Expr::Variable(pos_var.into()),
        };
        let need_val = bname != "_" || capture.sizes.slots.contains_key(bname);
        if need_val {
            let val = decode_bitfield_u64(subject, cur_pos, 0, 32, little);
            capture.capture(bname, val);
        }
        if let Some(p) = static_pos {
            *p += 4;
        } else {
            capture.body.push(adv_pos(4));
        }
        return;
    }

    if let Some(p) = static_pos.take() {
        if !*pos_var_declared {
            capture.body.push(u64_let(pos_var.into(), offset(p)));
            *pos_var_declared = true;
        }
    }
    let need_val = bname != "_" || capture.sizes.slots.contains_key(bname);

    match kind {
        SegKind::Utf16 => {
            let u1_v = format!("{PREFIX}_cu16a_{tag}");
            capture.body.push(u64_let(
                u1_v.clone(),
                decode_bitfield_u64(subject, Expr::Variable(pos_var.into()), 0, 16, little),
            ));
            let is_hi = binary(
                "&&",
                binary(">=", Expr::Variable(u1_v.clone()), Expr::UnsignedInteger(0xD800)),
                binary("<=", Expr::Variable(u1_v.clone()), Expr::UnsignedInteger(0xDBFF)),
            );
            if !need_val {
                capture.body.push(Statement::If {
                    condition: is_hi,
                    then_body: vec![adv_pos(4)],
                    else_body: vec![adv_pos(2)],
                });
            } else {
                let cp_v = format!("{PREFIX}_cu16cp_{tag}");
                let u2_v = format!("{PREFIX}_cu16b_{tag}");
                capture.body.push(u64_let(cp_v.clone(), Expr::Variable(u1_v.clone())));
                let cp_pair = binary(
                    "+",
                    Expr::UnsignedInteger(0x10000),
                    binary(
                        "bor",
                        binary(
                            "bsl",
                            binary("-", Expr::Variable(u1_v), Expr::UnsignedInteger(0xD800)),
                            Expr::UnsignedInteger(10),
                        ),
                        binary("-", Expr::Variable(u2_v.clone()), Expr::UnsignedInteger(0xDC00)),
                    ),
                );
                capture.body.push(Statement::If {
                    condition: is_hi,
                    then_body: vec![
                        u64_let(
                            u2_v,
                            decode_bitfield_u64(subject, add_u64(Expr::Variable(pos_var.into()), 2), 0, 16, little),
                        ),
                        Statement::Expr(binary("=", Expr::Variable(cp_v.clone()), cp_pair)),
                        adv_pos(4),
                    ],
                    else_body: vec![adv_pos(2)],
                });
                capture.capture(bname, Expr::Variable(cp_v));
            }
        }
        SegKind::Utf8 => {
            let b0 = format!("{PREFIX}_cu8_0_{tag}");
            capture
                .body
                .push(u64_let(b0.clone(), byte_at_expr(subject, Expr::Variable(pos_var.into()))));
            if !need_val {
                capture.body.push(Statement::If {
                    condition: binary("<", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x80)),
                    then_body: vec![adv_pos(1)],
                    else_body: vec![Statement::If {
                        condition: binary("<", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xE0)),
                        then_body: vec![adv_pos(2)],
                        else_body: vec![Statement::If {
                            condition: binary("<", Expr::Variable(b0), Expr::UnsignedInteger(0xF0)),
                            then_body: vec![adv_pos(3)],
                            else_body: vec![adv_pos(4)],
                        }],
                    }],
                });
            } else {
                let cp_v = format!("{PREFIX}_cu8cp_{tag}");
                capture.body.push(u64_let(cp_v.clone(), Expr::Variable(b0.clone())));
                let b_at = |d: usize| byte_at_expr(subject, add_u64(Expr::Variable(pos_var.into()), d));
                let cp2 = binary(
                    "bor",
                    binary("bsl", binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x1F)), Expr::UnsignedInteger(6)),
                    binary("band", b_at(1), Expr::UnsignedInteger(0x3F)),
                );
                let cp3 = binary(
                    "bor",
                    binary("bsl", binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x0F)), Expr::UnsignedInteger(12)),
                    binary(
                        "bor",
                        binary("bsl", binary("band", b_at(1), Expr::UnsignedInteger(0x3F)), Expr::UnsignedInteger(6)),
                        binary("band", b_at(2), Expr::UnsignedInteger(0x3F)),
                    ),
                );
                let cp4 = binary(
                    "bor",
                    binary("bsl", binary("band", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x07)), Expr::UnsignedInteger(18)),
                    binary(
                        "bor",
                        binary("bsl", binary("band", b_at(1), Expr::UnsignedInteger(0x3F)), Expr::UnsignedInteger(12)),
                        binary(
                            "bor",
                            binary("bsl", binary("band", b_at(2), Expr::UnsignedInteger(0x3F)), Expr::UnsignedInteger(6)),
                            binary("band", b_at(3), Expr::UnsignedInteger(0x3F)),
                        ),
                    ),
                );
                capture.body.push(Statement::If {
                    condition: binary("<", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0x80)),
                    then_body: vec![adv_pos(1)],
                    else_body: vec![Statement::If {
                        condition: binary("<", Expr::Variable(b0.clone()), Expr::UnsignedInteger(0xE0)),
                        then_body: vec![
                            Statement::Expr(binary("=", Expr::Variable(cp_v.clone()), cp2)),
                            adv_pos(2),
                        ],
                        else_body: vec![Statement::If {
                            condition: binary("<", Expr::Variable(b0), Expr::UnsignedInteger(0xF0)),
                            then_body: vec![
                                Statement::Expr(binary("=", Expr::Variable(cp_v.clone()), cp3)),
                                adv_pos(3),
                            ],
                            else_body: vec![
                                Statement::Expr(binary("=", Expr::Variable(cp_v.clone()), cp4)),
                                adv_pos(4),
                            ],
                        }],
                    }],
                });
                capture.capture(bname, Expr::Variable(cp_v));
            }
        }
        _ => unreachable!(),
    }
}

fn seg_byte_len(spec: &SegSpec, sizes: &PatternSizes) -> Option<Expr> {
    if let Some(bytes) = spec.fixed_byte_width() {
        return Some(offset(bytes));
    }
    if spec.kind == SegKind::Binary {
        if let Some(SegSize::Var(var)) = &spec.size {
            let factor = (spec.unit / 8) as u64;
            return Some(if factor == 1 {
                sizes.resolve(var)
            } else {
                binary("*", sizes.resolve(var), Expr::UnsignedInteger(factor))
            });
        }
    }
    None
}

// Keep the predicate shallow even when a UTF-8/16/32 segment represents many bytes.
fn literal_tests(bytes: &[BytePattern], subject: &str, start: usize) -> Option<Expr> {
    match bytes {
        [] | [BytePattern::Binding(_)] => None,
        [BytePattern::Literal(byte)] => {
            Some(binary("==", byte_at(subject, start), Expr::UnsignedInteger(u64::from(*byte))))
        }
        _ => {
            let middle = bytes.len() / 2;
            let left = literal_tests(&bytes[..middle], subject, start);
            let right = literal_tests(&bytes[middle..], subject, start + middle);
            match (left, right) {
                (Some(left), Some(right)) => Some(binary("&&", left, right)),
                (left, right) => left.or(right),
            }
        }
    }
}

impl BinaryPattern {
    pub(super) fn constrained(&self) -> bool {
        if self.segments.is_some() {
            return true;
        }
        self.tail.is_none() || !self.prefix.is_empty()
    }

    pub(super) fn visit_names<'a>(&'a self, visit: &mut (impl FnMut(PatternName<'a>) + ?Sized)) {
        if let Some(segs) = &self.segments {
            for seg in segs {
                if let MatchSegment::Binding { name, spec } = seg {
                    if let Some(SegSize::Var(size)) = &spec.size {
                        visit(PatternName::Size { name: size, pattern_id: &self.id });
                    }
                    visit(PatternName::Bind(name));
                }
            }
            return;
        }
        for byte in &self.prefix {
            if let BytePattern::Binding(name) = byte {
                visit(PatternName::Bind(name));
            }
        }
        if let Some(name) = &self.tail {
            visit(PatternName::Bind(name));
        }
    }

    pub(super) fn binds(&self) -> bool {
        let mut binds = false;
        self.visit_names(&mut |event| binds |= matches!(event, PatternName::Bind(name) if name != "_"));
        binds
    }

    pub(super) fn test_key(&self) -> ElementTest<'_> {
        if self.segments.is_some() {
            return ElementTest::BinarySegmented(&self.id);
        }
        let bytes = self
            .prefix
            .iter()
            .map(|byte| match byte {
                BytePattern::Binding(_) => None,
                BytePattern::Literal(byte) => Some(*byte),
            })
            .collect();
        ElementTest::Binary { bytes, exact: self.tail.is_none() }
    }

    fn source(&self, subject: Expr, phase: &str) -> (String, Vec<Statement>) {
        if let Expr::Variable(name) = subject {
            return (name, Vec::new());
        }
        let name = format!("{PREFIX}_{}_{phase}_binary", self.id);
        let body = vec![binding(name.clone(), subject)];
        (name, body)
    }

    pub(super) fn test(&self, subject: Expr, sizes: &mut PatternSizes) -> Expr {
        let Some(segs) = &self.segments else {
            let (name, body) = self.source(subject, "test");
            let typed = call(MATCH_SHAPE, vec![Expr::Variable(name.clone()), Expr::String("Binary".into())]);
            let length = call("len", vec![typed]);
            let length_check =
                binary(if self.tail.is_some() { ">=" } else { "==" }, length, offset(self.prefix.len()));
            let mut result = match literal_tests(&self.prefix, &name, 0) {
                Some(test) => binary("&&", length_check, test),
                None => length_check,
            };
            for (pos, byte) in self.prefix.iter().enumerate() {
                if let BytePattern::Binding(binding) = byte {
                    if let Some(store) = sizes.store(binding, || byte_at(&name, pos)) {
                        result = binary("&&", result, scoped(vec![store], Expr::Boolean(true)));
                    }
                }
            }
            return if body.is_empty() { result } else { scoped(body, result) };
        };

        let layouts = compute_seg_layouts(segs);
        let (name, mut body) = self.source(subject, "test");
        let typed = call(MATCH_SHAPE, vec![Expr::Variable(name.clone()), Expr::String("Binary".into())]);
        let len_var = format!("{PREFIX}_{}_len", self.id);
        body.push(binding(len_var.clone(), call("len", vec![typed])));

        // Compute the static fixed-width prefix before the first dynamic segment (Var binary or Utf8/16/32).
        let mut static_prefix_bytes = 0usize;
        let mut first_dynamic_idx = segs.len();
        for (idx, seg) in segs.iter().enumerate() {
            match seg {
                MatchSegment::LiteralBytes(_) | MatchSegment::LiteralInt { .. } | MatchSegment::LiteralFloat { .. } => {
                    static_prefix_bytes += layouts[idx].byte_advance;
                }
                MatchSegment::Binding { spec, .. } => match spec.kind {
                    SegKind::Integer | SegKind::Float => {
                        static_prefix_bytes += layouts[idx].byte_advance;
                    }
                    SegKind::Binary => {
                        if spec.fixed_byte_width().is_some() {
                            static_prefix_bytes += layouts[idx].byte_advance;
                        } else {
                            first_dynamic_idx = idx;
                            break;
                        }
                    }
                    SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => {
                        first_dynamic_idx = idx;
                        break;
                    }
                },
            }
        }

        // Fast path: fixed-width prefix + optional single var-sized binary + optional trailing unsized tail.
        let trailing_var_binary: Option<(&str, u64, bool)> = match segs.get(first_dynamic_idx) {
            Some(MatchSegment::Binding {
                spec: SegSpec { kind: SegKind::Binary, size: Some(SegSize::Var(var)), unit, .. },
                ..
            }) => {
                let factor = (*unit / 8) as u64;
                if first_dynamic_idx + 1 == segs.len() {
                    Some((var.as_str(), factor, false))
                } else if first_dynamic_idx + 2 == segs.len()
                    && matches!(
                        &segs[first_dynamic_idx + 1],
                        MatchSegment::Binding { spec: SegSpec { kind: SegKind::Binary, size: None, .. }, .. }
                    )
                {
                    Some((var.as_str(), factor, true))
                } else {
                    None
                }
            }
            _ => None,
        };
        let tail_only_after_static = first_dynamic_idx == segs.len()
            || (first_dynamic_idx + 1 == segs.len()
                && matches!(
                    &segs[first_dynamic_idx],
                    MatchSegment::Binding { spec: SegSpec { kind: SegKind::Binary, size: None, .. }, .. }
                ));
        if tail_only_after_static || trailing_var_binary.is_some() {
            let has_tail = first_dynamic_idx < segs.len();
            let mut cond = binary(
                if has_tail { ">=" } else { "==" },
                Expr::Variable(len_var.clone()),
                offset(static_prefix_bytes),
            );
            let mut pos = 0usize;
            for (idx, seg) in segs[..first_dynamic_idx].iter().enumerate() {
                let lay = layouts[idx];
                match seg {
                    MatchSegment::LiteralBytes(raw) => {
                        for (i, &b) in raw.iter().enumerate() {
                            let cmp = binary("==", byte_at(&name, pos + i), Expr::UnsignedInteger(u64::from(b)));
                            cond = binary("&&", cond, cmp);
                        }
                    }
                    MatchSegment::LiteralInt { signed_val, unsigned_val, spec } => {
                        let bits = spec.fixed_bit_width().unwrap_or(8);
                        let tag = format!("{}_tf_{idx}", self.id);
                        let decoded = if spec.signed {
                            decode_bitfield_signed(&name, offset(pos), lay.bit_offset, bits, spec.little, &tag)
                        } else {
                            decode_bitfield_u64(&name, offset(pos), lay.bit_offset, bits, spec.little)
                        };
                        let expected = if spec.signed {
                            Expr::Integer(*signed_val)
                        } else {
                            Expr::UnsignedInteger(unsigned_val.unwrap_or(*signed_val as u64))
                        };
                        cond = binary("&&", cond, binary("==", decoded, expected));
                    }
                    MatchSegment::LiteralFloat { value, spec } => {
                        let bits = spec.fixed_bit_width().unwrap_or(64);
                        let decoded = decode_float(&name, offset(pos), bits, spec.little);
                        cond = binary("&&", cond, binary("==", decoded, float_literal_expr(*value)));
                    }
                    MatchSegment::Binding { name: binding, spec } => {
                        if spec.kind == SegKind::Integer && !spec.signed {
                            let bits = spec.fixed_bit_width().unwrap_or(8);
                            if let Some(store) = sizes.store(binding, || {
                                decode_bitfield_u64(&name, offset(pos), lay.bit_offset, bits, spec.little)
                            }) {
                                cond = binary("&&", cond, scoped(vec![store], Expr::Boolean(true)));
                            }
                        }
                    }
                }
                pos += lay.byte_advance;
            }
            if let Some((var, factor, var_has_tail)) = trailing_var_binary {
                let rem = if static_prefix_bytes == 0 {
                    Expr::Variable(len_var)
                } else {
                    binary("-", Expr::Variable(len_var), offset(static_prefix_bytes))
                };
                let size_expr = sizes.resolve(var);
                let len_check = if factor <= 1 {
                    binary(if var_has_tail { "<=" } else { "==" }, size_expr, rem)
                } else if var_has_tail {
                    binary("<=", size_expr, binary("/", rem, Expr::UnsignedInteger(factor)))
                } else {
                    binary(
                        "&&",
                        binary("==", binary("%", rem.clone(), Expr::UnsignedInteger(factor)), Expr::UnsignedInteger(0)),
                        binary("==", size_expr, binary("/", rem, Expr::UnsignedInteger(factor))),
                    )
                };
                cond = binary("&&", cond, len_check);
            }
            return scoped(body, cond);
        }

        let pos_var = format!("{PREFIX}_{}_pos", self.id);
        let ok_var = format!("{PREFIX}_{}_ok", self.id);
        body.push(Statement::Let {
            name: pos_var.clone(),
            ty: Some(Type { name: "u64".into(), arguments: vec![] }),
            value: offset(static_prefix_bytes),
        });

        // Fold the entire static prefix into ONE bounds check + flat literal checks + size var decodes.
        let mut prefix_ok = binary(">=", Expr::Variable(len_var.clone()), offset(static_prefix_bytes));
        let mut static_pos = 0usize;
        let mut prefix_size_inits = Vec::new();
        for (idx, seg) in segs[..first_dynamic_idx].iter().enumerate() {
            let lay = layouts[idx];
            match seg {
                MatchSegment::LiteralBytes(raw) => {
                    for (i, &b) in raw.iter().enumerate() {
                        let cmp = binary("==", byte_at(&name, static_pos + i), Expr::UnsignedInteger(u64::from(b)));
                        prefix_ok = binary("&&", prefix_ok, cmp);
                    }
                }
                MatchSegment::LiteralInt { signed_val, unsigned_val, spec } => {
                    let bits = spec.fixed_bit_width().unwrap_or(8);
                    let tag = format!("{}_tp_{idx}", self.id);
                    let decoded = if spec.signed {
                        decode_bitfield_signed(&name, offset(static_pos), lay.bit_offset, bits, spec.little, &tag)
                    } else {
                        decode_bitfield_u64(&name, offset(static_pos), lay.bit_offset, bits, spec.little)
                    };
                    let expected = if spec.signed {
                        Expr::Integer(*signed_val)
                    } else {
                        Expr::UnsignedInteger(unsigned_val.unwrap_or(*signed_val as u64))
                    };
                    prefix_ok = binary("&&", prefix_ok, binary("==", decoded, expected));
                }
                MatchSegment::LiteralFloat { value, spec } => {
                    let bits = spec.fixed_bit_width().unwrap_or(64);
                    let decoded = decode_float(&name, offset(static_pos), bits, spec.little);
                    prefix_ok = binary("&&", prefix_ok, binary("==", decoded, float_literal_expr(*value)));
                }
                MatchSegment::Binding { name: bname, spec } => {
                    if spec.kind == SegKind::Integer && !spec.signed {
                        let bits = spec.fixed_bit_width().unwrap_or(8);
                        if let Some(store) = sizes.store(bname, || {
                            decode_bitfield_u64(&name, offset(static_pos), lay.bit_offset, bits, spec.little)
                        }) {
                            prefix_size_inits.push(store);
                        }
                    }
                }
            }
            static_pos += lay.byte_advance;
        }
        body.push(binding(ok_var.clone(), prefix_ok));
        if !prefix_size_inits.is_empty() {
            body.push(Statement::If {
                condition: Expr::Variable(ok_var.clone()),
                then_body: prefix_size_inits,
                else_body: Vec::new(),
            });
        }

        let mut has_tail = false;
        for (idx, seg) in segs.iter().enumerate().skip(first_dynamic_idx) {
            let lay = layouts[idx];
            match seg {
                MatchSegment::LiteralBytes(raw) => {
                    let count = raw.len();
                    let rem = binary("-", Expr::Variable(len_var.clone()), Expr::Variable(pos_var.clone()));
                    let mut then_body = Vec::new();
                    for (i, &b) in raw.iter().enumerate() {
                        let cmp = binary(
                            "==",
                            byte_at_expr(&name, add_u64(Expr::Variable(pos_var.clone()), i)),
                            Expr::UnsignedInteger(u64::from(b)),
                        );
                        then_body.push(Statement::Expr(binary(
                            "=",
                            Expr::Variable(ok_var.clone()),
                            binary("&&", Expr::Variable(ok_var.clone()), cmp),
                        )));
                    }
                    then_body.push(Statement::Expr(binary(
                        "=",
                        Expr::Variable(pos_var.clone()),
                        add_u64(Expr::Variable(pos_var.clone()), count),
                    )));
                    body.push(Statement::If {
                        condition: binary("&&", Expr::Variable(ok_var.clone()), binary("<=", offset(count), rem)),
                        then_body,
                        else_body: vec![Statement::Expr(binary("=", Expr::Variable(ok_var.clone()), Expr::Boolean(false)))],
                    });
                }
                MatchSegment::LiteralInt { signed_val, unsigned_val, spec } => {
                    let bits = spec.fixed_bit_width().unwrap_or(8);
                    let tag = format!("{}_td_{idx}", self.id);
                    let decoded = if spec.signed {
                        decode_bitfield_signed(
                            &name,
                            Expr::Variable(pos_var.clone()),
                            lay.bit_offset,
                            bits,
                            spec.little,
                            &tag,
                        )
                    } else {
                        decode_bitfield_u64(&name, Expr::Variable(pos_var.clone()), lay.bit_offset, bits, spec.little)
                    };
                    let expected = if spec.signed {
                        Expr::Integer(*signed_val)
                    } else {
                        Expr::UnsignedInteger(unsigned_val.unwrap_or(*signed_val as u64))
                    };
                    let mut then_body = vec![Statement::Expr(binary(
                        "=",
                        Expr::Variable(ok_var.clone()),
                        binary("==", decoded, expected),
                    ))];
                    if lay.byte_advance > 0 {
                        then_body.push(Statement::Expr(binary(
                            "=",
                            Expr::Variable(pos_var.clone()),
                            add_u64(Expr::Variable(pos_var.clone()), lay.byte_advance),
                        )));
                    }
                    if lay.group_first_bytes > 0 {
                        let rem = binary("-", Expr::Variable(len_var.clone()), Expr::Variable(pos_var.clone()));
                        body.push(Statement::If {
                            condition: binary(
                                "&&",
                                Expr::Variable(ok_var.clone()),
                                binary("<=", offset(lay.group_first_bytes), rem),
                            ),
                            then_body,
                            else_body: vec![Statement::Expr(binary(
                                "=",
                                Expr::Variable(ok_var.clone()),
                                Expr::Boolean(false),
                            ))],
                        });
                    } else {
                        body.push(Statement::If {
                            condition: Expr::Variable(ok_var.clone()),
                            then_body,
                            else_body: Vec::new(),
                        });
                    }
                }
                MatchSegment::LiteralFloat { value, spec } => {
                    let bits = spec.fixed_bit_width().unwrap_or(64);
                    let nbytes = bits / 8;
                    let rem = binary("-", Expr::Variable(len_var.clone()), Expr::Variable(pos_var.clone()));
                    let decoded = decode_float(&name, Expr::Variable(pos_var.clone()), bits, spec.little);
                    body.push(Statement::If {
                        condition: binary("&&", Expr::Variable(ok_var.clone()), binary("<=", offset(nbytes), rem)),
                        then_body: vec![
                            Statement::Expr(binary(
                                "=",
                                Expr::Variable(ok_var.clone()),
                                binary("==", decoded, float_literal_expr(*value)),
                            )),
                            Statement::Expr(binary(
                                "=",
                                Expr::Variable(pos_var.clone()),
                                add_u64(Expr::Variable(pos_var.clone()), nbytes),
                            )),
                        ],
                        else_body: vec![Statement::Expr(binary("=", Expr::Variable(ok_var.clone()), Expr::Boolean(false)))],
                    });
                }
                MatchSegment::Binding { name: bname, spec } => match spec.kind {
                    SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => {
                        let tag = format!("{}_tutf_{idx}", self.id);
                        body.push(emit_inline_utf_test(
                            spec.kind,
                            spec.little,
                            &name,
                            &pos_var,
                            &len_var,
                            &ok_var,
                            bname,
                            sizes,
                            &tag,
                        ));
                    }
                    SegKind::Binary if spec.size.is_none() => {
                        has_tail = true;
                    }
                    SegKind::Integer => {
                        let bits = spec.fixed_bit_width().unwrap_or(8);
                        let mut then_body = Vec::new();
                        if !spec.signed {
                            if let Some(store) = sizes.store(bname, || {
                                decode_bitfield_u64(
                                    &name,
                                    Expr::Variable(pos_var.clone()),
                                    lay.bit_offset,
                                    bits,
                                    spec.little,
                                )
                            }) {
                                then_body.push(store);
                            }
                        }
                        if lay.byte_advance > 0 {
                            then_body.push(Statement::Expr(binary(
                                "=",
                                Expr::Variable(pos_var.clone()),
                                add_u64(Expr::Variable(pos_var.clone()), lay.byte_advance),
                            )));
                        }
                        if lay.group_first_bytes > 0 {
                            let rem = binary("-", Expr::Variable(len_var.clone()), Expr::Variable(pos_var.clone()));
                            body.push(Statement::If {
                                condition: binary(
                                    "&&",
                                    Expr::Variable(ok_var.clone()),
                                    binary("<=", offset(lay.group_first_bytes), rem),
                                ),
                                then_body,
                                else_body: vec![Statement::Expr(binary(
                                    "=",
                                    Expr::Variable(ok_var.clone()),
                                    Expr::Boolean(false),
                                ))],
                            });
                        } else if !then_body.is_empty() {
                            body.push(Statement::If {
                                condition: Expr::Variable(ok_var.clone()),
                                then_body,
                                else_body: Vec::new(),
                            });
                        }
                    }
                    _ => {
                        let seg_len = seg_byte_len(spec, sizes).unwrap_or(offset(1));
                        let rem = binary("-", Expr::Variable(len_var.clone()), Expr::Variable(pos_var.clone()));
                        let fits = match (&spec.kind, &spec.size) {
                            (SegKind::Binary, Some(SegSize::Var(var))) => {
                                let factor = (spec.unit / 8) as u64;
                                if factor <= 1 {
                                    binary("<=", sizes.resolve(var), rem)
                                } else {
                                    binary("<=", sizes.resolve(var), binary("/", rem, Expr::UnsignedInteger(factor)))
                                }
                            }
                            _ => binary("<=", seg_len.clone(), rem),
                        };
                        let then_body = vec![Statement::Expr(binary(
                            "=",
                            Expr::Variable(pos_var.clone()),
                            binary("+", Expr::Variable(pos_var.clone()), seg_len),
                        ))];
                        body.push(Statement::If {
                            condition: binary("&&", Expr::Variable(ok_var.clone()), fits),
                            then_body,
                            else_body: vec![Statement::Expr(binary(
                                "=",
                                Expr::Variable(ok_var.clone()),
                                Expr::Boolean(false),
                            ))],
                        });
                    }
                },
            }
        }

        let final_expr = if has_tail {
            Expr::Variable(ok_var)
        } else {
            binary("&&", Expr::Variable(ok_var), binary("==", Expr::Variable(pos_var), Expr::Variable(len_var)))
        };
        scoped(body, final_expr)
    }

    pub(super) fn capture<'a>(&'a self, capture: &mut Capture<'a>, subject: Expr, phase: &str) {
        let Some(segs) = &self.segments else {
            let (name, body) = self.source(subject, phase);
            capture.body.extend(body);
            for (position, byte) in self.prefix.iter().enumerate() {
                if let BytePattern::Binding(binding) = byte {
                    capture.capture(binding, byte_at(&name, position));
                }
            }
            if let Some(tail) = &self.tail {
                capture.capture(tail, call(MATCH_INDEXED_TAIL, vec![Expr::Variable(name), offset(self.prefix.len())]));
            }
            return;
        };

        let layouts = compute_seg_layouts(segs);
        let (name, body) = self.source(subject, phase);
        capture.body.extend(body);
        let pos_var = format!("{PREFIX}_{}_{phase}_pos", self.id);
        let mut static_pos: Option<usize> = Some(0);
        let mut pos_var_declared = false;

        let advance_cursor = |static_pos: &mut Option<usize>, body: &mut Vec<Statement>, delta: usize| {
            if delta == 0 {
                return;
            }
            if let Some(p) = static_pos {
                *p += delta;
            } else {
                body.push(Statement::Expr(binary(
                    "=",
                    Expr::Variable(pos_var.clone()),
                    add_u64(Expr::Variable(pos_var.clone()), delta),
                )));
            }
        };

        for (idx, seg) in segs.iter().enumerate() {
            let lay = layouts[idx];
            let cur_pos = match static_pos {
                Some(p) => offset(p),
                None => Expr::Variable(pos_var.clone()),
            };
            match seg {
                MatchSegment::LiteralBytes(_) | MatchSegment::LiteralInt { .. } | MatchSegment::LiteralFloat { .. } => {
                    advance_cursor(&mut static_pos, &mut capture.body, lay.byte_advance);
                }
                MatchSegment::Binding { name: bname, spec } => match spec.kind {
                    SegKind::Integer => {
                        let bits = spec.fixed_bit_width().unwrap_or(8);
                        if bname != "_" {
                            let tag = format!("{}_{phase}_c_{idx}", self.id);
                            let val = if spec.signed {
                                decode_bitfield_signed(&name, cur_pos, lay.bit_offset, bits, spec.little, &tag)
                            } else if bits == 64 && segs.len() == 1 {
                                // The pattern guard already proved the entire binary is eight bytes.
                                call(
                                    "std::binary::unpack_u64",
                                    vec![call("clone", vec![Expr::Variable(name.clone())]), Expr::Boolean(spec.little)],
                                )
                            } else {
                                decode_bitfield_u64(&name, cur_pos, lay.bit_offset, bits, spec.little)
                            };
                            capture.capture(bname, val);
                        }
                        advance_cursor(&mut static_pos, &mut capture.body, lay.byte_advance);
                    }
                    SegKind::Float => {
                        let bits = spec.fixed_bit_width().unwrap_or(64);
                        if bname != "_" {
                            let val = decode_float(&name, cur_pos, bits, spec.little);
                            capture.capture(bname, val);
                        }
                        advance_cursor(&mut static_pos, &mut capture.body, lay.byte_advance);
                    }
                    SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => {
                        let tag = format!("{}_{phase}_cutf_{idx}", self.id);
                        emit_inline_utf_capture(
                            spec.kind,
                            spec.little,
                            &name,
                            bname,
                            &pos_var,
                            &mut static_pos,
                            &mut pos_var_declared,
                            capture,
                            &tag,
                        );
                    }
                    SegKind::Binary => {
                        if let Some(fixed_bytes) = spec.fixed_byte_width() {
                            if bname != "_" {
                                let end_expr = add_u64(cur_pos.clone(), fixed_bytes);
                                let sliced =
                                    call("binary_slice", vec![Expr::Variable(name.clone()), cur_pos, end_expr]);
                                capture.capture(bname, sliced);
                            }
                            advance_cursor(&mut static_pos, &mut capture.body, fixed_bytes);
                        } else if matches!(&spec.size, Some(SegSize::Var(_))) {
                            let seg_len = seg_byte_len(spec, &capture.sizes).expect("variable binary segment");
                            let end_var = format!("{PREFIX}_{}_{phase}_end_{idx}", self.id);
                            capture.body.push(Statement::Let {
                                name: end_var.clone(),
                                ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                                value: binary("+", cur_pos.clone(), seg_len),
                            });
                            if bname != "_" {
                                let sliced = call(
                                    "binary_slice",
                                    vec![Expr::Variable(name.clone()), cur_pos, Expr::Variable(end_var.clone())],
                                );
                                capture.capture(bname, sliced);
                            }
                            static_pos = None;
                            if !pos_var_declared {
                                capture.body.push(Statement::Let {
                                    name: pos_var.clone(),
                                    ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                                    value: Expr::Variable(end_var),
                                });
                                pos_var_declared = true;
                            } else {
                                capture.body.push(Statement::Expr(binary(
                                    "=",
                                    Expr::Variable(pos_var.clone()),
                                    Expr::Variable(end_var),
                                )));
                            }
                        } else if bname != "_" {
                            let rest = call(
                                "binary_slice",
                                vec![
                                    Expr::Variable(name.clone()),
                                    cur_pos,
                                    call("len", vec![Expr::Variable(name.clone())]),
                                ],
                            );
                            capture.capture(bname, rest);
                        }
                    }
                },
            }
        }
    }
}

/// Track exact lengths and a covered suffix of all possible lengths. Literal
/// bytes and repeated names restrict a pattern beyond its length.
#[derive(Default)]
pub(super) struct BinaryCoverage {
    exact: HashSet<usize>,
    from: Option<usize>,
}

impl BinaryCoverage {
    pub(super) fn add(&mut self, pattern: &BinaryPattern, repeated: bool) -> bool {
        let (length, tail, has_dynamic, constrained) = if let Some(segs) = &pattern.segments {
            let layouts = compute_seg_layouts(segs);
            let mut min_bytes = 0usize;
            let mut has_tail = false;
            let mut has_dynamic = false;
            let mut constrained = repeated;
            for (idx, seg) in segs.iter().enumerate() {
                let adv = layouts[idx].byte_advance;
                match seg {
                    MatchSegment::LiteralBytes(_) | MatchSegment::LiteralInt { .. } | MatchSegment::LiteralFloat { .. } => {
                        min_bytes += adv;
                        constrained = true;
                    }
                    MatchSegment::Binding { spec, .. } => match spec.kind {
                        SegKind::Binary if spec.size.is_none() => {
                            has_tail = true;
                        }
                        SegKind::Integer | SegKind::Float => {
                            min_bytes += adv;
                        }
                        SegKind::Binary => {
                            if spec.fixed_byte_width().is_some() {
                                min_bytes += adv;
                            } else {
                                has_dynamic = true;
                                constrained = true;
                            }
                        }
                        SegKind::Utf8 => {
                            min_bytes += 1;
                            has_dynamic = true;
                            constrained = true;
                        }
                        SegKind::Utf16 => {
                            min_bytes += 2;
                            has_dynamic = true;
                            constrained = true;
                        }
                        SegKind::Utf32 => {
                            min_bytes += 4;
                            constrained = true;
                        }
                    },
                }
            }
            (min_bytes, has_tail, has_dynamic, constrained)
        } else {
            let constrained = repeated || pattern.prefix.iter().any(|byte| matches!(byte, BytePattern::Literal(_)));
            (pattern.prefix.len(), pattern.tail.is_some(), false, constrained)
        };
        if self.from.is_some_and(|from| length >= from) || (!has_dynamic && !tail && self.exact.contains(&length)) {
            return false;
        }
        if !constrained && !has_dynamic {
            if tail {
                self.from = Some(length);
            } else {
                self.exact.insert(length);
            }
            if let Some(from) = &mut self.from {
                while *from > 0 && self.exact.remove(&(*from - 1)) {
                    *from -= 1;
                }
            }
        }
        true
    }

    pub(super) fn complete(&self) -> bool {
        self.from == Some(0)
    }
}

pub(crate) enum ExtQualifier {
    Std(Qualifier),
    SegBinary { pat: BinaryPattern, iterable: Expr },
}

impl Parser<'_> {
    pub(crate) fn ext_qualifiers(&mut self, close: &str) -> Result<Vec<ExtQualifier>, Diagnostic> {
        let mut qualifiers = Vec::new();
        while !self.at(close) && !self.eof() {
            let next = self.tokens.get(self.pos + 1).map(|token| token.kind.clone());
            let next2 = self.tokens.get(self.pos + 2).map(|token| token.kind.clone());
            let next3 = self.tokens.get(self.pos + 3).map(|token| token.kind.clone());
            let qualifier = if self.at("<<") {
                let is_plain_byte_gen = matches!(
                    (&next, &next2, &next3),
                    (Some(Kind::Ident(w)), Some(Kind::Symbol(">>")), Some(Kind::Symbol("<=")))
                        if !matches!(w.as_str(), "true" | "false")
                );
                if is_plain_byte_gen {
                    self.advance(); // <<
                    let name = self.name()?;
                    self.expect(">>")?;
                    self.expect("<=")?;
                    ExtQualifier::Std(Qualifier::BinaryGenerate {
                        name,
                        iterable: self.expression(0)?,
                    })
                } else {
                    let pat = self.binary_pattern()?;
                    self.expect("<=")?;
                    let iterable = self.expression(0)?;
                    ExtQualifier::SegBinary { pat, iterable }
                }
            } else if matches!(next, Some(Kind::Symbol("<-"))) {
                let name = self.name()?;
                self.expect("<-")?;
                let (expr, moved_tmp) = self.parse_traversal_iterable(false)?;
                let iterable = match moved_tmp {
                    Some(tmp) => Self::wrap_move_iterable_expr(expr, tmp),
                    None => expr,
                };
                ExtQualifier::Std(Qualifier::Generate { name, iterable })
            } else if matches!(next, Some(Kind::Symbol(":="))) {
                let key = self.name()?;
                self.expect(":=")?;
                let value = self.name()?;
                self.expect("<-")?;
                let (expr, moved_tmp) = self.parse_traversal_iterable(false)?;
                let iterable = match moved_tmp {
                    Some(tmp) => Self::wrap_move_iterable_expr(expr, tmp),
                    None => expr,
                };
                ExtQualifier::Std(Qualifier::MapGenerate { key, value, iterable })
            } else {
                ExtQualifier::Std(Qualifier::Filter(self.expression(0)?))
            };
            qualifiers.push(qualifier);
            if !self.eat(",") {
                break;
            }
        }
        self.expect(close)?;
        Ok(qualifiers)
    }

    fn build_seg_binary_while_loop(
        &mut self,
        mut pat: BinaryPattern,
        iterable: Expr,
        inner_body: Vec<Statement>,
    ) -> Result<Statement, Diagnostic> {
        let qid = self.binding_id();
        let cur_bin = format!("__cel_bgen_cur_{qid}");
        let next_bin = format!("__cel_bgen_next_{qid}");
        let done_var = format!("__cel_bgen_done_{qid}");
        if let Err(msg) = pat.prepare_for_generator(next_bin.clone()) {
            return self.fail(msg);
        }
        let mut match_body = vec![Statement::Expr(binary(
            "=",
            Expr::Variable(cur_bin.clone()),
            Expr::Variable(next_bin),
        ))];
        match_body.extend(inner_body);
        let arms = vec![
            CaseArm {
                pattern: CasePattern::Aggregate(ListElement::Binary(pat)),
                guard: None,
                body: match_body,
            },
            CaseArm {
                pattern: CasePattern::Ordinary(Pattern::Wildcard),
                guard: None,
                body: vec![Statement::Expr(binary("=", Expr::Variable(done_var.clone()), Expr::Boolean(true)))],
            },
        ];
        let case_expr = self.lower_list_case(call("clone", vec![Expr::Variable(cur_bin.clone())]), arms, &qid)?;
        let case_stmt = match case_expr {
            Expr::Case { scrutinee, arms } => Self::lower_case(*scrutinee, arms, false),
            other => Statement::Expr(other),
        };
        Ok(Statement::Block(vec![
            Statement::Let {
                name: cur_bin.clone(),
                ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                value: call("clone", vec![iterable]),
            },
            Statement::Let {
                name: done_var.clone(),
                ty: Some(Type { name: "bool".into(), arguments: vec![] }),
                value: Expr::Boolean(false),
            },
            Statement::While {
                condition: Expr::Unary {
                    operator: "!".into(),
                    operand: Box::new(Expr::Variable(done_var)),
                },
                body: vec![case_stmt],
            },
        ]))
    }

    #[allow(clippy::type_complexity)]
    fn lower_ext_qualifiers_for_collection(
        &mut self,
        ext_quals: Vec<ExtQualifier>,
    ) -> Result<(Vec<Qualifier>, Vec<(String, Statement)>), Diagnostic> {
        fn wrap_unwraps(unwraps: &[(String, Statement)], expr: Expr) -> Expr {
            if unwraps.is_empty() {
                return expr;
            }
            let mut stmts: Vec<Statement> = unwraps.iter().map(|(_, s)| s.clone()).collect();
            stmts.push(Statement::Expr(expr));
            Parser::wrap_expr_block(stmts)
        }

        let mut out_quals = Vec::with_capacity(ext_quals.len());
        let mut active_unwraps: Vec<(String, Statement)> = Vec::new();
        for eq in ext_quals {
            match eq {
                ExtQualifier::Std(Qualifier::Filter(cond)) => {
                    out_quals.push(Qualifier::Filter(wrap_unwraps(&active_unwraps, cond)));
                }
                ExtQualifier::Std(Qualifier::Generate { name, iterable }) => {
                    let it = wrap_unwraps(&active_unwraps, iterable);
                    active_unwraps.retain(|(n, _)| n != &name);
                    out_quals.push(Qualifier::Generate { name, iterable: it });
                }
                ExtQualifier::Std(Qualifier::BinaryGenerate { name, iterable }) => {
                    let it = wrap_unwraps(&active_unwraps, iterable);
                    active_unwraps.retain(|(n, _)| n != &name);
                    out_quals.push(Qualifier::BinaryGenerate { name, iterable: it });
                }
                ExtQualifier::Std(Qualifier::MapGenerate { key, value, iterable }) => {
                    let it = wrap_unwraps(&active_unwraps, iterable);
                    active_unwraps.retain(|(n, _)| n != &key && n != &value);
                    out_quals.push(Qualifier::MapGenerate { key, value, iterable: it });
                }
                ExtQualifier::SegBinary { pat, iterable } => {
                    let it = wrap_unwraps(&active_unwraps, iterable);
                    let qid = self.binding_id();
                    let items_var = format!("__cel_bgen_items_{qid}");
                    let mut probe_pat = pat.clone();
                    let bindings = match probe_pat.prepare_for_generator("_".into()) {
                        Ok(b) => b,
                        Err(msg) => return self.fail(msg),
                    };
                    for (bname, _) in &bindings {
                        active_unwraps.retain(|(n, _)| n != bname);
                    }
                    let (elem_ty, push_val, gen_var, new_unwraps) = match bindings.len() {
                        0 => (
                            Type { name: "u64".into(), arguments: vec![] },
                            Expr::UnsignedInteger(0),
                            "_".to_string(),
                            Vec::new(),
                        ),
                        1 => {
                            let (bname, bty) = bindings.into_iter().next().unwrap();
                            (bty, Expr::Variable(bname.clone()), bname, Vec::new())
                        }
                        arity => {
                            let tup_var = format!("__cel_bgen_tup_{qid}");
                            let elem_ty = Type {
                                name: TUPLE_TYPE.into(),
                                arguments: bindings.iter().map(|(_, t)| t.clone()).collect(),
                            };
                            let push_val = Expr::Record {
                                name: TUPLE_TYPE.into(),
                                fields: bindings
                                    .iter()
                                    .enumerate()
                                    .map(|(i, (b, _))| (tuple_field(arity, i), Expr::Variable(b.clone())))
                                    .collect(),
                            };
                            let unwraps = bindings
                                .into_iter()
                                .enumerate()
                                .map(|(i, (b, _))| {
                                    let stmt = Statement::Let {
                                        name: b.clone(),
                                        ty: None,
                                        value: call(
                                            "clone",
                                            vec![Expr::Field {
                                                base: Box::new(Expr::Variable(tup_var.clone())),
                                                name: tuple_field(arity, i),
                                            }],
                                        ),
                                    };
                                    (b, stmt)
                                })
                                .collect();
                            (elem_ty, push_val, tup_var, unwraps)
                        }
                    };
                    let push_stmt = Statement::Expr(call(
                        "vec_push",
                        vec![Expr::Variable(items_var.clone()), push_val],
                    ));
                    let loop_stmt = self.build_seg_binary_while_loop(pat, it, vec![push_stmt])?;
                    let items_expr = Self::wrap_expr_block(vec![
                        Statement::Let {
                            name: items_var.clone(),
                            ty: Some(Type { name: "Vec".into(), arguments: vec![elem_ty] }),
                            value: call("vec_new", vec![]),
                        },
                        loop_stmt,
                        Statement::Expr(Expr::Variable(items_var)),
                    ]);
                    out_quals.push(Qualifier::Generate { name: gen_var, iterable: items_expr });
                    active_unwraps.extend(new_unwraps);
                }
            }
        }
        Ok((out_quals, active_unwraps))
    }

    pub(crate) fn lower_list_comprehension(&mut self, first: Expr) -> Result<Expr, Diagnostic> {
        let ext_quals = self.ext_qualifiers("]")?;
        if ext_quals.iter().all(|q| matches!(q, ExtQualifier::Std(_))) {
            let qualifiers = ext_quals
                .into_iter()
                .map(|q| match q {
                    ExtQualifier::Std(s) => s,
                    _ => unreachable!(),
                })
                .collect();
            return Ok(Expr::Comprehension {
                output: ComprehensionOutput::List(Box::new(first)),
                qualifiers,
            });
        }
        let (qualifiers, unwraps) = self.lower_ext_qualifiers_for_collection(ext_quals)?;
        let out = if unwraps.is_empty() {
            first
        } else {
            let mut stmts: Vec<Statement> = unwraps.into_iter().map(|(_, s)| s).collect();
            stmts.push(Statement::Expr(first));
            Self::wrap_expr_block(stmts)
        };
        Ok(Expr::Comprehension {
            output: ComprehensionOutput::List(Box::new(out)),
            qualifiers,
        })
    }

    pub(crate) fn lower_map_comprehension(&mut self, key: Expr, value: Expr) -> Result<Expr, Diagnostic> {
        let ext_quals = self.ext_qualifiers("}")?;
        if ext_quals.iter().all(|q| matches!(q, ExtQualifier::Std(_))) {
            let qualifiers = ext_quals
                .into_iter()
                .map(|q| match q {
                    ExtQualifier::Std(s) => s,
                    _ => unreachable!(),
                })
                .collect();
            return Ok(Expr::Comprehension {
                output: ComprehensionOutput::Map { key: Box::new(key), value: Box::new(value) },
                qualifiers,
            });
        }
        let (qualifiers, unwraps) = self.lower_ext_qualifiers_for_collection(ext_quals)?;
        let (k_out, v_out) = if unwraps.is_empty() {
            (key, value)
        } else {
            let mut k_stmts: Vec<Statement> = unwraps.iter().map(|(_, s)| s.clone()).collect();
            k_stmts.push(Statement::Expr(key));
            let mut v_stmts: Vec<Statement> = unwraps.into_iter().map(|(_, s)| s).collect();
            v_stmts.push(Statement::Expr(value));
            (Self::wrap_expr_block(k_stmts), Self::wrap_expr_block(v_stmts))
        };
        Ok(Expr::Comprehension {
            output: ComprehensionOutput::Map { key: Box::new(k_out), value: Box::new(v_out) },
            qualifiers,
        })
    }

    pub(crate) fn lower_binary_comprehension(
        &mut self,
        segments: Vec<(Expr, SegSpec, bool)>,
        has_segmented: bool,
    ) -> Result<Expr, Diagnostic> {
        let ext_quals = self.ext_qualifiers(">>")?;
        if !has_segmented && ext_quals.iter().all(|q| matches!(q, ExtQualifier::Std(_))) {
            let values = segments.into_iter().map(|(e, _, _)| e).collect();
            let qualifiers = ext_quals
                .into_iter()
                .map(|q| match q {
                    ExtQualifier::Std(s) => s,
                    _ => unreachable!(),
                })
                .collect();
            return Ok(Expr::Comprehension {
                output: ComprehensionOutput::Binary(values),
                qualifiers,
            });
        }

        let id = self.binding_id();
        let acc = format!("__cel_bcomp_acc_{id}");
        let mut body: Vec<Statement> = if !has_segmented {
            segments
                .into_iter()
                .map(|(e, _, _)| Statement::Expr(call("binary_push", vec![Expr::Variable(acc.clone()), e])))
                .collect()
        } else {
            let chunk_expr = self.lower_segmented_binary(segments)?;
            vec![Statement::Expr(call(
                "binary_extend",
                vec![Expr::Variable(acc.clone()), chunk_expr],
            ))]
        };

        for eq in ext_quals.into_iter().rev() {
            body = match eq {
                ExtQualifier::Std(Qualifier::Filter(cond)) => {
                    vec![Statement::If { condition: cond, then_body: body, else_body: Vec::new() }]
                }
                ExtQualifier::Std(Qualifier::Generate { name, iterable }) => {
                    vec![Statement::For { name, iterable, body }]
                }
                ExtQualifier::Std(Qualifier::BinaryGenerate { name, iterable }) => {
                    let qid = self.binding_id();
                    let snap = format!("__cel_bcomp_snap_{qid}");
                    let cur = format!("__cel_bcomp_idx_{qid}");
                    let mut inner = Vec::new();
                    if name != "_" {
                        inner.push(Statement::Let {
                            name,
                            ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                            value: Expr::Index {
                                base: Box::new(Expr::Variable(snap.clone())),
                                index: Box::new(Expr::Variable(cur.clone())),
                            },
                        });
                    }
                    inner.push(Statement::Expr(binary(
                        "+=",
                        Expr::Variable(cur.clone()),
                        Expr::UnsignedInteger(1),
                    )));
                    inner.extend(body);
                    vec![Statement::Block(vec![
                        Statement::Let {
                            name: snap.clone(),
                            ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                            value: call("clone", vec![iterable]),
                        },
                        Statement::Let {
                            name: cur.clone(),
                            ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                            value: Expr::UnsignedInteger(0),
                        },
                        Statement::While {
                            condition: binary("<", Expr::Variable(cur), call("len", vec![Expr::Variable(snap)])),
                            body: inner,
                        },
                    ])]
                }
                ExtQualifier::Std(Qualifier::MapGenerate { key, value, iterable }) => {
                    let qid = self.binding_id();
                    let snap = format!("__cel_bcomp_msnap_{qid}");
                    let proj = format!("__cel_bcomp_mproj_{qid}");
                    let kbind = if key == "_" { format!("__cel_bcomp_mk_{qid}") } else { key };
                    let vbind = if value == "_" { format!("__cel_bcomp_mv_{qid}") } else { value };
                    let keys = Expr::Comprehension {
                        output: ComprehensionOutput::List(Box::new(Expr::Variable(proj.clone()))),
                        qualifiers: vec![Qualifier::MapGenerate {
                            key: proj,
                            value: "_".into(),
                            iterable: Expr::Variable(snap.clone()),
                        }],
                    };
                    let lookup = call("map_get", vec![Expr::Variable(snap.clone()), Expr::Variable(kbind.clone())]);
                    vec![Statement::Block(vec![
                        Statement::Let {
                            name: snap,
                            ty: None,
                            value: call("clone", vec![iterable]),
                        },
                        Statement::For {
                            name: kbind,
                            iterable: keys,
                            body: vec![Statement::Match {
                                scrutinee: lookup,
                                arms: vec![
                                    MatchArm {
                                        pattern: Pattern::Variant { name: "Some".into(), binding: Some(vbind) },
                                        body,
                                    },
                                    MatchArm {
                                        pattern: Pattern::Variant { name: "None".into(), binding: None },
                                        body: Vec::new(),
                                    },
                                ],
                            }],
                        },
                    ])]
                }
                ExtQualifier::SegBinary { pat, iterable } => {
                    vec![self.build_seg_binary_while_loop(pat, iterable, body)?]
                }
            };
        }

        let mut stmts = vec![Statement::Let {
            name: acc.clone(),
            ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
            value: call("binary_new", vec![]),
        }];
        stmts.extend(body);
        stmts.push(Statement::Expr(Expr::Variable(acc)));
        Ok(Self::wrap_expr_block(stmts))
    }
}
