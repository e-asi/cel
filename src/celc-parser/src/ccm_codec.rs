//! Precompiled `CCM2` binary module container, private symbol erasure pass,
//! delta-encoded `LINE` / `LOCL` / `SRCT` debug tiers, and FIPS 180-4 SHA-256.
//!
//! Designed with zero external crate dependencies so both `celc-project/build.rs`
//! (precompiling `stdlib/std/*.cer` -> embedded `std/*.ccm` at Cargo build time)
//! and runtime/packager tools share the exact same deterministic codec.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{
    Actor, AssociatedType, ComprehensionOutput, EnumDecl, EnumVariant, Expr, Function,
    FunctionSpans, ImplDecl, Item, MacroDefinitions, MatchArm, Parameter, Pattern, Program,
    Qualifier, SourceLoc, StateField, Statement, StructDecl, TraitDecl, TraitMethod, Type,
    TypeAlias, TypeDecl, UpgradeDecl, WherePredicate,
};

pub const CCM2_MAGIC: &[u8; 4] = b"CCM2";
pub const FORMAT_MAJOR: u16 = 2;
pub const FORMAT_MINOR: u16 = 0;
/// Typed module IR & builtin ABI version tag (`"CEL\x02"`).
pub const COMPILER_ABI: u32 = 0x4345_4C02;

pub const FLAG_HAS_LINE_TABLE: u32 = 1 << 0;
pub const FLAG_HAS_DEBUG_LOCALS: u32 = 1 << 1;
pub const FLAG_HAS_EMBEDDED_SOURCE: u32 = 1 << 2;
pub const FLAG_DETERMINISTIC: u32 = 1 << 3;
pub const FLAG_HAS_ACTORS: u32 = 1 << 4;
pub const FLAG_PRIVATE_SYMBOLS_STRIPPED: u32 = 1 << 5;

pub const TAG_STRT: [u8; 4] = *b"STRT";
pub const TAG_SIGN: [u8; 4] = *b"SIGN";
pub const TAG_CNST: [u8; 4] = *b"CNST";
pub const TAG_TMIR: [u8; 4] = *b"TMIR";
pub const TAG_LINE: [u8; 4] = *b"LINE";
pub const TAG_LOCL: [u8; 4] = *b"LOCL";
pub const TAG_SRCT: [u8; 4] = *b"SRCT";

const HEADER_BYTES: usize = 32;
const SECTION_ENTRY_BYTES: usize = 16;
const DIGEST_BYTES: usize = 32;
const MAX_DECODE_ITEMS: usize = 4_000_000;

/// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external build-dependencies).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let process_block = |state: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    };

    let (chunks, rem) = data.as_chunks::<64>();
    for chunk in chunks {
        process_block(&mut state, chunk);
    }
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    if rem.len() < 56 {
        tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
        process_block(&mut state, tail[..64].try_into().unwrap());
    } else {
        tail[120..128].copy_from_slice(&bit_len.to_be_bytes());
        process_block(&mut state, tail[..64].try_into().unwrap());
        process_block(&mut state, tail[64..128].try_into().unwrap());
    }
    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolMap {
    /// Anonymized function base name (`_f0`) -> original private function base name.
    pub functions: BTreeMap<String, String>,
    /// Anonymized internal type name (`_T0`) -> original private type name.
    pub types: BTreeMap<String, String>,
}

impl SymbolMap {
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty() && self.types.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct Ccm2EncodeInput<'a> {
    pub module_name: &'a str,
    pub program: &'a Program,
    pub exported_macros: &'a MacroDefinitions,
    pub macro_refs: &'a [String],
    pub referenced_modules: &'a [String],
    pub artifact_info_json: &'a str,
    pub source_digest64: u64,
    pub deterministic: bool,
    pub include_line_table: bool,
    pub include_debug_locals: bool,
    pub strip_private_symbols: bool,
    /// Pre-compressed `(uncompressed_len, zlib_bytes)` when `--embed-source` is enabled.
    pub embedded_source: Option<(u32, Vec<u8>)>,
}

#[derive(Clone, Debug)]
pub struct Ccm2Header {
    pub format_major: u16,
    pub format_minor: u16,
    pub compiler_abi: u32,
    pub flags: u32,
    pub section_count: u32,
    pub module_name: String,
    pub source_digest64: u64,
}

#[derive(Clone, Debug)]
pub struct SignSummary {
    pub exports: Vec<(String, u16, bool)>,
    pub type_exports: Vec<(String, u16, bool, bool)>,
    pub actors: Vec<(String, u32, Vec<String>)>,
    pub imports: Vec<String>,
    pub referenced_modules: Vec<String>,
    pub macro_refs: Vec<String>,
    pub artifact_info_json: String,
    pub exported_macros: MacroDefinitions,
}

#[derive(Clone, Debug)]
pub struct DecodedCcm2 {
    pub header: Ccm2Header,
    pub sign: SignSummary,
    pub program: Program,
    pub debug_locals: Vec<(String, Vec<String>)>,
    pub compressed_source: Option<(u32, Vec<u8>)>,
}

// ---------------------------------------------------------------------------
// Private Symbol Erasure & Anonymization Pass
// ---------------------------------------------------------------------------

fn is_preserved_function_base(base: &str) -> bool {
    base == "main"
        || base.starts_with("__cel_")
        || base.starts_with("test_")
        || base.ends_with("_test")
        || matches!(
            base,
            "module_info"
                | "init"
                | "handle_call"
                | "handle_cast"
                | "handle_info"
                | "handle_continue"
                | "handle_event"
                | "terminate"
                | "code_change"
                | "format_status"
                | "start"
                | "start_link"
                | "stop"
        )
}

fn split_function_name_parts(raw: &str) -> (&str, &str) {
    if let Some((prefix, idx)) = raw.split_once(crate::call_lowering::DEFAULT_PARAM_MARKER) {
        let base = crate::call_lowering::base_name(prefix);
        let suffix_start = base.len();
        let _ = idx;
        return (base, &raw[suffix_start..]);
    }
    let base = crate::call_lowering::base_name(raw);
    (base, &raw[base.len()..])
}

fn collect_reachable_types_from_type(
    ty: &Type,
    decls: &HashMap<String, &TypeDecl>,
    aliases: &HashMap<String, &TypeAlias>,
    visited: &mut HashSet<String>,
) {
    if visited.insert(ty.name.clone()) {
        if let Some(decl) = decls.get(&ty.name) {
            match decl {
                TypeDecl::Struct(s) => {
                    for f in &s.fields {
                        collect_reachable_types_from_type(&f.ty, decls, aliases, visited);
                    }
                    for wp in &s.where_clause {
                        collect_reachable_types_from_type(&wp.ty, decls, aliases, visited);
                    }
                }
                TypeDecl::Enum(e) => {
                    for v in &e.variants {
                        if let Some(p) = &v.payload {
                            collect_reachable_types_from_type(p, decls, aliases, visited);
                        }
                    }
                    for wp in &e.where_clause {
                        collect_reachable_types_from_type(&wp.ty, decls, aliases, visited);
                    }
                }
            }
        }
        if let Some(alias) = aliases.get(&ty.name) {
            collect_reachable_types_from_type(&alias.target, decls, aliases, visited);
        }
    }
    for arg in &ty.arguments {
        collect_reachable_types_from_type(arg, decls, aliases, visited);
    }
}

/// Anonymize module-private functions (`_f0`, `_f1`, ...) and purely internal
/// private types (`_T0`, `_T1`, ...) without touching exported APIs, Actors,
/// Trait/Impl contracts, or boundary types.
pub fn anonymize_private_symbols(program: &Program, module_name: &str) -> (Program, SymbolMap) {
    let mut map = SymbolMap::default();
    let mut existing_names: HashSet<String> = HashSet::new();

    // Gather all declared identifiers so generated `_fN` / `_TN` never collide.
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let (base, _) = split_function_name_parts(&f.name);
                existing_names.insert(base.to_owned());
                existing_names.insert(f.name.clone());
            }
            Item::Actor(a) => {
                existing_names.insert(a.name.clone());
                for h in &a.handlers {
                    existing_names.insert(h.name.clone());
                }
            }
        }
    }
    for td in &program.types {
        match td {
            TypeDecl::Struct(s) => {
                existing_names.insert(s.name.clone());
            }
            TypeDecl::Enum(e) => {
                existing_names.insert(e.name.clone());
                for v in &e.variants {
                    existing_names.insert(v.name.clone());
                }
            }
        }
    }
    for tr in &program.traits {
        existing_names.insert(tr.name.clone());
        for m in &tr.methods {
            existing_names.insert(m.function.name.clone());
        }
    }
    for imp in &program.impls {
        for m in &imp.methods {
            let (base, _) = split_function_name_parts(&m.name);
            existing_names.insert(base.to_owned());
        }
    }
    for al in &program.aliases {
        existing_names.insert(al.name.clone());
    }

    // 1. Identify private function base names eligible for erasure.
    // If ANY overload or helper of `base` is public, or `base` is a trait/impl method, preserve it.
    let mut public_or_pinned_bases: HashSet<String> = HashSet::new();
    for tr in &program.traits {
        for m in &tr.methods {
            let (base, _) = split_function_name_parts(&m.function.name);
            public_or_pinned_bases.insert(base.to_owned());
        }
    }
    for imp in &program.impls {
        for m in &imp.methods {
            let (base, _) = split_function_name_parts(&m.name);
            public_or_pinned_bases.insert(base.to_owned());
        }
    }
    let mut candidate_bases: Vec<String> = Vec::new();
    let mut seen_bases: HashSet<String> = HashSet::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            let (base, _) = split_function_name_parts(&f.name);
            if f.public || is_preserved_function_base(base) {
                public_or_pinned_bases.insert(base.to_owned());
            } else if seen_bases.insert(base.to_owned()) {
                candidate_bases.push(base.to_owned());
            }
        }
    }

    let mut fn_rename: HashMap<String, String> = HashMap::new();
    let mut next_fn_idx = 0usize;
    for base in candidate_bases {
        if public_or_pinned_bases.contains(&base) {
            continue;
        }
        let anon = loop {
            let candidate = format!("_f{next_fn_idx}");
            next_fn_idx += 1;
            if !existing_names.contains(&candidate) {
                existing_names.insert(candidate.clone());
                break candidate;
            }
        };
        map.functions.insert(anon.clone(), base.clone());
        fn_rename.insert(base, anon);
    }

    // 2. Identify private nominal types (`StructDecl` / `EnumDecl`) that are NOT public
    // and NOT reachable from any public function/type/alias/trait/impl/Actor or codec call.
    let decl_map: HashMap<String, &TypeDecl> = program
        .types
        .iter()
        .map(|d| match d {
            TypeDecl::Struct(s) => (s.name.clone(), d),
            TypeDecl::Enum(e) => (e.name.clone(), d),
        })
        .collect();
    let alias_map: HashMap<String, &TypeAlias> =
        program.aliases.iter().map(|a| (a.name.clone(), a)).collect();

    let mut boundary_types: HashSet<String> = HashSet::new();
    for td in &program.types {
        match td {
            TypeDecl::Struct(s) if s.public => {
                collect_reachable_types_from_type(
                    &Type { name: s.name.clone(), arguments: Vec::new() },
                    &decl_map,
                    &alias_map,
                    &mut boundary_types,
                );
            }
            TypeDecl::Enum(e) if e.public => {
                collect_reachable_types_from_type(
                    &Type { name: e.name.clone(), arguments: Vec::new() },
                    &decl_map,
                    &alias_map,
                    &mut boundary_types,
                );
            }
            _ => {}
        }
    }
    for al in &program.aliases {
        if al.public {
            collect_reachable_types_from_type(&al.target, &decl_map, &alias_map, &mut boundary_types);
        }
    }
    for tr in &program.traits {
        for wp in &tr.where_clause {
            collect_reachable_types_from_type(&wp.ty, &decl_map, &alias_map, &mut boundary_types);
        }
        for m in &tr.methods {
            for p in &m.function.params {
                collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
            }
            if let Some(out) = &m.function.output {
                collect_reachable_types_from_type(out, &decl_map, &alias_map, &mut boundary_types);
            }
        }
    }
    for imp in &program.impls {
        // Keep types with trait/inherent impls intact so method lookup (`Type::method`) never drifts.
        collect_reachable_types_from_type(&imp.for_type, &decl_map, &alias_map, &mut boundary_types);
        for p in &imp.associated_types {
            collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
        }
        for m in &imp.methods {
            for p in &m.params {
                collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
            }
            if let Some(out) = &m.output {
                collect_reachable_types_from_type(out, &decl_map, &alias_map, &mut boundary_types);
            }
        }
    }
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let (base, _) = split_function_name_parts(&f.name);
                if public_or_pinned_bases.contains(base) {
                    for p in &f.params {
                        collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
                    }
                    if let Some(out) = &f.output {
                        collect_reachable_types_from_type(out, &decl_map, &alias_map, &mut boundary_types);
                    }
                    for wp in &f.where_clause {
                        collect_reachable_types_from_type(&wp.ty, &decl_map, &alias_map, &mut boundary_types);
                    }
                }
            }
            Item::Actor(a) => {
                // Actors participate in wire/schema/upgrade contracts; preserve all reachable types.
                for p in &a.params {
                    collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
                }
                for sf in &a.state {
                    collect_reachable_types_from_type(&sf.ty, &decl_map, &alias_map, &mut boundary_types);
                }
                for h in &a.handlers {
                    for p in &h.params {
                        collect_reachable_types_from_type(&p.ty, &decl_map, &alias_map, &mut boundary_types);
                    }
                    if let Some(out) = &h.output {
                        collect_reachable_types_from_type(out, &decl_map, &alias_map, &mut boundary_types);
                    }
                }
            }
        }
    }

    let mut ty_rename: HashMap<String, String> = HashMap::new();
    let mut next_ty_idx = 0usize;
    for td in &program.types {
        let (name, is_pub) = match td {
            TypeDecl::Struct(s) => (&s.name, s.public),
            TypeDecl::Enum(e) => (&e.name, e.public),
        };
        if is_pub || name.starts_with("__cel_") || boundary_types.contains(name) {
            continue;
        }
        let anon = loop {
            let candidate = format!("_T{next_ty_idx}");
            next_ty_idx += 1;
            if !existing_names.contains(&candidate) {
                existing_names.insert(candidate.clone());
                break candidate;
            }
        };
        map.types.insert(anon.clone(), name.clone());
        ty_rename.insert(name.clone(), anon);
    }

    if fn_rename.is_empty() && ty_rename.is_empty() {
        return (program.clone(), map);
    }

    let mut out = program.clone();
    rewrite_program_symbols(&mut out, module_name, &fn_rename, &ty_rename);
    (out, map)
}

