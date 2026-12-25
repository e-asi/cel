//! Shared Erlang-style byte-aligned binary segment specifiers (`Value:Size/TypeSpecifierList`)
//! for both binary construction (`<<...>>`) and binary pattern matching (`<<...>> = bin`),
//! supporting Scheme A arbitrary `1..=64`-bit integer bitfields within 8-bit byte boundaries
//! as well as `/float`, `/binary` (`/bytes`), `/utf8`, `/utf16`, and `/utf32`.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SegKind {
    Integer,
    Float,
    Binary,
    Utf8,
    Utf16,
    Utf32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SegSize {
    Const(usize),
    Var(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegSpec {
    pub kind: SegKind,
    pub size: Option<SegSize>,
    pub signed: bool,
    pub little: bool,
    pub unit: usize,
}

impl SegSpec {
    pub(crate) fn is_plain_u8(&self) -> bool {
        self.kind == SegKind::Integer
            && self.size == Some(SegSize::Const(8))
            && !self.signed
            && !self.little
            && self.unit == 1
    }

    pub(crate) fn fixed_bit_width(&self) -> Option<usize> {
        match (&self.kind, &self.size) {
            (SegKind::Integer | SegKind::Float, Some(SegSize::Const(n))) => n.checked_mul(self.unit),
            _ => None,
        }
    }

    pub(crate) fn fixed_byte_width(&self) -> Option<usize> {
        match (&self.kind, &self.size) {
            (SegKind::Integer | SegKind::Float | SegKind::Binary, Some(SegSize::Const(n))) => {
                let bits = n.checked_mul(self.unit)?;
                (bits % 8 == 0).then_some(bits / 8)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BitSlice {
    /// Byte index relative to the start of the byte-aligned bitfield group.
    pub byte_offset: usize,
    /// Left shift inside that byte (`0..=7`; `0` aligns to byte LSB, `7` is byte MSB).
    pub byte_shift: u32,
    /// Bit width of this slice (`1..=8`).
    pub width: u32,
    /// Bit offset inside the segment's 64-bit integer value (`0..=63`).
    pub val_shift: u32,
}

/// Decompose an `N`-bit (`1..=64`) integer segment starting at `bit_start` within a byte-aligned
/// bitfield group into byte-overlapping slices matching Erlang bit-syntax semantics:
/// - `big` (`!little`): writes bits `N-1` down to `0` MSB-first into the bit stream.
/// - `little`: writes `k = N / 8` full 8-bit chunks in little-endian byte order (`0..k`),
///   followed (if `r = N % 8 > 0`) by the top `r` bits (`bits 8*k .. N`) MSB-first.
pub(crate) fn bit_slices_in_group(bit_start: usize, bits: usize, little: bool) -> Vec<BitSlice> {
    debug_assert!((1..=64).contains(&bits));
    let mut chunks: Vec<(usize, usize, usize)> = Vec::new();
    if !little {
        chunks.push((bit_start, bits, 0));
    } else {
        let full_bytes = bits / 8;
        let rem_bits = bits % 8;
        for c in 0..full_bytes {
            chunks.push((bit_start + c * 8, 8, c * 8));
        }
        if rem_bits > 0 {
            chunks.push((bit_start + full_bytes * 8, rem_bits, full_bytes * 8));
        }
    }

    let mut slices = Vec::with_capacity((bits + 7) / 8 + 1);
    for (cg_start, cw, vbase) in chunks {
        let mut cur_g = cg_start;
        let mut rem = cw;
        while rem > 0 {
            let byte_offset = cur_g / 8;
            let in_byte = cur_g % 8;
            let take = rem.min(8 - in_byte);
            let byte_shift = (8 - (in_byte + take)) as u32;
            let val_shift = (vbase + (rem - take)) as u32;
            slices.push(BitSlice {
                byte_offset,
                byte_shift,
                width: take as u32,
                val_shift,
            });
            cur_g += take;
            rem -= take;
        }
    }
    slices
}

pub(crate) fn encode_utf16_str(s: &str, little: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&if little { u.to_le_bytes() } else { u.to_be_bytes() });
    }
    out
}

pub(crate) fn encode_utf32_str(s: &str, little: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.chars().count() * 4);
    for ch in s.chars() {
        let u = ch as u32;
        out.extend_from_slice(&if little { u.to_le_bytes() } else { u.to_be_bytes() });
    }
    out
}

/// Convert any fixed-width signed or unsigned integer variable `raw_var` (`i8..i64`, `u8..u64`,
/// `i128`, `u128`) into its low 64-bit two's-complement `u64` representation without allocation.
pub(crate) fn to_u64_bits_expr(raw_var: &str, tag: &str) -> Expr {
    let u_ok = format!("__cel_u64_ok_{tag}");
    let i_ok = format!("__cel_i64_ok_{tag}");
    let nu_ok = format!("__cel_nu64_ok_{tag}");
    let as_u64 = |e: Expr| Expr::Unary { operator: "as?u64".into(), operand: Box::new(e) };
    let as_i64 = |e: Expr| Expr::Unary { operator: "as?i64".into(), operand: Box::new(e) };
    let bnot = |e: Expr| Expr::Unary { operator: "bnot".into(), operand: Box::new(e) };

    let neg_conv = Expr::Case {
        scrutinee: Box::new(as_u64(bnot(Expr::Variable(i_ok.clone())))),
        arms: vec![
            MatchArm {
                pattern: Pattern::Variant { name: "Some".into(), binding: Some(nu_ok.clone()) },
                body: vec![Statement::Expr(bnot(Expr::Variable(nu_ok)))],
            },
            MatchArm {
                pattern: Pattern::Variant { name: "None".into(), binding: None },
                body: vec![Statement::Expr(Expr::UnsignedInteger(0))],
            },
        ],
    };
    let i64_fallback = Expr::Case {
        scrutinee: Box::new(as_i64(Expr::Variable(raw_var.into()))),
        arms: vec![
            MatchArm {
                pattern: Pattern::Variant { name: "Some".into(), binding: Some(i_ok) },
                body: vec![Statement::Expr(neg_conv)],
            },
            MatchArm {
                pattern: Pattern::Variant { name: "None".into(), binding: None },
                body: vec![Statement::Expr(Expr::UnsignedInteger(0))],
            },
        ],
    };
    Expr::Case {
        scrutinee: Box::new(as_u64(Expr::Variable(raw_var.into()))),
        arms: vec![
            MatchArm {
                pattern: Pattern::Variant { name: "Some".into(), binding: Some(u_ok.clone()) },
                body: vec![Statement::Expr(Expr::Variable(u_ok))],
            },
            MatchArm {
                pattern: Pattern::Variant { name: "None".into(), binding: None },
                body: vec![Statement::Expr(i64_fallback)],
            },
        ],
    }
}

pub(crate) fn is_float_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Float(_) => true,
        Expr::Group(inner) => is_float_literal_expr(inner),
        Expr::Unary { operator, operand } if operator == "-" => is_float_literal_expr(operand),
        _ => false,
    }
}

pub(super) fn float_literal_expr(value: f64) -> Expr {
    if value.is_sign_negative() {
        Expr::Unary { operator: "-".into(), operand: Box::new(Expr::Float(format!("{:?}", -value))) }
    } else {
        Expr::Float(format!("{value:?}"))
    }
}

pub(crate) fn is_seg_spec_keyword(word: &str) -> bool {
    matches!(
        word,
        "integer"
            | "float"
            | "binary"
            | "bytes"
            | "utf8"
            | "utf16"
            | "utf32"
            | "signed"
            | "unsigned"
            | "big"
            | "little"
            | "native"
            | "unit"
    )
}

impl Parser<'_> {
    /// Parse optional `:Size` and `/TypeSpecifierList` after a binary segment value/pattern.
    pub(crate) fn parse_binary_seg_spec(&mut self, is_string_literal: bool) -> Result<(SegSpec, bool), Diagnostic> {
        let mut saw_spec = false;
        let mut raw_size: Option<SegSize> = None;

        if self.eat(":") {
            saw_spec = true;
            raw_size = Some(match self.current().kind.clone() {
                Kind::Integer(n) if n >= 1 => {
                    self.advance();
                    SegSize::Const(n as usize)
                }
                Kind::UnsignedInteger(n) if n >= 1 && n <= usize::MAX as u64 => {
                    self.advance();
                    SegSize::Const(n as usize)
                }
                Kind::Ident(name) => {
                    self.advance();
                    SegSize::Var(name)
                }
                _ => return self.fail("binary segment size must be a positive integer or variable name"),
            });
        }

        let mut kind: Option<SegKind> = None;
        let mut signed: Option<bool> = None;
        let mut little: Option<bool> = None;
        let mut unit: Option<usize> = None;

        if self.eat("/") {
            saw_spec = true;
            loop {
                let word = match self.current().kind.clone() {
                    Kind::Ident(name) => {
                        self.advance();
                        name
                    }
                    _ => return self.fail("expected binary type specifier after '/'"),
                };
                match word.as_str() {
                    "integer" => {
                        if kind.replace(SegKind::Integer).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "float" => {
                        if kind.replace(SegKind::Float).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "binary" | "bytes" => {
                        if kind.replace(SegKind::Binary).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "utf8" => {
                        if kind.replace(SegKind::Utf8).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "utf16" => {
                        if kind.replace(SegKind::Utf16).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "utf32" => {
                        if kind.replace(SegKind::Utf32).is_some() {
                            return self.fail("duplicate binary segment type specifier");
                        }
                    }
                    "unsigned" => {
                        if signed.replace(false).is_some() {
                            return self.fail("duplicate binary segment signedness specifier");
                        }
                    }
                    "signed" => {
                        if signed.replace(true).is_some() {
                            return self.fail("duplicate binary segment signedness specifier");
                        }
                    }
                    "big" => {
                        if little.replace(false).is_some() {
                            return self.fail("duplicate binary segment endianness specifier");
                        }
                    }
                    "little" => {
                        if little.replace(true).is_some() {
                            return self.fail("duplicate binary segment endianness specifier");
                        }
                    }
                    "native" => {
                        if little.replace(cfg!(target_endian = "little")).is_some() {
                            return self.fail("duplicate binary segment endianness specifier");
                        }
                    }
                    "unit" => {
                        self.expect(":")?;
                        let u = match self.current().kind {
                            Kind::Integer(n) if (1..=256).contains(&n) => {
                                self.advance();
                                n as usize
                            }
                            Kind::UnsignedInteger(n) if (1..=256).contains(&n) => {
                                self.advance();
                                n as usize
                            }
                            _ => return self.fail("binary segment unit must be an integer in 1..=256"),
                        };
                        if unit.replace(u).is_some() {
                            return self.fail("duplicate binary segment unit specifier");
                        }
                    }
                    other => {
                        return self.fail(format!("unsupported binary segment specifier '{other}'"));
                    }
                }
                if !self.eat("-") {
                    break;
                }
            }
        }

        let resolved_kind = kind.unwrap_or(if is_string_literal { SegKind::Utf8 } else { SegKind::Integer });
        if is_string_literal && !matches!(resolved_kind, SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32) {
            return self.fail("string segment in binary must use /utf8, /utf16, or /utf32");
        }

        let resolved_unit = match resolved_kind {
            SegKind::Integer | SegKind::Float => unit.unwrap_or(1),
            SegKind::Binary => unit.unwrap_or(8),
            SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => {
                let kname = match resolved_kind {
                    SegKind::Utf8 => "utf8",
                    SegKind::Utf16 => "utf16",
                    _ => "utf32",
                };
                if unit.is_some() {
                    return self.fail(format!("{kname} binary segment cannot specify unit"));
                }
                if raw_size.is_some() {
                    return self.fail(format!("{kname} binary segment cannot specify size"));
                }
                if signed.is_some() {
                    return self.fail(format!("{kname} binary segment cannot specify signedness"));
                }
                8
            }
        };

        let resolved_size = match resolved_kind {
            SegKind::Integer => {
                let sz = raw_size.unwrap_or(SegSize::Const(8));
                let SegSize::Const(n) = sz else {
                    return self.fail("integer binary segment requires a constant size (1..=64 bits)");
                };
                let bits = n.saturating_mul(resolved_unit);
                if !(1..=64).contains(&bits) {
                    return self.fail("integer binary segment must be 1..=64 bits");
                }
                Some(SegSize::Const(n))
            }
            SegKind::Float => {
                let sz = raw_size.unwrap_or(SegSize::Const(64));
                let SegSize::Const(n) = sz else {
                    return self.fail("float binary segment requires a constant 32 or 64 bit size");
                };
                let bits = n.saturating_mul(resolved_unit);
                if !matches!(bits, 32 | 64) {
                    return self.fail("float binary segment must be 32 or 64 bits");
                }
                Some(SegSize::Const(n))
            }
            SegKind::Binary => {
                match &raw_size {
                    Some(SegSize::Const(n)) if (n.saturating_mul(resolved_unit)) % 8 != 0 => {
                        return self.fail("binary segment bit size must be divisible by 8");
                    }
                    Some(SegSize::Var(_)) if resolved_unit % 8 != 0 => {
                        return self.fail("variable-size binary segment unit must be divisible by 8");
                    }
                    _ => {}
                }
                raw_size
            }
            SegKind::Utf8 | SegKind::Utf16 | SegKind::Utf32 => None,
        };

        Ok((
            SegSpec {
                kind: resolved_kind,
                size: resolved_size,
                signed: signed.unwrap_or(false),
                little: little.unwrap_or(false),
                unit: resolved_unit,
            },
            saw_spec,
        ))
    }

    /// Parse the Value expression of a binary construction segment without letting `/`
    /// consume a trailing `/TypeSpecifierList` or `:` conflict with `:Size`.
    pub(crate) fn binary_segment_value(&mut self) -> Result<Expr, Diagnostic> {
        let next = self.tokens.get(self.pos + 1).map(|t| &t.kind);
        let next2 = self.tokens.get(self.pos + 2).map(|t| &t.kind);
        let next3 = self.tokens.get(self.pos + 3).map(|t| &t.kind);
        // `var:Size` where `Size` is an identifier (e.g. `body:len/binary`), NOT `mod:func(...)`.
        if matches!(
            (&self.current().kind, next, next2, next3),
            (Kind::Ident(_), Some(Kind::Symbol(":")), Some(Kind::Ident(_)), t3)
                if !matches!(t3, Some(Kind::Symbol("(")))
        ) {
            let Kind::Ident(name) = self.current().kind.clone() else { unreachable!() };
            self.advance();
            return Ok(Expr::Variable(name));
        }
        // Parse primary + postfix chain (`.field`, `(args)`, `[idx]`) with precedence 20
        // (above `*`/`/`/`%` at 14..15, below postfix at 30).
        let lhs = self.expression(20)?;
        let is_seg_slash = self.at("/")
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(Kind::Ident(word)) if is_seg_spec_keyword(word)
            );
        if self.at(":") || is_seg_slash {
            return Ok(lhs);
        }
        self.expression_tail(lhs, 0, false)
    }

    fn try_const_int_expr(expr: &Expr) -> Option<i128> {
        match expr {
            Expr::Integer(n) => Some(*n as i128),
            Expr::UnsignedInteger(n) => Some(*n as i128),
            Expr::Group(inner) => Self::try_const_int_expr(inner),
            Expr::Unary { operator, operand } if operator == "-" => {
                Self::try_const_int_expr(operand).and_then(|v| v.checked_neg())
            }
            _ => None,
        }
    }

    fn try_const_segment_bytes(value: &Expr, spec: &SegSpec, saw_spec: bool) -> Option<Vec<u8>> {
        match spec.kind {
            SegKind::Integer => {
                let val = Self::try_const_int_expr(value)?;
                if !saw_spec && spec.is_plain_u8() {
                    if (0..=255).contains(&val) {
                        return Some(vec![val as u8]);
                    }
                    return None;
                }
                let bits = spec.fixed_bit_width()?;
                if bits == 0 || bits % 8 != 0 || bits > 64 {
                    return None;
                }
                let byte_count = bits / 8;
                let u = val as u64;
                let mut out = Vec::with_capacity(byte_count);
                if spec.little {
                    for b in 0..byte_count {
                        out.push(((u >> (b * 8)) & 0xff) as u8);
                    }
                } else {
                    for b in (0..byte_count).rev() {
                        out.push(((u >> (b * 8)) & 0xff) as u8);
                    }
                }
                Some(out)
            }
            SegKind::Utf8 => match value {
                Expr::String(s) => Some(s.as_bytes().to_vec()),
                _ => None,
            },
            SegKind::Utf16 => match value {
                Expr::String(s) => Some(encode_utf16_str(s, spec.little)),
                _ => None,
            },
            SegKind::Utf32 => match value {
                Expr::String(s) => Some(encode_utf32_str(s, spec.little)),
                _ => None,
            },
            _ => None,
        }
    }

    fn bytes_to_literal_expr(bytes: Vec<u8>) -> Expr {
        Expr::BinaryLiteral(bytes.into_iter().map(|b| Expr::UnsignedInteger(u64::from(b))).collect())
    }

    /// Lower a segmented binary construction `<<seg1, seg2, ...>>` into a `wrap_expr_block`
    /// building a `Binary` with `binary_new`, `binary_push`, and `binary_extend`.
    /// Enforces Scheme A 8-bit byte alignment before non-integer segments and at `>>`.
    pub(crate) fn lower_segmented_binary(
        &mut self,
        segments: Vec<(Expr, SegSpec, bool)>,
    ) -> Result<Expr, Diagnostic> {
        let mut bit_rem = 0usize;
        for (_, spec, _) in &segments {
            if spec.kind == SegKind::Integer {
                let bits = spec.fixed_bit_width().unwrap_or(8);
                bit_rem = (bit_rem + bits) % 8;
            } else if bit_rem != 0 {
                return self.fail(format!(
                    "unaligned bitfield group ({bit_rem} trailing bits before non-integer segment; must align to 8-bit byte boundary)"
                ));
            }
        }
        if bit_rem != 0 {
            return self.fail(format!(
                "unaligned binary construction (total bit width has {bit_rem} trailing bits; must be a multiple of 8 bits)"
            ));
        }

        if segments.len() == 1 {
            let (word, spec, saw_spec) = &segments[0];
            if let Some(bytes) = Self::try_const_segment_bytes(word, spec, *saw_spec) {
                return Ok(Self::bytes_to_literal_expr(bytes));
            }
            if spec.kind == SegKind::Integer && spec.fixed_bit_width() == Some(64) {
                let operator = if spec.little { PACK_WORD_LE } else { PACK_WORD_BE };
                let (word, _, _) = segments.into_iter().next().expect("single integer segment");
                return Ok(Expr::Unary { operator: operator.into(), operand: Box::new(word) });
            }
        }

        enum SegmentChunk {
            Const(Vec<u8>),
            Dynamic(Expr, SegSpec, bool),
            BitGroup { total_bytes: usize, items: Vec<(Expr, SegSpec)> },
        }

        let push_const = |chunks: &mut Vec<SegmentChunk>, bytes: Vec<u8>| {
            if let Some(SegmentChunk::Const(prev)) = chunks.last_mut() {
                prev.extend_from_slice(&bytes);
            } else {
                chunks.push(SegmentChunk::Const(bytes));
            }
        };

        let mut chunks: Vec<SegmentChunk> = Vec::with_capacity(segments.len());
        let mut seg_iter = segments.into_iter();
        while let Some((value, spec, saw_spec)) = seg_iter.next() {
            if spec.kind == SegKind::Integer {
                let bits = spec.fixed_bit_width().unwrap_or(8);
                if bits % 8 != 0 {
                    let mut group = vec![(value, spec)];
                    let mut group_bits = bits;
                    while group_bits % 8 != 0 {
                        let (next_val, next_spec, _) = seg_iter.next().expect("validated byte-aligned bitfield group");
                        debug_assert_eq!(next_spec.kind, SegKind::Integer);
                        group_bits += next_spec.fixed_bit_width().unwrap_or(8);
                        group.push((next_val, next_spec));
                    }
                    let total_bytes = group_bits / 8;
                    if group.iter().all(|(e, _)| Self::try_const_int_expr(e).is_some()) {
                        let mut folded = vec![0u8; total_bytes];
                        let mut bpos = 0usize;
                        for (e, sp) in &group {
                            let w = sp.fixed_bit_width().unwrap_or(8);
                            let u = Self::try_const_int_expr(e).unwrap() as u64;
                            for sl in bit_slices_in_group(bpos, w, sp.little) {
                                let mask = ((1u64 << sl.width) - 1) as u8;
                                folded[sl.byte_offset] |= (((u >> sl.val_shift) as u8) & mask) << sl.byte_shift;
                            }
                            bpos += w;
                        }
                        push_const(&mut chunks, folded);
                    } else {
                        chunks.push(SegmentChunk::BitGroup { total_bytes, items: group });
                    }
                    continue;
                }
            }

            if let Some(bytes) = Self::try_const_segment_bytes(&value, &spec, saw_spec) {
                push_const(&mut chunks, bytes);
            } else {
                chunks.push(SegmentChunk::Dynamic(value, spec, saw_spec));
            }
        }

        if matches!(chunks.as_slice(), [SegmentChunk::Const(_)]) {
            if let SegmentChunk::Const(bytes) = chunks.pop().unwrap() {
                return Ok(Self::bytes_to_literal_expr(bytes));
            }
        }

        let id = self.binding_id();
        let acc = format!("__cel_bin_build_{id}");

        // Estimate how many consecutive leading header bytes (`<= 8`) can be pushed from `binary_new()`
        // in a single straight-line basic block so Cranelift JIT's `PendingBinary` packs them into one
        // 64-bit register and fuses directly with any following `binary_extend` (`Op::BinaryConcat`).
        let mut leading_push_bytes = 0usize;
        for ch in &chunks {
            let add = match ch {
                SegmentChunk::Const(b) => b.len(),
                SegmentChunk::BitGroup { total_bytes, .. } => *total_bytes,
                SegmentChunk::Dynamic(_, sp, _)
                    if sp.kind == SegKind::Integer && sp.fixed_bit_width().unwrap_or(8) < 64 =>
                {
                    sp.fixed_bit_width().unwrap_or(8) / 8
                }
                _ => break,
            };
            if leading_push_bytes + add > 8 {
                break;
            }
            leading_push_bytes += add;
        }
        let fuse_short_const_prefix = matches!(chunks.first(), Some(SegmentChunk::Const(b)) if !b.is_empty() && b.len() <= leading_push_bytes);

        let mut pre_stmts: Vec<Statement> = Vec::new();
        let mut build_stmts: Vec<Statement> = Vec::new();
        let mut iter = chunks.into_iter().peekable();

        // Appendable Binary Optimization (matching Erlang BEAM & Cranelift `PendingBinary` fusion):
        let init_val = match iter.peek() {
            Some(SegmentChunk::Dynamic(_, SegSpec { kind: SegKind::Binary, size: None, .. }, _)) => {
                let SegmentChunk::Dynamic(value, _, _) = iter.next().expect("peeked") else { unreachable!() };
                call("clone", vec![value])
            }
            Some(SegmentChunk::Const(_)) if !fuse_short_const_prefix => {
                let SegmentChunk::Const(bytes) = iter.next().expect("peeked") else { unreachable!() };
                Self::bytes_to_literal_expr(bytes)
            }
            Some(SegmentChunk::Dynamic(_, spec, _))
                if spec.kind == SegKind::Integer && spec.fixed_bit_width() == Some(64) =>
            {
                let SegmentChunk::Dynamic(word, spec, _) = iter.next().expect("peeked") else { unreachable!() };
                let operator = if spec.little { PACK_WORD_LE } else { PACK_WORD_BE };
                let init_tmp = format!("__cel_bin_init_{id}");
                pre_stmts.push(Statement::Let {
                    name: init_tmp.clone(),
                    ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                    value: Expr::Unary { operator: operator.into(), operand: Box::new(word) },
                });
                Expr::Variable(init_tmp)
            }
            _ => call("binary_new", vec![]),
        };

        let mut pending_push_budget = if matches!(&init_val, Expr::Call { callee, .. } if matches!(callee.as_ref(), Expr::Variable(n) if n == "binary_new")) {
            leading_push_bytes
        } else {
            0
        };

        for (idx, chunk) in iter.enumerate() {
            let (value, spec, saw_spec) = match chunk {
                SegmentChunk::Const(bytes) => {
                    if !bytes.is_empty() {
                        if bytes.len() <= pending_push_budget {
                            pending_push_budget -= bytes.len();
                            for b in bytes {
                                build_stmts.push(Statement::Expr(call(
                                    "binary_push",
                                    vec![Expr::Variable(acc.clone()), Expr::UnsignedInteger(u64::from(b))],
                                )));
                            }
                        } else {
                            pending_push_budget = 0;
                            build_stmts.push(Statement::Expr(call(
                                "binary_extend",
                                vec![Expr::Variable(acc.clone()), Self::bytes_to_literal_expr(bytes)],
                            )));
                        }
                    }
                    continue;
                }
                SegmentChunk::BitGroup { total_bytes, items } => {
                    let mut const_bytes = vec![0u8; total_bytes];
                    let mut dyn_per_byte: Vec<Vec<(String, BitSlice)>> = vec![Vec::new(); total_bytes];
                    let mut bpos = 0usize;
                    for (sidx, (val, sp)) in items.into_iter().enumerate() {
                        let w = sp.fixed_bit_width().unwrap_or(8);
                        let slices = bit_slices_in_group(bpos, w, sp.little);
                        if let Some(cval) = Self::try_const_int_expr(&val) {
                            let u = cval as u64;
                            for sl in slices {
                                let mask = ((1u64 << sl.width) - 1) as u8;
                                const_bytes[sl.byte_offset] |= (((u >> sl.val_shift) as u8) & mask) << sl.byte_shift;
                            }
                        } else {
                            let raw_tmp = format!("__cel_bin_braw_{id}_{idx}_{sidx}");
                            let u_tmp = format!("__cel_bin_bu64_{id}_{idx}_{sidx}");
                            let tag = format!("{id}_{idx}_{sidx}");
                            pre_stmts.push(Statement::Let { name: raw_tmp.clone(), ty: None, value: val });
                            pre_stmts.push(Statement::Let {
                                name: u_tmp.clone(),
                                ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                                value: to_u64_bits_expr(&raw_tmp, &tag),
                            });
                            for sl in slices {
                                dyn_per_byte[sl.byte_offset].push((u_tmp.clone(), sl));
                            }
                        }
                        bpos += w;
                    }
                    for j in 0..total_bytes {
                        let mut byte_expr: Option<Expr> = if const_bytes[j] != 0 || dyn_per_byte[j].is_empty() {
                            Some(Expr::UnsignedInteger(u64::from(const_bytes[j])))
                        } else {
                            None
                        };
                        for (u_tmp, sl) in &dyn_per_byte[j] {
                            let shifted = if sl.val_shift == 0 {
                                Expr::Variable(u_tmp.clone())
                            } else {
                                binary("bsr", Expr::Variable(u_tmp.clone()), Expr::UnsignedInteger(u64::from(sl.val_shift)))
                            };
                            let mask = (1u64 << sl.width) - 1;
                            let masked = binary("band", shifted, Expr::UnsignedInteger(mask));
                            let positioned = if sl.byte_shift == 0 {
                                masked
                            } else {
                                binary("bsl", masked, Expr::UnsignedInteger(u64::from(sl.byte_shift)))
                            };
                            byte_expr = Some(match byte_expr {
                                None => positioned,
                                Some(prev) => binary("bor", prev, positioned),
                            });
                        }
                        build_stmts.push(Statement::Expr(call(
                            "binary_push",
                            vec![Expr::Variable(acc.clone()), byte_expr.unwrap_or(Expr::UnsignedInteger(0))],
                        )));
                    }
                    pending_push_budget = pending_push_budget.saturating_sub(total_bytes);
                    continue;
                }
                SegmentChunk::Dynamic(value, spec, saw_spec) => (value, spec, saw_spec),
            };
            match spec.kind {
                SegKind::Utf8 => {
                    pending_push_budget = 0;
                    let chunk_tmp = format!("__cel_bin_utf_{id}_{idx}");
                    let enc = if let Expr::String(_) = value {
                        call("std::text::encode_utf8", vec![value])
                    } else {
                        call("std::binary::encode_utf8_char", vec![value])
                    };
                    pre_stmts.push(Statement::Let {
                        name: chunk_tmp.clone(),
                        ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                        value: enc,
                    });
                    build_stmts.push(Statement::Expr(call(
                        "binary_extend",
                        vec![Expr::Variable(acc.clone()), Expr::Variable(chunk_tmp)],
                    )));
                }
                SegKind::Utf16 => {
                    pending_push_budget = 0;
                    let chunk_tmp = format!("__cel_bin_utf_{id}_{idx}");
                    pre_stmts.push(Statement::Let {
                        name: chunk_tmp.clone(),
                        ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                        value: call("std::binary::encode_utf16_char", vec![value, Expr::Boolean(spec.little)]),
                    });
                    build_stmts.push(Statement::Expr(call(
                        "binary_extend",
                        vec![Expr::Variable(acc.clone()), Expr::Variable(chunk_tmp)],
                    )));
                }
                SegKind::Utf32 => {
                    pending_push_budget = 0;
                    let chunk_tmp = format!("__cel_bin_utf_{id}_{idx}");
                    pre_stmts.push(Statement::Let {
                        name: chunk_tmp.clone(),
                        ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                        value: call("std::binary::encode_utf32_char", vec![value, Expr::Boolean(spec.little)]),
                    });
                    build_stmts.push(Statement::Expr(call(
                        "binary_extend",
                        vec![Expr::Variable(acc.clone()), Expr::Variable(chunk_tmp)],
                    )));
                }
                SegKind::Float => {
                    pending_push_budget = 0;
                    use crate::float::{literal_value, FloatKind, FloatValue};
                    let bits = spec.fixed_bit_width().unwrap_or(64) as u64;
                    let value = if bits == 32 {
                        match literal_value(FloatKind::F32, &value) {
                            Some(FloatValue::F32(bits)) => float_literal_expr(f64::from(f32::from_bits(bits))),
                            _ => value,
                        }
                    } else {
                        value
                    };
                    let chunk_tmp = format!("__cel_bin_flt_{id}_{idx}");
                    pre_stmts.push(Statement::Let {
                        name: chunk_tmp.clone(),
                        ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                        value: call(
                            "std::binary::encode_float",
                            vec![value, Expr::UnsignedInteger(bits), Expr::Boolean(spec.little)],
                        ),
                    });
                    build_stmts.push(Statement::Expr(call(
                        "binary_extend",
                        vec![Expr::Variable(acc.clone()), Expr::Variable(chunk_tmp)],
                    )));
                }
                SegKind::Binary => {
                    pending_push_budget = 0;
                    let rhs = match &spec.size {
                        None if matches!(value, Expr::Variable(_)) => value,
                        None => {
                            let chunk_tmp = format!("__cel_bin_sub_{id}_{idx}");
                            pre_stmts.push(Statement::Let {
                                name: chunk_tmp.clone(),
                                ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                                value,
                            });
                            Expr::Variable(chunk_tmp)
                        }
                        Some(SegSize::Const(n)) => {
                            let bytes = (n * spec.unit) / 8;
                            let chunk = call("binary_slice", vec![value, Expr::UnsignedInteger(0), Expr::UnsignedInteger(bytes as u64)]);
                            let chunk_tmp = format!("__cel_bin_sub_{id}_{idx}");
                            pre_stmts.push(Statement::Let {
                                name: chunk_tmp.clone(),
                                ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                                value: chunk,
                            });
                            Expr::Variable(chunk_tmp)
                        }
                        Some(SegSize::Var(var)) => {
                            let factor = (spec.unit / 8) as u64;
                            let byte_len = if factor == 1 {
                                Expr::Variable(var.clone())
                            } else {
                                Expr::Binary {
                                    operator: "*".into(),
                                    left: Box::new(Expr::Variable(var.clone())),
                                    right: Box::new(Expr::UnsignedInteger(factor)),
                                }
                            };
                            let chunk = call("binary_slice", vec![value, Expr::UnsignedInteger(0), byte_len]);
                            let chunk_tmp = format!("__cel_bin_sub_{id}_{idx}");
                            pre_stmts.push(Statement::Let {
                                name: chunk_tmp.clone(),
                                ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                                value: chunk,
                            });
                            Expr::Variable(chunk_tmp)
                        }
                    };
                    build_stmts.push(Statement::Expr(call(
                        "binary_extend",
                        vec![Expr::Variable(acc.clone()), rhs],
                    )));
                }
                SegKind::Integer => {
                    if !saw_spec && spec.is_plain_u8() {
                        pending_push_budget = pending_push_budget.saturating_sub(1);
                        let arg = if matches!(value, Expr::Variable(_)) {
                            value
                        } else {
                            let b_tmp = format!("__cel_bin_rawb_{id}_{idx}");
                            pre_stmts.push(Statement::Let { name: b_tmp.clone(), ty: None, value });
                            Expr::Variable(b_tmp)
                        };
                        build_stmts.push(Statement::Expr(call(
                            "binary_push",
                            vec![Expr::Variable(acc.clone()), arg],
                        )));
                        continue;
                    }
                    let bits = spec.fixed_bit_width().unwrap_or(8);
                    if bits == 64 {
                        pending_push_budget = 0;
                        let operator = if spec.little { PACK_WORD_LE } else { PACK_WORD_BE };
                        let chunk_tmp = format!("__cel_bin_w64_{id}_{idx}");
                        pre_stmts.push(Statement::Let {
                            name: chunk_tmp.clone(),
                            ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
                            value: Expr::Unary { operator: operator.into(), operand: Box::new(value) },
                        });
                        build_stmts.push(Statement::Expr(call(
                            "binary_extend",
                            vec![Expr::Variable(acc.clone()), Expr::Variable(chunk_tmp)],
                        )));
                        continue;
                    }
                    let byte_count = bits / 8;
                    pending_push_budget = pending_push_budget.saturating_sub(byte_count);
                    let raw_tmp = format!("__cel_bin_seg_{id}_{idx}");
                    let u_tmp = format!("__cel_bin_segu_{id}_{idx}");
                    let tag = format!("s_{id}_{idx}");
                    pre_stmts.push(Statement::Let { name: raw_tmp.clone(), ty: None, value });
                    pre_stmts.push(Statement::Let {
                        name: u_tmp.clone(),
                        ty: Some(Type { name: "u64".into(), arguments: vec![] }),
                        value: to_u64_bits_expr(&raw_tmp, &tag),
                    });
                    let shifts: Vec<u64> = if spec.little {
                        (0..byte_count).map(|b| (b * 8) as u64).collect()
                    } else {
                        (0..byte_count).rev().map(|b| (b * 8) as u64).collect()
                    };
                    for shift in shifts {
                        let shifted = if shift == 0 {
                            Expr::Variable(u_tmp.clone())
                        } else {
                            binary("bsr", Expr::Variable(u_tmp.clone()), Expr::UnsignedInteger(shift))
                        };
                        let masked = binary("band", shifted, Expr::UnsignedInteger(255));
                        build_stmts.push(Statement::Expr(call(
                            "binary_push",
                            vec![Expr::Variable(acc.clone()), masked],
                        )));
                    }
                }
            }
        }

        let mut stmts = pre_stmts;
        stmts.push(Statement::Let {
            name: acc.clone(),
            ty: Some(Type { name: "Binary".into(), arguments: vec![] }),
            value: init_val,
        });
        stmts.extend(build_stmts);
        stmts.push(Statement::Expr(Expr::Variable(acc)));
        Ok(Self::wrap_expr_block(stmts))
    }
}