fn rewrite_fn_raw_name(
    raw: &str,
    fn_rename: &HashMap<String, String>,
    ty_rename: &HashMap<String, String>,
) -> String {
    if let Some((owner, idx)) = crate::record_lowering::field_helper_parts(raw) {
        if let Some(anon_ty) = ty_rename.get(owner) {
            return crate::record_lowering::field_helper_name(anon_ty, idx);
        }
        return raw.to_owned();
    }
    let (base, suffix) = split_function_name_parts(raw);
    if let Some(anon) = fn_rename.get(base) {
        format!("{anon}{suffix}")
    } else {
        raw.to_owned()
    }
}

fn rewrite_type_ref(ty: &mut Type, ty_rename: &HashMap<String, String>) {
    if let Some(anon) = ty_rename.get(&ty.name) {
        ty.name = anon.clone();
    }
    for arg in &mut ty.arguments {
        rewrite_type_ref(arg, ty_rename);
    }
}

fn rewrite_qualified_symbol(raw: &str, module_name: &str, fn_rename: &HashMap<String, String>, ty_rename: &HashMap<String, String>) -> Option<String> {
    if !raw.contains("::") {
        if let Some((owner, idx)) = crate::record_lowering::field_helper_parts(raw) {
            if let Some(anon_ty) = ty_rename.get(owner) {
                return Some(crate::record_lowering::field_helper_name(anon_ty, idx));
            }
        }
        let rewritten = rewrite_fn_raw_name(raw, fn_rename, ty_rename);
        if rewritten != raw {
            return Some(rewritten);
        }
        return ty_rename.get(raw).cloned();
    }
    let parts: Vec<&str> = raw.split("::").collect();
    if parts.len() == 2 {
        // Either `EnumType::Variant` or `this_mod::priv_fn` / `this_mod::PrivType`
        if let Some(anon_ty) = ty_rename.get(parts[0]) {
            return Some(format!("{anon_ty}::{}", parts[1]));
        }
        if parts[0] == module_name {
            if let Some(anon_fn) = fn_rename.get(parts[1]) {
                return Some(format!("{module_name}::{anon_fn}"));
            }
            if let Some(anon_ty) = ty_rename.get(parts[1]) {
                return Some(format!("{module_name}::{anon_ty}"));
            }
        }
    } else if parts.len() == 3 && parts[0] == module_name {
        if let Some(anon_ty) = ty_rename.get(parts[1]) {
            return Some(format!("{module_name}::{anon_ty}::{}", parts[2]));
        }
    }
    None
}

fn rewrite_expr_symbols(
    expr: &mut Expr,
    locals: &HashSet<String>,
    module_name: &str,
    fn_rename: &HashMap<String, String>,
    ty_rename: &HashMap<String, String>,
) {
    match expr {
        Expr::Variable(v) => {
            if !locals.contains(v) {
                if let Some(replaced) = rewrite_qualified_symbol(v, module_name, fn_rename, ty_rename) {
                    *v = replaced;
                }
            }
        }
        Expr::Typed { ty, expression } => {
            rewrite_type_ref(ty, ty_rename);
            rewrite_expr_symbols(expression, locals, module_name, fn_rename, ty_rename);
        }
        Expr::Unary { operand, .. } | Expr::Group(operand) => {
            rewrite_expr_symbols(operand, locals, module_name, fn_rename, ty_rename);
        }
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            rewrite_expr_symbols(left, locals, module_name, fn_rename, ty_rename);
            rewrite_expr_symbols(right, locals, module_name, fn_rename, ty_rename);
        }
        Expr::Call { callee, arguments } => {
            let is_named_marker = matches!(callee.as_ref(), Expr::Variable(n) if crate::call_lowering::is_named_marker(n));
            if !is_named_marker {
                // Also handle `this_mod.priv_fn(...)` represented as Field(Variable(module_name), priv_fn)
                if let Expr::Field { base, name } = callee.as_mut() {
                    if matches!(base.as_ref(), Expr::Variable(m) if m == module_name && !locals.contains(m)) {
                        if let Some(anon) = fn_rename.get(name.as_str()) {
                            *name = anon.clone();
                        }
                    } else {
                        rewrite_expr_symbols(base, locals, module_name, fn_rename, ty_rename);
                    }
                } else {
                    rewrite_expr_symbols(callee, locals, module_name, fn_rename, ty_rename);
                }
            }
            for arg in arguments {
                rewrite_expr_symbols(arg, locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::Field { base, .. } => {
            rewrite_expr_symbols(base, locals, module_name, fn_rename, ty_rename);
        }
        Expr::Record { name, fields } => {
            if let Some(replaced) = rewrite_qualified_symbol(name, module_name, fn_rename, ty_rename) {
                *name = replaced;
            }
            for (_, val) in fields {
                rewrite_expr_symbols(val, locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            for item in items {
                rewrite_expr_symbols(item, locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::MapLiteral(entries) => {
            for (k, v) in entries {
                rewrite_expr_symbols(k, locals, module_name, fn_rename, ty_rename);
                rewrite_expr_symbols(v, locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::Slice { base, start, end } => {
            rewrite_expr_symbols(base, locals, module_name, fn_rename, ty_rename);
            if let Some(s) = start {
                rewrite_expr_symbols(s, locals, module_name, fn_rename, ty_rename);
            }
            if let Some(e) = end {
                rewrite_expr_symbols(e, locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::Try(t) => {
            let mut try_locals = locals.clone();
            rewrite_stmts_symbols(&mut t.body, &mut try_locals, module_name, fn_rename, ty_rename);
            if let Some((scrut, matcher)) = &mut t.of_matcher {
                let mut of_locals = locals.clone();
                of_locals.insert(scrut.clone());
                rewrite_expr_symbols(matcher, &of_locals, module_name, fn_rename, ty_rename);
            }
            if let Some((scrut, _, matcher)) = &mut t.catch_matcher {
                let mut catch_locals = locals.clone();
                catch_locals.insert(scrut.clone());
                rewrite_expr_symbols(matcher, &catch_locals, module_name, fn_rename, ty_rename);
            }
            let mut after_locals = locals.clone();
            rewrite_stmts_symbols(&mut t.after_body, &mut after_locals, module_name, fn_rename, ty_rename);
        }
        Expr::Case { scrutinee, arms } => {
            rewrite_expr_symbols(scrutinee, locals, module_name, fn_rename, ty_rename);
            for arm in arms {
                if let Pattern::Variant { name, .. } = &mut arm.pattern {
                    if let Some(replaced) = rewrite_qualified_symbol(name, module_name, fn_rename, ty_rename) {
                        *name = replaced;
                    }
                }
                let mut arm_locals = locals.clone();
                if let Pattern::Variant { binding: Some(b), .. } = &arm.pattern {
                    arm_locals.insert(b.clone());
                }
                rewrite_stmts_symbols(&mut arm.body, &mut arm_locals, module_name, fn_rename, ty_rename);
            }
        }
        Expr::Comprehension { output, qualifiers } => {
            let mut comp_locals = locals.clone();
            for q in qualifiers {
                match q {
                    Qualifier::Generate { name, iterable } | Qualifier::BinaryGenerate { name, iterable } => {
                        rewrite_expr_symbols(iterable, &comp_locals, module_name, fn_rename, ty_rename);
                        comp_locals.insert(name.clone());
                    }
                    Qualifier::MapGenerate { key, value, iterable } => {
                        rewrite_expr_symbols(iterable, &comp_locals, module_name, fn_rename, ty_rename);
                        comp_locals.insert(key.clone());
                        comp_locals.insert(value.clone());
                    }
                    Qualifier::Filter(cond) => {
                        rewrite_expr_symbols(cond, &comp_locals, module_name, fn_rename, ty_rename);
                    }
                }
            }
            match output {
                ComprehensionOutput::List(e) => {
                    rewrite_expr_symbols(e, &comp_locals, module_name, fn_rename, ty_rename);
                }
                ComprehensionOutput::Map { key, value } => {
                    rewrite_expr_symbols(key, &comp_locals, module_name, fn_rename, ty_rename);
                    rewrite_expr_symbols(value, &comp_locals, module_name, fn_rename, ty_rename);
                }
                ComprehensionOutput::Binary(elems) => {
                    for e in elems {
                        rewrite_expr_symbols(e, &comp_locals, module_name, fn_rename, ty_rename);
                    }
                }
            }
        }
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::String(_)
        | Expr::Atom(_)
        | Expr::Char(_) => {}
    }
}

fn rewrite_stmts_symbols(
    stmts: &mut [Statement],
    locals: &mut HashSet<String>,
    module_name: &str,
    fn_rename: &HashMap<String, String>,
    ty_rename: &HashMap<String, String>,
) {
    for stmt in stmts {
        match stmt {
            Statement::Let { name, ty, value } => {
                if let Some(t) = ty {
                    rewrite_type_ref(t, ty_rename);
                }
                rewrite_expr_symbols(value, locals, module_name, fn_rename, ty_rename);
                locals.insert(name.clone());
            }
            Statement::Return(Some(e)) | Statement::Expr(e) => {
                rewrite_expr_symbols(e, locals, module_name, fn_rename, ty_rename);
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(inner) => {
                let mut inner_locals = locals.clone();
                rewrite_stmts_symbols(inner, &mut inner_locals, module_name, fn_rename, ty_rename);
            }
            Statement::If { condition, then_body, else_body } => {
                rewrite_expr_symbols(condition, locals, module_name, fn_rename, ty_rename);
                let mut t_locals = locals.clone();
                rewrite_stmts_symbols(then_body, &mut t_locals, module_name, fn_rename, ty_rename);
                let mut e_locals = locals.clone();
                rewrite_stmts_symbols(else_body, &mut e_locals, module_name, fn_rename, ty_rename);
            }
            Statement::While { condition, body } => {
                rewrite_expr_symbols(condition, locals, module_name, fn_rename, ty_rename);
                let mut b_locals = locals.clone();
                rewrite_stmts_symbols(body, &mut b_locals, module_name, fn_rename, ty_rename);
            }
            Statement::For { name, iterable, body } => {
                rewrite_expr_symbols(iterable, locals, module_name, fn_rename, ty_rename);
                let mut b_locals = locals.clone();
                b_locals.insert(name.clone());
                rewrite_stmts_symbols(body, &mut b_locals, module_name, fn_rename, ty_rename);
            }
            Statement::Match { scrutinee, arms } => {
                rewrite_expr_symbols(scrutinee, locals, module_name, fn_rename, ty_rename);
                for arm in arms {
                    if let Pattern::Variant { name, .. } = &mut arm.pattern {
                        if let Some(replaced) = rewrite_qualified_symbol(name, module_name, fn_rename, ty_rename) {
                            *name = replaced;
                        }
                    }
                    let mut arm_locals = locals.clone();
                    if let Pattern::Variant { binding: Some(b), .. } = &arm.pattern {
                        arm_locals.insert(b.clone());
                    }
                    rewrite_stmts_symbols(&mut arm.body, &mut arm_locals, module_name, fn_rename, ty_rename);
                }
            }
        }
    }
}

fn rewrite_function_symbols(
    f: &mut Function,
    rename_self: bool,
    module_name: &str,
    fn_rename: &HashMap<String, String>,
    ty_rename: &HashMap<String, String>,
) {
    if rename_self {
        f.name = rewrite_fn_raw_name(&f.name, fn_rename, ty_rename);
    }
    for p in &mut f.params {
        rewrite_type_ref(&mut p.ty, ty_rename);
    }
    if let Some(out) = &mut f.output {
        rewrite_type_ref(out, ty_rename);
    }
    for wp in &mut f.where_clause {
        rewrite_type_ref(&mut wp.ty, ty_rename);
    }
    let mut locals: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
    locals.insert("state".into());
    rewrite_stmts_symbols(&mut f.body, &mut locals, module_name, fn_rename, ty_rename);
}

fn rewrite_program_symbols(
    program: &mut Program,
    module_name: &str,
    fn_rename: &HashMap<String, String>,
    ty_rename: &HashMap<String, String>,
) {
    for al in &mut program.aliases {
        rewrite_type_ref(&mut al.target, ty_rename);
    }
    for td in &mut program.types {
        match td {
            TypeDecl::Struct(s) => {
                if let Some(anon) = ty_rename.get(&s.name) {
                    s.name = anon.clone();
                }
                for f in &mut s.fields {
                    rewrite_type_ref(&mut f.ty, ty_rename);
                }
                for wp in &mut s.where_clause {
                    rewrite_type_ref(&mut wp.ty, ty_rename);
                }
            }
            TypeDecl::Enum(e) => {
                if let Some(anon) = ty_rename.get(&e.name) {
                    e.name = anon.clone();
                }
                for v in &mut e.variants {
                    if let Some(p) = &mut v.payload {
                        rewrite_type_ref(p, ty_rename);
                    }
                }
                for wp in &mut e.where_clause {
                    rewrite_type_ref(&mut wp.ty, ty_rename);
                }
            }
        }
    }
    for tr in &mut program.traits {
        for wp in &mut tr.where_clause {
            rewrite_type_ref(&mut wp.ty, ty_rename);
        }
        for m in &mut tr.methods {
            rewrite_function_symbols(&mut m.function, false, module_name, fn_rename, ty_rename);
        }
    }
    for imp in &mut program.impls {
        rewrite_type_ref(&mut imp.for_type, ty_rename);
        for wp in &mut imp.where_clause {
            rewrite_type_ref(&mut wp.ty, ty_rename);
        }
        for assoc in &mut imp.associated_types {
            rewrite_type_ref(&mut assoc.ty, ty_rename);
        }
        for m in &mut imp.methods {
            rewrite_function_symbols(m, false, module_name, fn_rename, ty_rename);
        }
    }
    for item in &mut program.items {
        match item {
            Item::Function(f) => {
                rewrite_function_symbols(f, true, module_name, fn_rename, ty_rename);
            }
            Item::Actor(a) => {
                for p in &mut a.params {
                    rewrite_type_ref(&mut p.ty, ty_rename);
                }
                for wp in &mut a.where_clause {
                    rewrite_type_ref(&mut wp.ty, ty_rename);
                }
                for sf in &mut a.state {
                    rewrite_type_ref(&mut sf.ty, ty_rename);
                    let empty = HashSet::new();
                    rewrite_expr_symbols(&mut sf.initial, &empty, module_name, fn_rename, ty_rename);
                }
                for h in &mut a.handlers {
                    rewrite_function_symbols(h, false, module_name, fn_rename, ty_rename);
                }
                for up in &mut a.upgrades {
                    let mut locals = HashSet::from([up.old_parameter.clone(), "state".into()]);
                    rewrite_stmts_symbols(&mut up.body, &mut locals, module_name, fn_rename, ty_rename);
                }
            }
        }
    }
    if !program.spans.is_empty() {
        let old_spans = std::mem::take(&mut program.spans);
        for (k, mut v) in old_spans {
            let new_k = rewrite_fn_raw_name(&k, fn_rename, ty_rename);
            for (callee, _) in &mut v.calls {
                if let Some(replaced) = rewrite_qualified_symbol(callee, module_name, fn_rename, ty_rename) {
                    *callee = replaced;
                } else {
                    *callee = rewrite_fn_raw_name(callee, fn_rename, ty_rename);
                }
            }
            program.spans.insert(new_k, v);
        }
    }
}

fn collect_function_locals(stmts: &[Statement], out: &mut Vec<String>, seen: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Statement::Let { name, .. } => {
                if seen.insert(name.clone()) {
                    out.push(name.clone());
                }
            }
            Statement::Block(b) => collect_function_locals(b, out, seen),
            Statement::If { then_body, else_body, .. } => {
                collect_function_locals(then_body, out, seen);
                collect_function_locals(else_body, out, seen);
            }
            Statement::While { body, .. } => collect_function_locals(body, out, seen),
            Statement::For { name, body, .. } => {
                if seen.insert(name.clone()) {
                    out.push(name.clone());
                }
                collect_function_locals(body, out, seen);
            }
            Statement::Match { arms, .. } => {
                for arm in arms {
                    if let Pattern::Variant { binding: Some(b), .. } = &arm.pattern {
                        if seen.insert(b.clone()) {
                            out.push(b.clone());
                        }
                    }
                    collect_function_locals(&arm.body, out, seen);
                }
            }
            Statement::Return(_) | Statement::Expr(_) | Statement::Break | Statement::Continue => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Low-level Binary Primitives (LEB128 Varint + Contiguous String/Const Pools)
// ---------------------------------------------------------------------------

#[inline]
pub fn put_var_u32(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
pub fn put_var_u64(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
pub fn put_zigzag_i64(buf: &mut Vec<u8>, v: i64) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    put_var_u64(buf, zz);
}

#[inline]
pub fn get_var_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let &b = bytes.get(*pos).ok_or_else(|| "unexpected EOF in var_u32".to_owned())?;
        *pos += 1;
        result |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err("malformed var_u32 in CCM2".into())
}

#[inline]
pub fn get_var_u64(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let &b = bytes.get(*pos).ok_or_else(|| "unexpected EOF in var_u64".to_owned())?;
        *pos += 1;
        result |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err("malformed var_u64 in CCM2".into())
}

#[inline]
pub fn get_zigzag_i64(bytes: &[u8], pos: &mut usize) -> Result<i64, String> {
    let zz = get_var_u64(bytes, pos)?;
    Ok(((zz >> 1) as i64) ^ (-((zz & 1) as i64)))
}

#[inline]
fn get_u16_le(bytes: &[u8], pos: &mut usize) -> Result<u16, String> {
    let end = pos.checked_add(2).ok_or("offset overflow")?;
    let slice = bytes.get(*pos..end).ok_or("unexpected EOF reading u16")?;
    *pos = end;
    Ok(u16::from_le_bytes(slice.try_into().unwrap()))
}

#[inline]
fn get_u32_le(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let end = pos.checked_add(4).ok_or("offset overflow")?;
    let slice = bytes.get(*pos..end).ok_or("unexpected EOF reading u32")?;
    *pos = end;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

#[inline]
fn get_u64_le(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let end = pos.checked_add(8).ok_or("offset overflow")?;
    let slice = bytes.get(*pos..end).ok_or("unexpected EOF reading u64")?;
    *pos = end;
    Ok(u64::from_le_bytes(slice.try_into().unwrap()))
}

#[derive(Default)]
pub struct StringTableBuilder {
    index: HashMap<String, u32>,
    lengths: Vec<u32>,
    arena: Vec<u8>,
}

impl StringTableBuilder {
    pub fn new() -> Self {
        let mut s = Self::default();
        s.intern("");
        s
    }

    #[inline]
    pub fn intern(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.index.get(text) {
            return id;
        }
        let id = self.lengths.len() as u32;
        self.lengths.push(text.len() as u32);
        self.arena.extend_from_slice(text.as_bytes());
        self.index.insert(text.to_owned(), id);
        id
    }

    pub fn finish(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(8 + self.lengths.len() * 2 + self.arena.len());
        put_var_u32(&mut buf, self.lengths.len() as u32);
        put_var_u32(&mut buf, self.arena.len() as u32);
        for &len in &self.lengths {
            put_var_u32(&mut buf, len);
        }
        buf.extend_from_slice(&self.arena);
        buf
    }
}

pub struct StringTableView<'a> {
    arena: &'a str,
    ranges: Vec<(u32, u32)>,
}

impl<'a> StringTableView<'a> {
    pub fn decode(section: &'a [u8]) -> Result<Self, String> {
        let mut pos = 0usize;
        let count = get_var_u32(section, &mut pos)? as usize;
        if count > MAX_DECODE_ITEMS {
            return Err("STRT string count exceeds limit".into());
        }
        let arena_len = get_var_u32(section, &mut pos)? as usize;
        let mut ranges = Vec::with_capacity(count);
        let mut cursor = 0u32;
        for _ in 0..count {
            let len = get_var_u32(section, &mut pos)?;
            let next = cursor.checked_add(len).ok_or("STRT range overflow")?;
            ranges.push((cursor, next));
            cursor = next;
        }
        if cursor as usize != arena_len || pos.checked_add(arena_len) != Some(section.len()) {
            return Err("STRT arena size mismatch".into());
        }
        // Single vectorized UTF-8 validation pass across the entire string arena!
        let arena = std::str::from_utf8(&section[pos..]).map_err(|_| "invalid UTF-8 in STRT")?;
        Ok(Self { arena, ranges })
    }

    #[inline]
    pub fn get(&self, id: u32) -> Result<&'a str, String> {
        let &(start, end) = self
            .ranges
            .get(id as usize)
            .ok_or_else(|| format!("invalid StrId {id}"))?;
        self.arena
            .get(start as usize..end as usize)
            .ok_or_else(|| "STRT UTF-8 boundary mismatch".into())
    }

    #[inline]
    pub fn get_owned(&self, id: u32) -> Result<String, String> {
        self.get(id).map(str::to_owned)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ConstEntry {
    I64(i64),
    U64(u64),
    U128(u128),
    Float(u32),
    Str(u32),
}

#[derive(Default)]
pub struct ConstPoolBuilder {
    index: HashMap<ConstEntry, u32>,
    items: Vec<ConstEntry>,
}

impl ConstPoolBuilder {
    fn intern(&mut self, entry: ConstEntry) -> u32 {
        if let Some(&id) = self.index.get(&entry) {
            return id;
        }
        let id = self.items.len() as u32;
        self.items.push(entry.clone());
        self.index.insert(entry, id);
        id
    }

    fn finish(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.items.len() * 5);
        put_var_u32(&mut out, self.items.len() as u32);
        for item in &self.items {
            match item {
                ConstEntry::I64(v) => {
                    out.push(1);
                    put_zigzag_i64(&mut out, *v);
                }
                ConstEntry::U64(v) => {
                    out.push(2);
                    put_var_u64(&mut out, *v);
                }
                ConstEntry::U128(v) => {
                    out.push(3);
                    out.extend_from_slice(&v.to_le_bytes());
                }
                ConstEntry::Float(sid) => {
                    out.push(4);
                    put_var_u32(&mut out, *sid);
                }
                ConstEntry::Str(sid) => {
                    out.push(5);
                    put_var_u32(&mut out, *sid);
                }
            }
        }
        out
    }
}

pub struct ConstPoolView {
    items: Vec<ConstEntry>,
}

impl ConstPoolView {
    fn decode(section: &[u8]) -> Result<Self, String> {
        let mut pos = 0usize;
        let count = get_var_u32(section, &mut pos)? as usize;
        if count > MAX_DECODE_ITEMS {
            return Err("CNST count exceeds limit".into());
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let &tag = section.get(pos).ok_or("unexpected EOF in CNST")?;
            pos += 1;
            let entry = match tag {
                1 => ConstEntry::I64(get_zigzag_i64(section, &mut pos)?),
                2 => ConstEntry::U64(get_var_u64(section, &mut pos)?),
                3 => {
                    let end = pos.checked_add(16).ok_or("CNST u128 overflow")?;
                    let b = section.get(pos..end).ok_or("unexpected EOF in CNST u128")?;
                    pos = end;
                    ConstEntry::U128(u128::from_le_bytes(b.try_into().unwrap()))
                }
                4 => ConstEntry::Float(get_var_u32(section, &mut pos)?),
                5 => ConstEntry::Str(get_var_u32(section, &mut pos)?),
                other => return Err(format!("unknown CNST tag {other}")),
            };
            items.push(entry);
        }
        if pos != section.len() {
            return Err("trailing bytes in CNST".into());
        }
        Ok(Self { items })
    }

    fn get(&self, id: u32) -> Result<&ConstEntry, String> {
        self.items
            .get(id as usize)
            .ok_or_else(|| format!("invalid ConstId {id}"))
    }
}

// ---------------------------------------------------------------------------
// Binary Program AST / TMIR Serializer & Deserializer
// ---------------------------------------------------------------------------

pub fn encode_program_ir(
    program: &Program,
    strings: &mut StringTableBuilder,
    consts: &mut Option<&mut ConstPoolBuilder>,
    out: &mut Vec<u8>,
) {
    match &program.module {
        Some(m) => {
            out.push(1);
            put_var_u32(out, strings.intern(m));
        }
        None => out.push(0),
    }
    put_var_u32(out, program.imports.len() as u32);
    for imp in &program.imports {
        put_var_u32(out, strings.intern(imp));
    }
    put_var_u32(out, program.aliases.len() as u32);
    for al in &program.aliases {
        put_var_u32(out, strings.intern(&al.name));
        encode_str_vec(&al.type_params, strings, out);
        encode_type(&al.target, strings, out);
        out.push(u8::from(al.public));
    }
    put_var_u32(out, program.types.len() as u32);
    for td in &program.types {
        match td {
            TypeDecl::Struct(s) => {
                out.push(1);
                put_var_u32(out, strings.intern(&s.name));
                encode_str_vec(&s.type_params, strings, out);
                encode_opt_str_vec(&s.type_bounds, strings, out);
                encode_where_clause(&s.where_clause, strings, out);
                encode_params(&s.fields, strings, out);
                out.push(u8::from(s.public));
            }
            TypeDecl::Enum(e) => {
                out.push(2);
                put_var_u32(out, strings.intern(&e.name));
                encode_str_vec(&e.type_params, strings, out);
                encode_opt_str_vec(&e.type_bounds, strings, out);
                encode_where_clause(&e.where_clause, strings, out);
                put_var_u32(out, e.variants.len() as u32);
                for v in &e.variants {
                    put_var_u32(out, strings.intern(&v.name));
                    match &v.payload {
                        Some(t) => {
                            out.push(1);
                            encode_type(t, strings, out);
                        }
                        None => out.push(0),
                    }
                }
                out.push(u8::from(e.public));
            }
        }
    }
    put_var_u32(out, program.traits.len() as u32);
    for tr in &program.traits {
        put_var_u32(out, strings.intern(&tr.name));
        encode_opt_str(tr.supertraits.as_deref(), strings, out);
        encode_where_clause(&tr.where_clause, strings, out);
        put_var_u32(out, tr.associated_types.len() as u32);
        for at in &tr.associated_types {
            put_var_u32(out, strings.intern(&at.name));
            encode_opt_str(at.bound.as_deref(), strings, out);
        }
        put_var_u32(out, tr.methods.len() as u32);
        for tm in &tr.methods {
            encode_function(&tm.function, strings, consts, out);
            out.push(u8::from(tm.has_default));
        }
    }
    put_var_u32(out, program.impls.len() as u32);
    for imp in &program.impls {
        put_var_u32(out, strings.intern(&imp.trait_name));
        encode_type(&imp.for_type, strings, out);
        encode_str_vec(&imp.type_params, strings, out);
        encode_opt_str_vec(&imp.type_bounds, strings, out);
        encode_where_clause(&imp.where_clause, strings, out);
        encode_params(&imp.associated_types, strings, out);
        put_var_u32(out, imp.methods.len() as u32);
        for m in &imp.methods {
            encode_function(m, strings, consts, out);
        }
    }
    put_var_u32(out, program.items.len() as u32);
    for item in &program.items {
        match item {
            Item::Function(f) => {
                out.push(1);
                encode_function(f, strings, consts, out);
            }
            Item::Actor(a) => {
                out.push(2);
                put_var_u32(out, strings.intern(&a.name));
                encode_str_vec(&a.type_params, strings, out);
                encode_opt_str_vec(&a.type_bounds, strings, out);
                encode_where_clause(&a.where_clause, strings, out);
                match a.state_version {
                    Some(v) => {
                        out.push(1);
                        put_var_u32(out, v);
                    }
                    None => out.push(0),
                }
                encode_params(&a.params, strings, out);
                put_var_u32(out, a.state.len() as u32);
                for sf in &a.state {
                    match sf.id {
                        Some(id) => {
                            out.push(1);
                            put_var_u32(out, id);
                        }
                        None => out.push(0),
                    }
                    put_var_u32(out, strings.intern(&sf.name));
                    encode_type(&sf.ty, strings, out);
                    encode_expr(&sf.initial, strings, consts, out);
                }
                put_var_u32(out, a.handlers.len() as u32);
                for h in &a.handlers {
                    encode_function(h, strings, consts, out);
                }
                put_var_u32(out, a.upgrades.len() as u32);
                for up in &a.upgrades {
                    put_var_u32(out, up.from);
                    put_var_u32(out, up.to);
                    put_var_u32(out, strings.intern(&up.old_parameter));
                    encode_stmts(&up.body, strings, consts, out);
                }
            }
        }
    }
}

pub fn decode_program_ir(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    consts: Option<&ConstPoolView>,
) -> Result<Program, String> {
    let mod_flag = *bytes.get(*pos).ok_or("unexpected EOF in Program.module")?;
    *pos += 1;
    let module = if mod_flag != 0 {
        Some(strings.get_owned(get_var_u32(bytes, pos)?)?)
    } else {
        None
    };
    let imp_count = get_var_u32(bytes, pos)? as usize;
    if imp_count > MAX_DECODE_ITEMS {
        return Err("imports exceed limit".into());
    }
    let mut imports = Vec::with_capacity(imp_count);
    for _ in 0..imp_count {
        imports.push(strings.get_owned(get_var_u32(bytes, pos)?)?);
    }
    let alias_count = get_var_u32(bytes, pos)? as usize;
    if alias_count > MAX_DECODE_ITEMS {
        return Err("aliases exceed limit".into());
    }
    let mut aliases = Vec::with_capacity(alias_count);
    for _ in 0..alias_count {
        let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
        let type_params = decode_str_vec(bytes, pos, strings)?;
        let target = decode_type(bytes, pos, strings)?;
        let public = read_bool(bytes, pos)?;
        aliases.push(TypeAlias { name, type_params, target, public });
    }
    let td_count = get_var_u32(bytes, pos)? as usize;
    if td_count > MAX_DECODE_ITEMS {
        return Err("types exceed limit".into());
    }
    let mut types = Vec::with_capacity(td_count);
    for _ in 0..td_count {
        let tag = read_u8(bytes, pos)?;
        match tag {
            1 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let type_params = decode_str_vec(bytes, pos, strings)?;
                let type_bounds = decode_opt_str_vec(bytes, pos, strings)?;
                let where_clause = decode_where_clause(bytes, pos, strings)?;
                let fields = decode_params(bytes, pos, strings)?;
                let public = read_bool(bytes, pos)?;
                types.push(TypeDecl::Struct(StructDecl {
                    name,
                    type_params,
                    type_bounds,
                    where_clause,
                    fields,
                    public,
                }));
            }
            2 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let type_params = decode_str_vec(bytes, pos, strings)?;
                let type_bounds = decode_opt_str_vec(bytes, pos, strings)?;
                let where_clause = decode_where_clause(bytes, pos, strings)?;
                let v_count = get_var_u32(bytes, pos)? as usize;
                if v_count > MAX_DECODE_ITEMS {
                    return Err("enum variants exceed limit".into());
                }
                let mut variants = Vec::with_capacity(v_count);
                for _ in 0..v_count {
                    let vname = strings.get_owned(get_var_u32(bytes, pos)?)?;
                    let payload = if read_bool(bytes, pos)? {
                        Some(decode_type(bytes, pos, strings)?)
                    } else {
                        None
                    };
                    variants.push(EnumVariant { name: vname, payload });
                }
                let public = read_bool(bytes, pos)?;
                types.push(TypeDecl::Enum(EnumDecl {
                    name,
                    type_params,
                    type_bounds,
                    where_clause,
                    variants,
                    public,
                }));
            }
            other => return Err(format!("invalid TypeDecl tag {other}")),
        }
    }
    let tr_count = get_var_u32(bytes, pos)? as usize;
    if tr_count > MAX_DECODE_ITEMS {
        return Err("traits exceed limit".into());
    }
    let mut traits = Vec::with_capacity(tr_count);
    for _ in 0..tr_count {
        let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
        let supertraits = decode_opt_str(bytes, pos, strings)?;
        let where_clause = decode_where_clause(bytes, pos, strings)?;
        let at_count = get_var_u32(bytes, pos)? as usize;
        let mut associated_types = Vec::with_capacity(at_count.min(1024));
        for _ in 0..at_count {
            let at_name = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let bound = decode_opt_str(bytes, pos, strings)?;
            associated_types.push(AssociatedType { name: at_name, bound });
        }
        let m_count = get_var_u32(bytes, pos)? as usize;
        let mut methods = Vec::with_capacity(m_count.min(1024));
        for _ in 0..m_count {
            let function = decode_function(bytes, pos, strings, consts)?;
            let has_default = read_bool(bytes, pos)?;
            methods.push(TraitMethod { function, has_default });
        }
        traits.push(TraitDecl { name, supertraits, where_clause, associated_types, methods });
    }
    let impl_count = get_var_u32(bytes, pos)? as usize;
    if impl_count > MAX_DECODE_ITEMS {
        return Err("impls exceed limit".into());
    }
    let mut impls = Vec::with_capacity(impl_count);
    for _ in 0..impl_count {
        let trait_name = strings.get_owned(get_var_u32(bytes, pos)?)?;
        let for_type = decode_type(bytes, pos, strings)?;
        let type_params = decode_str_vec(bytes, pos, strings)?;
        let type_bounds = decode_opt_str_vec(bytes, pos, strings)?;
        let where_clause = decode_where_clause(bytes, pos, strings)?;
        let associated_types = decode_params(bytes, pos, strings)?;
        let m_count = get_var_u32(bytes, pos)? as usize;
        let mut methods = Vec::with_capacity(m_count.min(1024));
        for _ in 0..m_count {
            methods.push(decode_function(bytes, pos, strings, consts)?);
        }
        impls.push(ImplDecl {
            trait_name,
            for_type,
            type_params,
            type_bounds,
            where_clause,
            associated_types,
            methods,
        });
    }
    let item_count = get_var_u32(bytes, pos)? as usize;
    if item_count > MAX_DECODE_ITEMS {
        return Err("items exceed limit".into());
    }
    let mut items = Vec::with_capacity(item_count);
    for _ in 0..item_count {
        match read_u8(bytes, pos)? {
            1 => items.push(Item::Function(decode_function(bytes, pos, strings, consts)?)),
            2 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let type_params = decode_str_vec(bytes, pos, strings)?;
                let type_bounds = decode_opt_str_vec(bytes, pos, strings)?;
                let where_clause = decode_where_clause(bytes, pos, strings)?;
                let state_version = if read_bool(bytes, pos)? {
                    Some(get_var_u32(bytes, pos)?)
                } else {
                    None
                };
                let params = decode_params(bytes, pos, strings)?;
                let sf_count = get_var_u32(bytes, pos)? as usize;
                let mut state = Vec::with_capacity(sf_count.min(4096));
                for _ in 0..sf_count {
                    let id = if read_bool(bytes, pos)? {
                        Some(get_var_u32(bytes, pos)?)
                    } else {
                        None
                    };
                    let sname = strings.get_owned(get_var_u32(bytes, pos)?)?;
                    let ty = decode_type(bytes, pos, strings)?;
                    let initial = decode_expr(bytes, pos, strings, consts)?;
                    state.push(StateField { id, name: sname, ty, initial });
                }
                let h_count = get_var_u32(bytes, pos)? as usize;
                let mut handlers = Vec::with_capacity(h_count.min(4096));
                for _ in 0..h_count {
                    handlers.push(decode_function(bytes, pos, strings, consts)?);
                }
                let u_count = get_var_u32(bytes, pos)? as usize;
                let mut upgrades = Vec::with_capacity(u_count.min(1024));
                for _ in 0..u_count {
                    let from = get_var_u32(bytes, pos)?;
                    let to = get_var_u32(bytes, pos)?;
                    let old_parameter = strings.get_owned(get_var_u32(bytes, pos)?)?;
                    let body = decode_stmts(bytes, pos, strings, consts)?;
                    upgrades.push(UpgradeDecl { from, to, old_parameter, body });
                }
                items.push(Item::Actor(Actor {
                    name,
                    type_params,
                    type_bounds,
                    where_clause,
                    state_version,
                    params,
                    state,
                    handlers,
                    upgrades,
                }));
            }
            other => return Err(format!("invalid Item tag {other}")),
        }
    }
    Ok(Program {
        module,
        imports,
        aliases,
        types,
        traits,
        impls,
        items,
        spans: HashMap::new(),
    })
}

fn read_u8(bytes: &[u8], pos: &mut usize) -> Result<u8, String> {
    let &b = bytes.get(*pos).ok_or("unexpected EOF")?;
    *pos += 1;
    Ok(b)
}

fn read_bool(bytes: &[u8], pos: &mut usize) -> Result<bool, String> {
    Ok(read_u8(bytes, pos)? != 0)
}

fn encode_opt_str(val: Option<&str>, strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    match val {
        Some(s) => {
            out.push(1);
            put_var_u32(out, strings.intern(s));
        }
        None => out.push(0),
    }
}

fn decode_opt_str(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Option<String>, String> {
    if read_bool(bytes, pos)? {
        Ok(Some(strings.get_owned(get_var_u32(bytes, pos)?)?))
    } else {
        Ok(None)
    }
}

fn encode_str_vec(items: &[String], strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    put_var_u32(out, items.len() as u32);
    for s in items {
        put_var_u32(out, strings.intern(s));
    }
}

fn decode_str_vec(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Vec<String>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_DECODE_ITEMS {
        return Err("string vector exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(strings.get_owned(get_var_u32(bytes, pos)?)?);
    }
    Ok(out)
}

fn encode_opt_str_vec(items: &[Option<String>], strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    put_var_u32(out, items.len() as u32);
    for item in items {
        encode_opt_str(item.as_deref(), strings, out);
    }
}

fn decode_opt_str_vec(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Vec<Option<String>>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_DECODE_ITEMS {
        return Err("optional string vector exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(decode_opt_str(bytes, pos, strings)?);
    }
    Ok(out)
}

fn encode_type(ty: &Type, strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    put_var_u32(out, strings.intern(&ty.name));
    put_var_u32(out, ty.arguments.len() as u32);
    for arg in &ty.arguments {
        encode_type(arg, strings, out);
    }
}

fn decode_type(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Type, String> {
    let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
    let n = get_var_u32(bytes, pos)? as usize;
    if n > 256 {
        return Err("type arguments exceed limit".into());
    }
    let mut arguments = Vec::with_capacity(n);
    for _ in 0..n {
        arguments.push(decode_type(bytes, pos, strings)?);
    }
    Ok(Type { name, arguments })
}

fn encode_params(params: &[Parameter], strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    put_var_u32(out, params.len() as u32);
    for p in params {
        put_var_u32(out, strings.intern(&p.name));
        encode_type(&p.ty, strings, out);
    }
}

fn decode_params(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Vec<Parameter>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > 16384 {
        return Err("parameter count exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
        let ty = decode_type(bytes, pos, strings)?;
        out.push(Parameter { name, ty });
    }
    Ok(out)
}

fn encode_where_clause(clauses: &[WherePredicate], strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    put_var_u32(out, clauses.len() as u32);
    for wp in clauses {
        encode_type(&wp.ty, strings, out);
        put_var_u32(out, strings.intern(&wp.bound));
    }
}

fn decode_where_clause(bytes: &[u8], pos: &mut usize, strings: &StringTableView<'_>) -> Result<Vec<WherePredicate>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > 4096 {
        return Err("where clause exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let ty = decode_type(bytes, pos, strings)?;
        let bound = strings.get_owned(get_var_u32(bytes, pos)?)?;
        out.push(WherePredicate { ty, bound });
    }
    Ok(out)
}

fn encode_function(
    f: &Function,
    strings: &mut StringTableBuilder,
    consts: &mut Option<&mut ConstPoolBuilder>,
    out: &mut Vec<u8>,
) {
    put_var_u32(out, strings.intern(&f.name));
    encode_str_vec(&f.type_params, strings, out);
    encode_opt_str_vec(&f.type_bounds, strings, out);
    encode_where_clause(&f.where_clause, strings, out);
    let mut flags = 0u8;
    if f.is_async {
        flags |= 1;
    }
    if f.public {
        flags |= 2;
    }
    if f.message_id.is_some() {
        flags |= 4;
    }
    if f.output.is_some() {
        flags |= 8;
    }
    out.push(flags);
    if let Some(mid) = f.message_id {
        put_var_u32(out, mid);
    }
    encode_params(&f.params, strings, out);
    if let Some(ret) = &f.output {
        encode_type(ret, strings, out);
    }
    encode_stmts(&f.body, strings, consts, out);
}

fn decode_function(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    consts: Option<&ConstPoolView>,
) -> Result<Function, String> {
    let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
    let type_params = decode_str_vec(bytes, pos, strings)?;
    let type_bounds = decode_opt_str_vec(bytes, pos, strings)?;
    let where_clause = decode_where_clause(bytes, pos, strings)?;
    let flags = read_u8(bytes, pos)?;
    let is_async = (flags & 1) != 0;
    let public = (flags & 2) != 0;
    let message_id = if (flags & 4) != 0 {
        Some(get_var_u32(bytes, pos)?)
    } else {
        None
    };
    let params = decode_params(bytes, pos, strings)?;
    let output = if (flags & 8) != 0 {
        Some(decode_type(bytes, pos, strings)?)
    } else {
        None
    };
    let body = decode_stmts(bytes, pos, strings, consts)?;
    Ok(Function {
        name,
        type_params,
        type_bounds,
        where_clause,
        is_async,
        public,
        message_id,
        params,
        output,
        body,
    })
}

fn encode_stmts(
    stmts: &[Statement],
    strings: &mut StringTableBuilder,
    consts: &mut Option<&mut ConstPoolBuilder>,
    out: &mut Vec<u8>,
) {
    put_var_u32(out, stmts.len() as u32);
    for stmt in stmts {
        match stmt {
            Statement::Let { name, ty, value } => {
                out.push(1);
                put_var_u32(out, strings.intern(name));
                match ty {
                    Some(t) => {
                        out.push(1);
                        encode_type(t, strings, out);
                    }
                    None => out.push(0),
                }
                encode_expr(value, strings, consts, out);
            }
            Statement::Return(None) => out.push(2),
            Statement::Return(Some(e)) => {
                out.push(3);
                encode_expr(e, strings, consts, out);
            }
            Statement::Expr(e) => {
                out.push(4);
                encode_expr(e, strings, consts, out);
            }
            Statement::Block(b) => {
                out.push(5);
                encode_stmts(b, strings, consts, out);
            }
            Statement::Match { scrutinee, arms } => {
                out.push(6);
                encode_expr(scrutinee, strings, consts, out);
                encode_arms(arms, strings, consts, out);
            }
            Statement::If { condition, then_body, else_body } => {
                out.push(7);
                encode_expr(condition, strings, consts, out);
                encode_stmts(then_body, strings, consts, out);
                encode_stmts(else_body, strings, consts, out);
            }
            Statement::While { condition, body } => {
                out.push(8);
                encode_expr(condition, strings, consts, out);
                encode_stmts(body, strings, consts, out);
            }
            Statement::For { name, iterable, body } => {
                out.push(9);
                put_var_u32(out, strings.intern(name));
                encode_expr(iterable, strings, consts, out);
                encode_stmts(body, strings, consts, out);
            }
            Statement::Break => out.push(10),
            Statement::Continue => out.push(11),
        }
    }
}

fn decode_stmts(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    consts: Option<&ConstPoolView>,
) -> Result<Vec<Statement>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_DECODE_ITEMS {
        return Err("statement block exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let stmt = match read_u8(bytes, pos)? {
            1 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let ty = if read_bool(bytes, pos)? {
                    Some(decode_type(bytes, pos, strings)?)
                } else {
                    None
                };
                let value = decode_expr(bytes, pos, strings, consts)?;
                Statement::Let { name, ty, value }
            }
            2 => Statement::Return(None),
            3 => Statement::Return(Some(decode_expr(bytes, pos, strings, consts)?)),
            4 => Statement::Expr(decode_expr(bytes, pos, strings, consts)?),
            5 => Statement::Block(decode_stmts(bytes, pos, strings, consts)?),
            6 => {
                let scrutinee = decode_expr(bytes, pos, strings, consts)?;
                let arms = decode_arms(bytes, pos, strings, consts)?;
                Statement::Match { scrutinee, arms }
            }
            7 => {
                let condition = decode_expr(bytes, pos, strings, consts)?;
                let then_body = decode_stmts(bytes, pos, strings, consts)?;
                let else_body = decode_stmts(bytes, pos, strings, consts)?;
                Statement::If { condition, then_body, else_body }
            }
            8 => {
                let condition = decode_expr(bytes, pos, strings, consts)?;
                let body = decode_stmts(bytes, pos, strings, consts)?;
                Statement::While { condition, body }
            }
            9 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let iterable = decode_expr(bytes, pos, strings, consts)?;
                let body = decode_stmts(bytes, pos, strings, consts)?;
                Statement::For { name, iterable, body }
            }
            10 => Statement::Break,
            11 => Statement::Continue,
            other => return Err(format!("invalid Statement tag {other}")),
        };
        out.push(stmt);
    }
    Ok(out)
}

fn encode_arms(
    arms: &[MatchArm],
    strings: &mut StringTableBuilder,
    consts: &mut Option<&mut ConstPoolBuilder>,
    out: &mut Vec<u8>,
) {
    put_var_u32(out, arms.len() as u32);
    for arm in arms {
        match &arm.pattern {
            Pattern::Wildcard => out.push(1),
            Pattern::Bool(false) => out.push(2),
            Pattern::Bool(true) => out.push(3),
            Pattern::Integer(v) => {
                out.push(4);
                put_zigzag_i64(out, *v);
            }
            Pattern::UnsignedInteger(v) => {
                out.push(5);
                put_var_u64(out, *v);
            }
            Pattern::Atom(s) => {
                out.push(6);
                put_var_u32(out, strings.intern(s));
            }
            Pattern::Variant { name, binding } => {
                out.push(7);
                put_var_u32(out, strings.intern(name));
                encode_opt_str(binding.as_deref(), strings, out);
            }
        }
        encode_stmts(&arm.body, strings, consts, out);
    }
}

fn decode_arms(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    consts: Option<&ConstPoolView>,
) -> Result<Vec<MatchArm>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_DECODE_ITEMS {
        return Err("match arms exceed limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let pattern = match read_u8(bytes, pos)? {
            1 => Pattern::Wildcard,
            2 => Pattern::Bool(false),
            3 => Pattern::Bool(true),
            4 => Pattern::Integer(get_zigzag_i64(bytes, pos)?),
            5 => Pattern::UnsignedInteger(get_var_u64(bytes, pos)?),
            6 => Pattern::Atom(strings.get_owned(get_var_u32(bytes, pos)?)?),
            7 => {
                let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let binding = decode_opt_str(bytes, pos, strings)?;
                Pattern::Variant { name, binding }
            }
            other => return Err(format!("invalid Pattern tag {other}")),
        };
        let body = decode_stmts(bytes, pos, strings, consts)?;
        out.push(MatchArm { pattern, body });
    }
    Ok(out)
}

fn encode_expr(
    expr: &Expr,
    strings: &mut StringTableBuilder,
    consts: &mut Option<&mut ConstPoolBuilder>,
    out: &mut Vec<u8>,
) {
    match expr {
        Expr::Integer(v) => {
            if let Some(cp) = consts.as_deref_mut() {
                if !(-64..=64).contains(v) {
                    out.push(21);
                    put_var_u32(out, cp.intern(ConstEntry::I64(*v)));
                    return;
                }
            }
            out.push(1);
            put_zigzag_i64(out, *v);
        }
        Expr::UnsignedInteger(v) => {
            if let Some(cp) = consts.as_deref_mut() {
                if *v > 127 {
                    out.push(22);
                    put_var_u32(out, cp.intern(ConstEntry::U64(*v)));
                    return;
                }
            }
            out.push(2);
            put_var_u64(out, *v);
        }
        Expr::WideInteger(v) => {
            if let Some(cp) = consts.as_deref_mut() {
                out.push(23);
                put_var_u32(out, cp.intern(ConstEntry::U128(*v)));
            } else {
                out.push(3);
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        Expr::Float(s) => {
            let sid = strings.intern(s);
            if let Some(cp) = consts.as_deref_mut() {
                out.push(24);
                put_var_u32(out, cp.intern(ConstEntry::Float(sid)));
            } else {
                out.push(4);
                put_var_u32(out, sid);
            }
        }
        Expr::Boolean(false) => out.push(5),
        Expr::Boolean(true) => out.push(6),
        Expr::String(s) => {
            let sid = strings.intern(s);
            if let Some(cp) = consts.as_deref_mut() {
                out.push(25);
                put_var_u32(out, cp.intern(ConstEntry::Str(sid)));
            } else {
                out.push(7);
                put_var_u32(out, sid);
            }
        }
        Expr::Atom(s) => {
            out.push(8);
            put_var_u32(out, strings.intern(s));
        }
        Expr::Char(c) => {
            out.push(9);
            put_var_u32(out, *c as u32);
        }
        Expr::Variable(s) => {
            out.push(10);
            put_var_u32(out, strings.intern(s));
        }
        Expr::Case { scrutinee, arms } => {
            out.push(11);
            encode_expr(scrutinee, strings, consts, out);
            encode_arms(arms, strings, consts, out);
        }
        Expr::Typed { ty, expression } => {
            out.push(12);
            encode_type(ty, strings, out);
            encode_expr(expression, strings, consts, out);
        }
        Expr::Unary { operator, operand } => {
            out.push(13);
            put_var_u32(out, strings.intern(operator));
            encode_expr(operand, strings, consts, out);
        }
        Expr::Binary { operator, left, right } => {
            out.push(14);
            put_var_u32(out, strings.intern(operator));
            encode_expr(left, strings, consts, out);
            encode_expr(right, strings, consts, out);
        }
        Expr::Call { callee, arguments } => {
            out.push(15);
            encode_expr(callee, strings, consts, out);
            put_var_u32(out, arguments.len() as u32);
            for a in arguments {
                encode_expr(a, strings, consts, out);
            }
        }
        Expr::Field { base, name } => {
            out.push(16);
            encode_expr(base, strings, consts, out);
            put_var_u32(out, strings.intern(name));
        }
        Expr::Record { name, fields } => {
            out.push(17);
            put_var_u32(out, strings.intern(name));
            put_var_u32(out, fields.len() as u32);
            for (fname, fval) in fields {
                put_var_u32(out, strings.intern(fname));
                encode_expr(fval, strings, consts, out);
            }
        }
        Expr::Array(items) => {
            out.push(18);
            put_var_u32(out, items.len() as u32);
            for item in items {
                encode_expr(item, strings, consts, out);
            }
        }
        Expr::MapLiteral(entries) => {
            out.push(19);
            put_var_u32(out, entries.len() as u32);
            for (k, v) in entries {
                encode_expr(k, strings, consts, out);
                encode_expr(v, strings, consts, out);
            }
        }
        Expr::BinaryLiteral(items) => {
            out.push(20);
            put_var_u32(out, items.len() as u32);
            for item in items {
                encode_expr(item, strings, consts, out);
            }
        }
        Expr::Comprehension { output, qualifiers } => {
            out.push(26);
            match output {
                ComprehensionOutput::List(e) => {
                    out.push(1);
                    encode_expr(e, strings, consts, out);
                }
                ComprehensionOutput::Map { key, value } => {
                    out.push(2);
                    encode_expr(key, strings, consts, out);
                    encode_expr(value, strings, consts, out);
                }
                ComprehensionOutput::Binary(elems) => {
                    out.push(3);
                    put_var_u32(out, elems.len() as u32);
                    for e in elems {
                        encode_expr(e, strings, consts, out);
                    }
                }
            }
            put_var_u32(out, qualifiers.len() as u32);
            for q in qualifiers {
                match q {
                    Qualifier::Generate { name, iterable } => {
                        out.push(1);
                        put_var_u32(out, strings.intern(name));
                        encode_expr(iterable, strings, consts, out);
                    }
                    Qualifier::MapGenerate { key, value, iterable } => {
                        out.push(2);
                        put_var_u32(out, strings.intern(key));
                        put_var_u32(out, strings.intern(value));
                        encode_expr(iterable, strings, consts, out);
                    }
                    Qualifier::BinaryGenerate { name, iterable } => {
                        out.push(3);
                        put_var_u32(out, strings.intern(name));
                        encode_expr(iterable, strings, consts, out);
                    }
                    Qualifier::Filter(cond) => {
                        out.push(4);
                        encode_expr(cond, strings, consts, out);
                    }
                }
            }
        }
        Expr::Index { base, index } => {
            out.push(27);
            encode_expr(base, strings, consts, out);
            encode_expr(index, strings, consts, out);
        }
        Expr::Slice { base, start, end } => {
            out.push(28);
            encode_expr(base, strings, consts, out);
            match start {
                Some(s) => {
                    out.push(1);
                    encode_expr(s, strings, consts, out);
                }
                None => out.push(0),
            }
            match end {
                Some(e) => {
                    out.push(1);
                    encode_expr(e, strings, consts, out);
                }
                None => out.push(0),
            }
        }
        Expr::Group(inner) => {
            out.push(29);
            encode_expr(inner, strings, consts, out);
        }
        Expr::Try(t) => {
            out.push(30);
            encode_stmts(&t.body, strings, consts, out);
            match &t.of_matcher {
                Some((scrut, matcher)) => {
                    out.push(1);
                    put_var_u32(out, strings.intern(scrut));
                    encode_expr(matcher, strings, consts, out);
                }
                None => out.push(0),
            }
            match &t.catch_matcher {
                Some((scrut, has_trace, matcher)) => {
                    out.push(1);
                    put_var_u32(out, strings.intern(scrut));
                    out.push(u8::from(*has_trace));
                    encode_expr(matcher, strings, consts, out);
                }
                None => out.push(0),
            }
            encode_stmts(&t.after_body, strings, consts, out);
        }
    }
}

fn decode_expr(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    consts: Option<&ConstPoolView>,
) -> Result<Expr, String> {
    let tag = read_u8(bytes, pos)?;
    Ok(match tag {
        1 => Expr::Integer(get_zigzag_i64(bytes, pos)?),
        2 => Expr::UnsignedInteger(get_var_u64(bytes, pos)?),
        3 => {
            let end = pos.checked_add(16).ok_or("u128 overflow")?;
            let b = bytes.get(*pos..end).ok_or("unexpected EOF in u128")?;
            *pos = end;
            Expr::WideInteger(u128::from_le_bytes(b.try_into().unwrap()))
        }
        4 => Expr::Float(strings.get_owned(get_var_u32(bytes, pos)?)?),
        5 => Expr::Boolean(false),
        6 => Expr::Boolean(true),
        7 => Expr::String(strings.get_owned(get_var_u32(bytes, pos)?)?),
        8 => Expr::Atom(strings.get_owned(get_var_u32(bytes, pos)?)?),
        9 => {
            let cp = get_var_u32(bytes, pos)?;
            Expr::Char(char::from_u32(cp).ok_or("invalid char codepoint")?)
        }
        10 => Expr::Variable(strings.get_owned(get_var_u32(bytes, pos)?)?),
        11 => {
            let scrutinee = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let arms = decode_arms(bytes, pos, strings, consts)?;
            Expr::Case { scrutinee, arms }
        }
        12 => {
            let ty = decode_type(bytes, pos, strings)?;
            let expression = Box::new(decode_expr(bytes, pos, strings, consts)?);
            Expr::Typed { ty, expression }
        }
        13 => {
            let operator = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let operand = Box::new(decode_expr(bytes, pos, strings, consts)?);
            Expr::Unary { operator, operand }
        }
        14 => {
            let operator = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let left = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let right = Box::new(decode_expr(bytes, pos, strings, consts)?);
            Expr::Binary { operator, left, right }
        }
        15 => {
            let callee = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let n = get_var_u32(bytes, pos)? as usize;
            if n > 16384 {
                return Err("call arguments exceed limit".into());
            }
            let mut arguments = Vec::with_capacity(n);
            for _ in 0..n {
                arguments.push(decode_expr(bytes, pos, strings, consts)?);
            }
            Expr::Call { callee, arguments }
        }
        16 => {
            let base = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
            Expr::Field { base, name }
        }
        17 => {
            let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let n = get_var_u32(bytes, pos)? as usize;
            if n > 16384 {
                return Err("record fields exceed limit".into());
            }
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n {
                let fname = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let fval = decode_expr(bytes, pos, strings, consts)?;
                fields.push((fname, fval));
            }
            Expr::Record { name, fields }
        }
        18 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_DECODE_ITEMS {
                return Err("array elements exceed limit".into());
            }
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(decode_expr(bytes, pos, strings, consts)?);
            }
            Expr::Array(items)
        }
        19 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_DECODE_ITEMS {
                return Err("map entries exceed limit".into());
            }
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let k = decode_expr(bytes, pos, strings, consts)?;
                let v = decode_expr(bytes, pos, strings, consts)?;
                entries.push((k, v));
            }
            Expr::MapLiteral(entries)
        }
        20 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_DECODE_ITEMS {
                return Err("binary literal elements exceed limit".into());
            }
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(decode_expr(bytes, pos, strings, consts)?);
            }
            Expr::BinaryLiteral(items)
        }
        21 => {
            let cp = consts.ok_or("missing CNST for ConstEntry::I64")?;
            let cid = get_var_u32(bytes, pos)?;
            match cp.get(cid)? {
                ConstEntry::I64(v) => Expr::Integer(*v),
                _ => return Err("CNST type mismatch (expected I64)".into()),
            }
        }
        22 => {
            let cp = consts.ok_or("missing CNST for ConstEntry::U64")?;
            let cid = get_var_u32(bytes, pos)?;
            match cp.get(cid)? {
                ConstEntry::U64(v) => Expr::UnsignedInteger(*v),
                _ => return Err("CNST type mismatch (expected U64)".into()),
            }
        }
        23 => {
            let cp = consts.ok_or("missing CNST for ConstEntry::U128")?;
            let cid = get_var_u32(bytes, pos)?;
            match cp.get(cid)? {
                ConstEntry::U128(v) => Expr::WideInteger(*v),
                _ => return Err("CNST type mismatch (expected U128)".into()),
            }
        }
        24 => {
            let cp = consts.ok_or("missing CNST for ConstEntry::Float")?;
            let cid = get_var_u32(bytes, pos)?;
            match cp.get(cid)? {
                ConstEntry::Float(sid) => Expr::Float(strings.get_owned(*sid)?),
                _ => return Err("CNST type mismatch (expected Float)".into()),
            }
        }
        25 => {
            let cp = consts.ok_or("missing CNST for ConstEntry::Str")?;
            let cid = get_var_u32(bytes, pos)?;
            match cp.get(cid)? {
                ConstEntry::Str(sid) => Expr::String(strings.get_owned(*sid)?),
                _ => return Err("CNST type mismatch (expected Str)".into()),
            }
        }
        26 => {
            let output = match read_u8(bytes, pos)? {
                1 => ComprehensionOutput::List(Box::new(decode_expr(bytes, pos, strings, consts)?)),
                2 => {
                    let key = Box::new(decode_expr(bytes, pos, strings, consts)?);
                    let value = Box::new(decode_expr(bytes, pos, strings, consts)?);
                    ComprehensionOutput::Map { key, value }
                }
                3 => {
                    let n = get_var_u32(bytes, pos)? as usize;
                    let mut elems = Vec::with_capacity(n.min(4096));
                    for _ in 0..n {
                        elems.push(decode_expr(bytes, pos, strings, consts)?);
                    }
                    ComprehensionOutput::Binary(elems)
                }
                other => return Err(format!("invalid ComprehensionOutput tag {other}")),
            };
            let qn = get_var_u32(bytes, pos)? as usize;
            let mut qualifiers = Vec::with_capacity(qn.min(1024));
            for _ in 0..qn {
                let q = match read_u8(bytes, pos)? {
                    1 => Qualifier::Generate {
                        name: strings.get_owned(get_var_u32(bytes, pos)?)?,
                        iterable: decode_expr(bytes, pos, strings, consts)?,
                    },
                    2 => Qualifier::MapGenerate {
                        key: strings.get_owned(get_var_u32(bytes, pos)?)?,
                        value: strings.get_owned(get_var_u32(bytes, pos)?)?,
                        iterable: decode_expr(bytes, pos, strings, consts)?,
                    },
                    3 => Qualifier::BinaryGenerate {
                        name: strings.get_owned(get_var_u32(bytes, pos)?)?,
                        iterable: decode_expr(bytes, pos, strings, consts)?,
                    },
                    4 => Qualifier::Filter(decode_expr(bytes, pos, strings, consts)?),
                    other => return Err(format!("invalid Qualifier tag {other}")),
                };
                qualifiers.push(q);
            }
            Expr::Comprehension { output, qualifiers }
        }
        27 => {
            let base = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let index = Box::new(decode_expr(bytes, pos, strings, consts)?);
            Expr::Index { base, index }
        }
        28 => {
            let base = Box::new(decode_expr(bytes, pos, strings, consts)?);
            let start = if read_bool(bytes, pos)? {
                Some(Box::new(decode_expr(bytes, pos, strings, consts)?))
            } else {
                None
            };
            let end = if read_bool(bytes, pos)? {
                Some(Box::new(decode_expr(bytes, pos, strings, consts)?))
            } else {
                None
            };
            Expr::Slice { base, start, end }
        }
        29 => Expr::Group(Box::new(decode_expr(bytes, pos, strings, consts)?)),
        30 => {
            let body = decode_stmts(bytes, pos, strings, consts)?;
            let of_matcher = if read_bool(bytes, pos)? {
                let scrut = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let matcher = Box::new(decode_expr(bytes, pos, strings, consts)?);
                Some((scrut, matcher))
            } else {
                None
            };
            let catch_matcher = if read_bool(bytes, pos)? {
                let scrut = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let has_trace = read_bool(bytes, pos)?;
                let matcher = Box::new(decode_expr(bytes, pos, strings, consts)?);
                Some((scrut, has_trace, matcher))
            } else {
                None
            };
            let after_body = decode_stmts(bytes, pos, strings, consts)?;
            Expr::Try(Box::new(crate::TryCatchExpr {
                body,
                of_matcher,
                catch_matcher,
                after_body,
            }))
        }
        other => return Err(format!("invalid Expr tag {other}")),
    })
}

// ---------------------------------------------------------------------------
// LINE (Delta-Encoded FunctionSpans) & SIGN Section Codecs
// ---------------------------------------------------------------------------

fn sanitize_span_file(file: &str, deterministic: bool) -> &str {
    if !deterministic {
        return file;
    }
    file.rsplit(['/', '\\']).next().unwrap_or(file)
}

pub fn encode_line_section(
    spans: &HashMap<String, FunctionSpans>,
    deterministic: bool,
    strings: &mut StringTableBuilder,
) -> Vec<u8> {
    let mut keys: Vec<&String> = spans.keys().collect();
    keys.sort_unstable();
    let mut out = Vec::with_capacity(keys.len() * 24 + 4);
    put_var_u32(&mut out, keys.len() as u32);
    for key in keys {
        let fs = &spans[key];
        put_var_u32(&mut out, strings.intern(key));
        put_var_u32(&mut out, strings.intern(sanitize_span_file(&fs.file, deterministic)));
        encode_loc(&fs.decl, 0, &mut out);
        put_var_u32(&mut out, fs.calls.len() as u32);
        let mut prev_line = fs.decl.line;
        for (callee, loc) in &fs.calls {
            put_var_u32(&mut out, strings.intern(callee));
            encode_loc(loc, prev_line, &mut out);
            prev_line = loc.line;
        }
        encode_loc_vec(&fs.statements, fs.decl.line, &mut out);
        encode_loc_vec(&fs.body_statements, fs.decl.line, &mut out);
    }
    out
}

fn encode_loc(loc: &SourceLoc, prev_line: u32, out: &mut Vec<u8>) {
    put_zigzag_i64(out, i64::from(loc.line) - i64::from(prev_line));
    put_var_u32(out, loc.column);
}

fn decode_loc(bytes: &[u8], pos: &mut usize, prev_line: u32) -> Result<SourceLoc, String> {
    let delta = get_zigzag_i64(bytes, pos)?;
    let line_i64 = i64::from(prev_line) + delta;
    let line = u32::try_from(line_i64).map_err(|_| "negative line number in LINE section")?;
    let column = get_var_u32(bytes, pos)?;
    Ok(SourceLoc { line, column, start: 0, end: 0 })
}

fn encode_loc_vec(locs: &[SourceLoc], base_line: u32, out: &mut Vec<u8>) {
    put_var_u32(out, locs.len() as u32);
    let mut prev = base_line;
    for loc in locs {
        encode_loc(loc, prev, out);
        prev = loc.line;
    }
}

fn decode_loc_vec(bytes: &[u8], pos: &mut usize, base_line: u32) -> Result<Vec<SourceLoc>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_DECODE_ITEMS {
        return Err("LINE statement count exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    let mut prev = base_line;
    for _ in 0..n {
        let loc = decode_loc(bytes, pos, prev)?;
        prev = loc.line;
        out.push(loc);
    }
    Ok(out)
}

pub fn decode_line_section(section: &[u8], strings: &StringTableView<'_>) -> Result<HashMap<String, FunctionSpans>, String> {
    let mut pos = 0usize;
    let count = get_var_u32(section, &mut pos)? as usize;
    if count > MAX_DECODE_ITEMS {
        return Err("LINE entry count exceeds limit".into());
    }
    let mut spans = HashMap::with_capacity(count);
    for _ in 0..count {
        let key = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let file = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let decl = decode_loc(section, &mut pos, 0)?;
        let call_count = get_var_u32(section, &mut pos)? as usize;
        if call_count > MAX_DECODE_ITEMS {
            return Err("LINE call count exceeds limit".into());
        }
        let mut calls = Vec::with_capacity(call_count);
        let mut prev_line = decl.line;
        for _ in 0..call_count {
            let callee = strings.get_owned(get_var_u32(section, &mut pos)?)?;
            let loc = decode_loc(section, &mut pos, prev_line)?;
            prev_line = loc.line;
            calls.push((callee, loc));
        }
        let statements = decode_loc_vec(section, &mut pos, decl.line)?;
        let body_statements = decode_loc_vec(section, &mut pos, decl.line)?;
        spans.insert(
            key,
            FunctionSpans { file, decl, calls, statements, body_statements },
        );
    }
    if pos != section.len() {
        return Err("trailing bytes in LINE section".into());
    }
    Ok(spans)
}

fn encode_sign_section(input: &Ccm2EncodeInput<'_>, program: &Program, strings: &mut StringTableBuilder) -> Vec<u8> {
    let mut exports: Vec<(String, u16, bool)> = Vec::new();
    let mut actors: Vec<(String, u32, Vec<String>)> = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) if f.public && !f.name.starts_with("__cel_") && !crate::call_lowering::is_default_helper(&f.name) => {
                let base = crate::call_lowering::base_name(&f.name).to_owned();
                exports.push((base, f.params.len() as u16, f.is_async));
            }
            Item::Actor(a) => {
                let handlers = a.handlers.iter().map(|h| h.name.clone()).collect();
                actors.push((a.name.clone(), a.state_version.unwrap_or(1), handlers));
            }
            _ => {}
        }
    }
    exports.sort_unstable();
    exports.dedup();

    let mut type_exports: Vec<(String, u16, bool, bool)> = Vec::new();
    for td in &program.types {
        match td {
            TypeDecl::Struct(s) if s.public => {
                type_exports.push((s.name.clone(), s.type_params.len() as u16, false, false));
            }
            TypeDecl::Enum(e) if e.public => {
                type_exports.push((e.name.clone(), e.type_params.len() as u16, false, false));
            }
            _ => {}
        }
    }
    for tr in &program.traits {
        type_exports.push((tr.name.clone(), 0, true, false));
    }
    for a in &actors {
        type_exports.push((a.0.clone(), 0, false, true));
    }

    let mut out = Vec::new();
    put_var_u32(&mut out, exports.len() as u32);
    for (name, arity, is_async) in &exports {
        put_var_u32(&mut out, strings.intern(name));
        put_var_u32(&mut out, u32::from(*arity));
        out.push(u8::from(*is_async));
    }
    put_var_u32(&mut out, type_exports.len() as u32);
    for (name, arity, is_trait, is_actor) in &type_exports {
        put_var_u32(&mut out, strings.intern(name));
        put_var_u32(&mut out, u32::from(*arity));
        out.push(u8::from(*is_trait) | (u8::from(*is_actor) << 1));
    }
    put_var_u32(&mut out, actors.len() as u32);
    for (name, vsn, handlers) in &actors {
        put_var_u32(&mut out, strings.intern(name));
        put_var_u32(&mut out, *vsn);
        encode_str_vec(handlers, strings, &mut out);
    }
    encode_str_vec(&program.imports, strings, &mut out);
    encode_str_vec(input.referenced_modules, strings, &mut out);
    encode_str_vec(input.macro_refs, strings, &mut out);
    put_var_u32(&mut out, strings.intern(input.artifact_info_json));
    input.exported_macros.encode_exported_binary(&mut out);
    out
}

fn decode_sign_section(section: &[u8], strings: &StringTableView<'_>) -> Result<SignSummary, String> {
    let mut pos = 0usize;
    let exp_n = get_var_u32(section, &mut pos)? as usize;
    if exp_n > MAX_DECODE_ITEMS {
        return Err("SIGN exports exceed limit".into());
    }
    let mut exports = Vec::with_capacity(exp_n);
    for _ in 0..exp_n {
        let name = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let arity = u16::try_from(get_var_u32(section, &mut pos)?).map_err(|_| "arity overflow")?;
        let is_async = read_bool(section, &mut pos)?;
        exports.push((name, arity, is_async));
    }
    let texp_n = get_var_u32(section, &mut pos)? as usize;
    if texp_n > MAX_DECODE_ITEMS {
        return Err("SIGN type_exports exceed limit".into());
    }
    let mut type_exports = Vec::with_capacity(texp_n);
    for _ in 0..texp_n {
        let name = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let arity = u16::try_from(get_var_u32(section, &mut pos)?).map_err(|_| "arity overflow")?;
        let bits = read_u8(section, &mut pos)?;
        type_exports.push((name, arity, (bits & 1) != 0, (bits & 2) != 0));
    }
    let act_n = get_var_u32(section, &mut pos)? as usize;
    let mut actors = Vec::with_capacity(act_n.min(4096));
    for _ in 0..act_n {
        let name = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let vsn = get_var_u32(section, &mut pos)?;
        let handlers = decode_str_vec(section, &mut pos, strings)?;
        actors.push((name, vsn, handlers));
    }
    let imports = decode_str_vec(section, &mut pos, strings)?;
    let referenced_modules = decode_str_vec(section, &mut pos, strings)?;
    let macro_refs = decode_str_vec(section, &mut pos, strings)?;
    let artifact_info_json = strings.get_owned(get_var_u32(section, &mut pos)?)?;
    let exported_macros = MacroDefinitions::decode_exported_binary(section, &mut pos)?;
    if pos != section.len() {
        return Err("trailing bytes in SIGN section".into());
    }
    Ok(SignSummary {
        exports,
        type_exports,
        actors,
        imports,
        referenced_modules,
        macro_refs,
        artifact_info_json,
        exported_macros,
    })
}

fn encode_locl_section(program: &Program, strings: &mut StringTableBuilder) -> Vec<u8> {
    let mut entries: Vec<(u32, Vec<u32>)> = Vec::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            let mut locals = Vec::new();
            let mut seen = HashSet::new();
            for p in &f.params {
                if seen.insert(p.name.clone()) {
                    locals.push(p.name.clone());
                }
            }
            collect_function_locals(&f.body, &mut locals, &mut seen);
            let fn_id = strings.intern(&f.name);
            let slot_ids = locals.iter().map(|s| strings.intern(s)).collect();
            entries.push((fn_id, slot_ids));
        }
    }
    let mut out = Vec::new();
    put_var_u32(&mut out, entries.len() as u32);
    for (fn_id, slots) in entries {
        put_var_u32(&mut out, fn_id);
        put_var_u32(&mut out, slots.len() as u32);
        for s in slots {
            put_var_u32(&mut out, s);
        }
    }
    out
}

fn decode_locl_section(section: &[u8], strings: &StringTableView<'_>) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut pos = 0usize;
    let count = get_var_u32(section, &mut pos)? as usize;
    if count > MAX_DECODE_ITEMS {
        return Err("LOCL entry count exceeds limit".into());
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let fn_name = strings.get_owned(get_var_u32(section, &mut pos)?)?;
        let slot_n = get_var_u32(section, &mut pos)? as usize;
        if slot_n > 65536 {
            return Err("LOCL slot count exceeds limit".into());
        }
        let mut slots = Vec::with_capacity(slot_n);
        for _ in 0..slot_n {
            slots.push(strings.get_owned(get_var_u32(section, &mut pos)?)?);
        }
        out.push((fn_name, slots));
    }
    if pos != section.len() {
        return Err("trailing bytes in LOCL section".into());
    }
    Ok(out)
}


pub const CLNK_MAGIC: &[u8; 4] = b"CLNK";

/// Serialize an already-linked `Program` (such as an async/Actor or multi-entry
/// linked program) into a compact `CLNK` binary image for `CPL2`/`CPS2` `EXEC`
/// fast-path loading (zero lexing, zero parsing, zero module re-linking at startup).
pub fn encode_linked_program_blob(
    program: &Program,
    include_line_table: bool,
    deterministic: bool,
) -> Vec<u8> {
    let mut strings = StringTableBuilder::new();
    let mut const_pool = ConstPoolBuilder::default();
    let mut tmir_bytes = Vec::new();
    {
        let mut cp_opt: Option<&mut ConstPoolBuilder> = Some(&mut const_pool);
        encode_program_ir(program, &mut strings, &mut cp_opt, &mut tmir_bytes);
    }
    let line_bytes = if include_line_table && !program.spans.is_empty() {
        encode_line_section(&program.spans, deterministic, &mut strings)
    } else {
        Vec::new()
    };
    let cnst_bytes = const_pool.finish();
    let strt_bytes = strings.finish();

    let mut out = Vec::with_capacity(
        24 + strt_bytes.len() + cnst_bytes.len() + tmir_bytes.len() + line_bytes.len(),
    );
    out.extend_from_slice(CLNK_MAGIC);
    out.extend_from_slice(&COMPILER_ABI.to_le_bytes());
    put_var_u32(&mut out, strt_bytes.len() as u32);
    put_var_u32(&mut out, cnst_bytes.len() as u32);
    put_var_u32(&mut out, tmir_bytes.len() as u32);
    put_var_u32(&mut out, line_bytes.len() as u32);
    out.extend_from_slice(&strt_bytes);
    out.extend_from_slice(&cnst_bytes);
    out.extend_from_slice(&tmir_bytes);
    out.extend_from_slice(&line_bytes);
    out
}

/// Deserialize a `CLNK` pre-linked binary `Program` blob in O(N) single pass.
pub fn decode_linked_program_blob(raw: &[u8]) -> Result<Program, String> {
    if raw.len() < 12 || &raw[..4] != CLNK_MAGIC {
        return Err("invalid CLNK pre-linked program header".into());
    }
    let abi = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if abi != COMPILER_ABI {
        return Err(format!(
            "incompatible CLNK compiler ABI 0x{abi:08x} (expected 0x{COMPILER_ABI:08x})"
        ));
    }
    let mut pos = 8usize;
    let strt_len = get_var_u32(raw, &mut pos)? as usize;
    let cnst_len = get_var_u32(raw, &mut pos)? as usize;
    let tmir_len = get_var_u32(raw, &mut pos)? as usize;
    let line_len = get_var_u32(raw, &mut pos)? as usize;

    let cnst_off = pos.checked_add(strt_len).ok_or("CLNK offset overflow")?;
    let tmir_off = cnst_off.checked_add(cnst_len).ok_or("CLNK offset overflow")?;
    let line_off = tmir_off.checked_add(tmir_len).ok_or("CLNK offset overflow")?;
    let end_off = line_off.checked_add(line_len).ok_or("CLNK offset overflow")?;
    if end_off != raw.len() {
        return Err("CLNK section size mismatch".into());
    }

    let strings = StringTableView::decode(&raw[pos..cnst_off])?;
    let consts = ConstPoolView::decode(&raw[cnst_off..tmir_off])?;
    let mut tmir_pos = 0usize;
    let tmir_slice = &raw[tmir_off..line_off];
    let mut program = decode_program_ir(tmir_slice, &mut tmir_pos, &strings, Some(&consts))?;
    if tmir_pos != tmir_slice.len() {
        return Err("trailing bytes in CLNK TMIR".into());
    }
    if line_len > 0 {
        program.spans = decode_line_section(&raw[line_off..end_off], &strings)?;
    }
    Ok(program)
}

// ---------------------------------------------------------------------------
// Top-Level CCM2 Container Assemble, Decode, Summary Peek & Auto-Strip SRCT
// ---------------------------------------------------------------------------

pub fn is_ccm2_bytes(raw: &[u8]) -> bool {
    raw.len() >= HEADER_BYTES + DIGEST_BYTES && &raw[..4] == CCM2_MAGIC
}

pub fn encode_ccm2(input: &Ccm2EncodeInput<'_>) -> (Vec<u8>, SymbolMap) {
    let (prepared_prog, sym_map) = if input.strip_private_symbols {
        anonymize_private_symbols(input.program, input.module_name)
    } else {
        (input.program.clone(), SymbolMap::default())
    };
    let bytes = encode_ccm2_prepared(input, &prepared_prog);
    (bytes, sym_map)
}

/// Encode an already-prepared (and optionally pre-anonymized) `Program` into `CCM2`.
pub fn encode_ccm2_prepared(input: &Ccm2EncodeInput<'_>, prepared_prog_ref: &Program) -> Vec<u8> {
    let prepared_prog = prepared_prog_ref;

    let mut strings = StringTableBuilder::new();
    let mut const_pool = ConstPoolBuilder::default();
    let module_name_id = strings.intern(input.module_name);

    let sign_bytes = encode_sign_section(input, prepared_prog, &mut strings);
    let mut tmir_bytes = Vec::new();
    {
        let mut cp_opt: Option<&mut ConstPoolBuilder> = Some(&mut const_pool);
        encode_program_ir(prepared_prog, &mut strings, &mut cp_opt, &mut tmir_bytes);
    }
    let line_bytes = if input.include_line_table {
        Some(encode_line_section(&prepared_prog.spans, input.deterministic, &mut strings))
    } else {
        None
    };
    let locl_bytes = if input.include_debug_locals {
        Some(encode_locl_section(prepared_prog, &mut strings))
    } else {
        None
    };
    let srct_bytes = input.embedded_source.as_ref().map(|(orig_len, compressed)| {
        let mut b = Vec::with_capacity(4 + compressed.len());
        b.extend_from_slice(&orig_len.to_le_bytes());
        b.extend_from_slice(compressed);
        b
    });

    let cnst_bytes = const_pool.finish();
    let strt_bytes = strings.finish();

    let mut flags = 0u32;
    if line_bytes.is_some() {
        flags |= FLAG_HAS_LINE_TABLE;
    }
    if locl_bytes.is_some() {
        flags |= FLAG_HAS_DEBUG_LOCALS;
    }
    if srct_bytes.is_some() {
        flags |= FLAG_HAS_EMBEDDED_SOURCE;
    }
    if input.deterministic {
        flags |= FLAG_DETERMINISTIC;
    }
    if prepared_prog.items.iter().any(|i| matches!(i, Item::Actor(_))) {
        flags |= FLAG_HAS_ACTORS;
    }
    if input.strip_private_symbols {
        flags |= FLAG_PRIVATE_SYMBOLS_STRIPPED;
    }

    let mut sections: Vec<([u8; 4], Vec<u8>)> = vec![
        (TAG_STRT, strt_bytes),
        (TAG_SIGN, sign_bytes),
        (TAG_CNST, cnst_bytes),
        (TAG_TMIR, tmir_bytes),
    ];
    if let Some(b) = line_bytes {
        sections.push((TAG_LINE, b));
    }
    if let Some(b) = locl_bytes {
        sections.push((TAG_LOCL, b));
    }
    if let Some(b) = srct_bytes {
        sections.push((TAG_SRCT, b));
    }

    assemble_ccm2_container(flags, module_name_id, input.source_digest64, &sections)
}

fn assemble_ccm2_container(
    flags: u32,
    module_name_id: u32,
    source_digest64: u64,
    sections: &[([u8; 4], Vec<u8>)],
) -> Vec<u8> {
    let dir_bytes = sections.len() * SECTION_ENTRY_BYTES;
    let payload_bytes: usize = sections.iter().map(|(_, b)| b.len()).sum();
    let mut out = Vec::with_capacity(HEADER_BYTES + dir_bytes + payload_bytes + DIGEST_BYTES);

    out.extend_from_slice(CCM2_MAGIC);
    out.extend_from_slice(&FORMAT_MAJOR.to_le_bytes());
    out.extend_from_slice(&FORMAT_MINOR.to_le_bytes());
    out.extend_from_slice(&COMPILER_ABI.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    out.extend_from_slice(&module_name_id.to_le_bytes());
    out.extend_from_slice(&source_digest64.to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_BYTES);

    let mut offset = (HEADER_BYTES + dir_bytes) as u32;
    for (tag, data) in sections {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        offset = offset.checked_add(data.len() as u32).expect("CCM2 size fits u32");
    }
    for (_, data) in sections {
        out.extend_from_slice(data);
    }
    let digest = sha256(&out);
    out.extend_from_slice(&digest);
    out
}

#[derive(Clone, Copy)]
struct RawSection<'a> {
    tag: [u8; 4],
    data: &'a [u8],
}

#[allow(clippy::type_complexity)]
fn parse_ccm2_envelope(raw: &[u8]) -> Result<(u16, u16, u32, u32, u32, u64, Vec<RawSection<'_>>), String> {
    if raw.len() < HEADER_BYTES + DIGEST_BYTES || &raw[..4] != CCM2_MAGIC {
        return Err("invalid CCM2 magic header".into());
    }
    let (body, stored_digest) = raw.split_at(raw.len() - DIGEST_BYTES);
    if sha256(body) != stored_digest {
        return Err(".ccm SHA-256 integrity checksum mismatch".into());
    }
    let mut pos = 4usize;
    let major = get_u16_le(body, &mut pos)?;
    let minor = get_u16_le(body, &mut pos)?;
    if major != FORMAT_MAJOR {
        return Err(format!("unsupported .ccm version {major}.{minor}"));
    }
    let abi = get_u32_le(body, &mut pos)?;
    if abi != COMPILER_ABI {
        return Err(format!("incompatible .ccm compiler ABI 0x{abi:08x} (expected 0x{COMPILER_ABI:08x})"));
    }
    let flags = get_u32_le(body, &mut pos)?;
    let section_count = get_u32_le(body, &mut pos)? as usize;
    let module_name_id = get_u32_le(body, &mut pos)?;
    let source_digest64 = get_u64_le(body, &mut pos)?;
    if section_count == 0 || section_count > 32 {
        return Err(format!("invalid CCM2 section count {section_count}"));
    }
    let table_end = HEADER_BYTES
        .checked_add(section_count * SECTION_ENTRY_BYTES)
        .ok_or("CCM2 section table overflow")?;
    if table_end > body.len() {
        return Err("truncated CCM2 section directory".into());
    }
    let mut sections = Vec::with_capacity(section_count);
    for i in 0..section_count {
        let mut epos = HEADER_BYTES + i * SECTION_ENTRY_BYTES;
        let tag: [u8; 4] = body[epos..epos + 4].try_into().unwrap();
        epos += 4;
        let _sec_flags = get_u32_le(body, &mut epos)?;
        let off = get_u32_le(body, &mut epos)? as usize;
        let len = get_u32_le(body, &mut epos)? as usize;
        let end = off.checked_add(len).ok_or("CCM2 section range overflow")?;
        if off < table_end || end > body.len() {
            return Err("CCM2 section out of bounds".into());
        }
        sections.push(RawSection { tag, data: &body[off..end] });
    }
    Ok((major, minor, abi, flags, module_name_id, source_digest64, sections))
}

/// Fast O(1) header + `SIGN` summary reader (skips `TMIR` decoding completely!).
pub fn peek_ccm2_summary(raw: &[u8], expected_module: Option<&str>) -> Result<(Ccm2Header, SignSummary), String> {
    let (major, minor, abi, flags, module_name_id, source_digest64, sections) = parse_ccm2_envelope(raw)?;
    let strt = sections
        .iter()
        .find(|s| s.tag == TAG_STRT)
        .ok_or("missing STRT section in CCM2")?;
    let sign = sections
        .iter()
        .find(|s| s.tag == TAG_SIGN)
        .ok_or("missing SIGN section in CCM2")?;
    let strings = StringTableView::decode(strt.data)?;
    let module_name = strings.get_owned(module_name_id)?;
    if let Some(exp) = expected_module {
        if module_name != exp {
            return Err(format!(".ccm module name mismatch: expected {exp}, found {module_name}"));
        }
    }
    let sign_summary = decode_sign_section(sign.data, &strings)?;
    let header = Ccm2Header {
        format_major: major,
        format_minor: minor,
        compiler_abi: abi,
        flags,
        section_count: sections.len() as u32,
        module_name,
        source_digest64,
    };
    Ok((header, sign_summary))
}

/// Full `CCM2` binary module decoder (zero lexing, zero parsing).
pub fn decode_ccm2(raw: &[u8], expected_module: Option<&str>) -> Result<DecodedCcm2, String> {
    let (major, minor, abi, flags, module_name_id, source_digest64, sections) = parse_ccm2_envelope(raw)?;
    let strt = sections
        .iter()
        .find(|s| s.tag == TAG_STRT)
        .ok_or("missing STRT section in CCM2")?;
    let sign = sections
        .iter()
        .find(|s| s.tag == TAG_SIGN)
        .ok_or("missing SIGN section in CCM2")?;
    let tmir = sections
        .iter()
        .find(|s| s.tag == TAG_TMIR)
        .ok_or("missing TMIR section in CCM2")?;

    let strings = StringTableView::decode(strt.data)?;
    let module_name = strings.get_owned(module_name_id)?;
    if let Some(exp) = expected_module {
        if module_name != exp {
            return Err(format!(".ccm module name mismatch: expected {exp}, found {module_name}"));
        }
    }

    let consts = match sections.iter().find(|s| s.tag == TAG_CNST) {
        Some(sec) => Some(ConstPoolView::decode(sec.data)?),
        None => None,
    };
    let sign_summary = decode_sign_section(sign.data, &strings)?;
    let mut tmir_pos = 0usize;
    let mut program = decode_program_ir(tmir.data, &mut tmir_pos, &strings, consts.as_ref())?;
    if tmir_pos != tmir.data.len() {
        return Err("trailing bytes in TMIR section".into());
    }
    if let Some(line_sec) = sections.iter().find(|s| s.tag == TAG_LINE) {
        program.spans = decode_line_section(line_sec.data, &strings)?;
    }
    let debug_locals = match sections.iter().find(|s| s.tag == TAG_LOCL) {
        Some(locl_sec) => decode_locl_section(locl_sec.data, &strings)?,
        None => Vec::new(),
    };
    let compressed_source = match sections.iter().find(|s| s.tag == TAG_SRCT) {
        Some(srct_sec) => {
            if srct_sec.data.len() < 4 {
                return Err("truncated SRCT section".into());
            }
            let orig_len = u32::from_le_bytes(srct_sec.data[..4].try_into().unwrap());
            Some((orig_len, srct_sec.data[4..].to_vec()))
        }
        None => None,
    };

    Ok(DecodedCcm2 {
        header: Ccm2Header {
            format_major: major,
            format_minor: minor,
            compiler_abi: abi,
            flags,
            section_count: sections.len() as u32,
            module_name,
            source_digest64,
        },
        sign: sign_summary,
        program,
        debug_locals,
        compressed_source,
    })
}

/// Lossless delivery auto-strip guard: strips `SRCT` embedded source section
/// without re-encoding `TMIR` and recomputes the trailing SHA-256 digest.
/// If no `SRCT` section is present, returns `Cow::Borrowed(raw)` in O(1) zero-copy!
pub fn strip_srct_section(raw: &[u8]) -> Result<Cow<'_, [u8]>, String> {
    let (_major, _minor, _abi, flags, module_name_id, source_digest64, sections) = parse_ccm2_envelope(raw)?;
    if (flags & FLAG_HAS_EMBEDDED_SOURCE) == 0 && !sections.iter().any(|s| s.tag == TAG_SRCT) {
        return Ok(Cow::Borrowed(raw));
    }
    let kept: Vec<([u8; 4], Vec<u8>)> = sections
        .into_iter()
        .filter(|s| s.tag != TAG_SRCT)
        .map(|s| (s.tag, s.data.to_vec()))
        .collect();
    let new_flags = flags & !FLAG_HAS_EMBEDDED_SOURCE;
    Ok(Cow::Owned(assemble_ccm2_container(
        new_flags,
        module_name_id,
        source_digest64,
        &kept,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn sha256_matches_fips_test_vectors() {
        let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn ccm2_roundtrip_private_symbol_erasure_and_srct_autostrip() {
        let src = r#"
module demo_order.
export [compute/1, ?DOUBLE/1].
-define(DOUBLE(X), ((X) * 2)).

struct SecretInternalRule {
    factor: i64,
    bias: i64,
}

secret_calc(rule: SecretInternalRule, x: i64): i64 ->
    ?DOUBLE(x) * rule.factor + rule.bias.

compute(x: i64): i64 ->
    r = SecretInternalRule { factor: 3, bias: 7 },
    secret_calc(r, x).
"#;
        let (prog, macros) =
            crate::parse_module_file_with_macros(src, Path::new("/build/host/src/demo_order.cer"), &Default::default())
                .expect("parse demo_order");
        let (ccm_bytes, sym_map) = encode_ccm2(&Ccm2EncodeInput {
            module_name: "demo_order",
            program: &prog,
            exported_macros: &macros,
            macro_refs: &[],
            referenced_modules: &[],
            artifact_info_json: "{\"format\":\"ccm2\"}",
            source_digest64: fnv1a64(src.as_bytes()),
            deterministic: true,
            include_line_table: true,
            include_debug_locals: false,
            strip_private_symbols: true,
            embedded_source: Some((src.len() as u32, b"fake-compressed-src".to_vec())),
        });

        // 1. Private names must be erased from the raw CCM2 binary!
        let raw_ascii = String::from_utf8_lossy(&ccm_bytes);
        assert!(!raw_ascii.contains("secret_calc"), "private fn leaked in CCM2: {raw_ascii}");
        assert!(!raw_ascii.contains("SecretInternalRule"), "private struct leaked in CCM2: {raw_ascii}");
        assert!(!raw_ascii.contains("/build/host"), "host build path leaked in deterministic CCM2");
        assert_eq!(sym_map.functions.values().collect::<Vec<_>>(), vec![&"secret_calc".to_owned()]);
        assert_eq!(sym_map.types.values().collect::<Vec<_>>(), vec![&"SecretInternalRule".to_owned()]);

        // 2. Decode verifies SHA-256, exported macros, exports, and anonymized AST.
        let decoded = decode_ccm2(&ccm_bytes, Some("demo_order")).expect("decode ccm2");
        assert_eq!(decoded.sign.exports, vec![("compute".to_owned(), 1, false)]);
        assert!(decoded.sign.exported_macros.is_exported("DOUBLE", Some(1)));
        assert!(decoded.compressed_source.is_some());

        // 3. Delivery auto-strip removes SRCT in O(1) slice copy and updates SHA-256.
        let stripped = strip_srct_section(&ccm_bytes).expect("strip srct");
        assert!(stripped.len() < ccm_bytes.len());
        let decoded2 = decode_ccm2(&stripped, Some("demo_order")).expect("decode stripped ccm2");
        assert!(decoded2.compressed_source.is_none());
        assert_eq!(decoded2.program, decoded.program);
    }
}
