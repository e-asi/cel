//! Sound block-local type inference for:
//! 1. Untyped non-negative integer local bindings (`i = 0, while i < v.len() ...`
//!    and desugared `for i in 0..v.len()` / `for i in v.len()..10`), aligning the
//!    binding with its single unambiguous fixed-width integer constraint with
//!    zero runtime cast instructions.
//! 2. Unannotated `[e1, ...]` and `[]` local bindings that hold non-Copy elements
//!    (e.g. `names = ["alice", "bob"]`) or are mutated/used as `Vec<T>` in scope
//!    (e.g. `xs = [1, 2, 3], xs.push(4)` or `xs = [], xs.push(1)`), while keeping
//!    explicit `: [T; N]`, `[val; N]` Copy arrays, and unmutated Copy `[1, 2, 3]`
//!    literals on the zero-heap stack `[T; N]` representation.

use std::collections::{HashMap, HashSet};

use crate::{
    ComprehensionOutput, Expr, Function, Item, MatchArm, Parameter, Pattern, Program, Qualifier,
    Statement, TUPLE_TYPE, Type, TypeDecl, list_patterns, narrow::{self, NarrowInt}, tuple_field,
    unconditional_block, value_builtins, wide,
};

fn plain(name: &str) -> Type {
    Type {
        name: name.to_owned(),
        arguments: Vec::new(),
    }
}

fn is_fixed_int_name(name: &str) -> bool {
    matches!(
        name,
        "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "i128" | "u128"
    )
}

fn is_fixed_int_type(ty: &Type) -> Option<&str> {
    (ty.arguments.is_empty() && is_fixed_int_name(&ty.name)).then_some(ty.name.as_str())
}

fn fits_in_int_type(value: i128, target: &str) -> bool {
    match target {
        "i64" => i64::try_from(value).is_ok(),
        "u64" => u64::try_from(value).is_ok(),
        "i128" => true,
        "u128" => value >= 0,
        other => NarrowInt::from_name(other).is_some_and(|kind| kind.contains(value)),
    }
}

fn unwrap_groups(mut expr: &Expr) -> &Expr {
    while let Expr::Group(inner) = expr {
        expr = inner;
    }
    expr
}

/// Returns `Some(n)` iff `expr` is an UNTYPED non-negative integer literal (`n >= 0`),
/// excluding suffixed literals like `0i64` / `0u64` (`Expr::Unary { operator: "lit:*", .. }`).
fn untyped_nonneg_int(expr: &Expr) -> Option<i64> {
    match unwrap_groups(expr) {
        Expr::Integer(n) if *n >= 0 => Some(*n),
        _ => None,
    }
}

fn untyped_signed_int(expr: &Expr) -> Option<i128> {
    match unwrap_groups(expr) {
        Expr::Integer(n) => Some(i128::from(*n)),
        Expr::Unary { operator, operand } if operator == "-" => {
            match unwrap_groups(operand) {
                Expr::Integer(n) => i128::from(*n).checked_neg(),
                Expr::UnsignedInteger(n) => i128::from(*n).checked_neg(),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_var(expr: &Expr, target: &str) -> bool {
    matches!(unwrap_groups(expr), Expr::Variable(name) if name == target)
}

fn is_concrete_type(ty: &Type, type_params: &HashSet<String>) -> bool {
    if type_params.contains(&ty.name) || ty.name.contains("::") {
        return false;
    }
    ty.arguments
        .iter()
        .enumerate()
        .all(|(i, arg)| (ty.name == "Array" && i == 1) || is_concrete_type(arg, type_params))
}

fn vec_element_type(ty: &Type) -> Option<&Type> {
    (ty.name == "Vec" && ty.arguments.len() == 1).then(|| &ty.arguments[0])
}

fn sequence_element_type(ty: &Type) -> Option<Type> {
    match ty.name.as_str() {
        "Vec" | "Slice" if ty.arguments.len() == 1 => Some(ty.arguments[0].clone()),
        "Array" if !ty.arguments.is_empty() => Some(ty.arguments[0].clone()),
        "Binary" if ty.arguments.is_empty() => Some(plain("u64")),
        _ => None,
    }
}

fn is_vec_only_method(method: &str) -> bool {
    matches!(
        method,
        "push"
            | "pop"
            | "insert"
            | "remove"
            | "reserve"
            | "clear"
            | "extend"
            | "truncate"
            | "reverse"
            | "swap"
            | "capacity"
            | "is_empty"
            | "clone"
    )
}

fn is_vec_builtin_fn(name: &str) -> bool {
    matches!(
        name,
        "vec_push"
            | "vec_pop"
            | "vec_insert"
            | "vec_remove"
            | "vec_reserve"
            | "vec_clear"
            | "vec_extend"
            | "vec_truncate"
            | "vec_reverse"
            | "vec_swap"
            | "vec_capacity"
            | "vec_is_empty"
            | "vec_clone"
    )
}

fn is_index_arg_builtin(name: &str, arg_idx: usize) -> bool {
    matches!(
        (name, arg_idx),
        ("vec_insert", 1)
            | ("vec_remove", 1)
            | ("vec_reserve", 1)
            | ("vec_truncate", 1)
            | ("vec_swap", 1 | 2)
            | ("vec_with_capacity", 0)
            | ("str_slice", 1 | 2)
            | ("str_insert", 1)
            | ("str_remove_range", 1 | 2)
            | ("str_replace_range", 1 | 2)
            | ("str_truncate", 1)
            | ("binary_slice", 1 | 2)
            | ("binary_push", 1)
    )
}

type FnSigEntry = (Vec<Type>, Option<Type>, HashSet<String>);

struct Env {
    functions: HashMap<String, FnSigEntry>,
    structs: HashMap<String, Vec<Parameter>>,
    enums: HashMap<String, Vec<(String, Option<Type>)>>,
}

impl Env {
    fn from_program(program: &Program) -> Self {
        let mut functions = HashMap::new();
        for name in value_builtins::NAMES {
            if let Some((params, ret)) = value_builtins::signature(name) {
                functions.insert((*name).to_owned(), (params, Some(ret), HashSet::new()));
            }
        }
        for item in &program.items {
            if let Item::Function(f) = item {
                let tparams: HashSet<String> = f.type_params.iter().cloned().collect();
                functions.insert(
                    f.name.clone(),
                    (
                        f.params.iter().map(|p| p.ty.clone()).collect(),
                        f.output.clone(),
                        tparams,
                    ),
                );
            }
        }
        let mut structs = HashMap::new();
        let mut enums = HashMap::new();
        for decl in &program.types {
            match decl {
                TypeDecl::Struct(s) if s.type_params.is_empty() => {
                    structs.insert(s.name.clone(), s.fields.clone());
                }
                TypeDecl::Enum(e) if e.type_params.is_empty() => {
                    enums.insert(
                        e.name.clone(),
                        e.variants
                            .iter()
                            .map(|v| (v.name.clone(), v.payload.clone()))
                            .collect(),
                    );
                }
                _ => {}
            }
        }
        Self {
            functions,
            structs,
            enums,
        }
    }

    fn is_copy_type(&self, ty: &Type, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        match ty.name.as_str() {
            "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "i128" | "u128"
            | "f32" | "f64" | "bool" | "char" | "atom" => ty.arguments.is_empty(),
            "String" | "string" | "Text" | "Binary" | "Json" | "Vec" | "Map" | "List"
            | "__cel_list" | "Heap" | "Owned" | "Shared" | "Slice" => false,
            "Array" => {
                ty.arguments.len() == 2
                    && ty.arguments[1]
                        .name
                        .parse::<usize>()
                        .is_ok_and(|len| len > 0)
                    && self.is_copy_type(&ty.arguments[0], depth + 1)
            }
            "Option" => {
                ty.arguments.len() == 1 && self.is_copy_type(&ty.arguments[0], depth + 1)
            }
            "Result" => {
                ty.arguments.len() == 2
                    && self.is_copy_type(&ty.arguments[0], depth + 1)
                    && self.is_copy_type(&ty.arguments[1], depth + 1)
            }
            name if name == TUPLE_TYPE => ty
                .arguments
                .iter()
                .all(|arg| self.is_copy_type(arg, depth + 1)),
            other => {
                if !ty.arguments.is_empty() {
                    return false;
                }
                if let Some(fields) = self.structs.get(other) {
                    return !fields.is_empty()
                        && fields
                            .iter()
                            .all(|f| self.is_copy_type(&f.ty, depth + 1));
                }
                if let Some(variants) = self.enums.get(other) {
                    return variants.iter().all(|(_, payload)| {
                        payload
                            .as_ref()
                            .is_none_or(|p| self.is_copy_type(p, depth + 1))
                    });
                }
                false
            }
        }
    }

    fn infer_expr(&self, expr: &Expr, locals: &HashMap<String, Type>) -> Option<Type> {
        match expr {
            Expr::Group(inner) => self.infer_expr(inner, locals),
            Expr::Typed { ty, .. } => Some(ty.clone()),
            Expr::Integer(_) => Some(plain("i64")),
            Expr::UnsignedInteger(_) => Some(plain("u64")),
            Expr::WideInteger(_) => Some(plain("u128")),
            Expr::Float(_) => Some(plain("f64")),
            Expr::Boolean(_) => Some(plain("bool")),
            Expr::Char(_) => Some(plain("char")),
            Expr::Atom(_) => Some(plain("atom")),
            Expr::String(_) => Some(plain("String")),
            Expr::BinaryLiteral(_) => Some(plain("Binary")),
            Expr::Variable(name) => {
                if let Some(ty) = locals.get(name) {
                    return Some(ty.clone());
                }
                if let Some((owner, variant)) = name.rsplit_once("::") {
                    if self
                        .enums
                        .get(owner)
                        .is_some_and(|vs| vs.iter().any(|(v, p)| v == variant && p.is_none()))
                    {
                        return Some(plain(owner));
                    }
                }
                None
            }
            Expr::Unary { operator, operand } => {
                if let Some(target) = narrow::typed_int_literal_target(operator) {
                    return Some(plain(target));
                }
                if let Some(target) = narrow::checked_cast_target(operator) {
                    return Some(Type {
                        name: "Option".into(),
                        arguments: vec![plain(target)],
                    });
                }
                if list_patterns::pack_word_endian(operator).is_some() {
                    return Some(plain("Binary"));
                }
                if list_patterns::is_to_u64_bits(operator) {
                    return Some(plain("u64"));
                }
                match operator.as_str() {
                    "!" => Some(plain("bool")),
                    "-" => wide::inferred_kind(expr)
                        .map(|k| plain(k.name()))
                        .or_else(|| self.infer_expr(operand, locals)),
                    "bnot" | "await" => self.infer_expr(operand, locals),
                    "try" => {
                        let inner = self.infer_expr(operand, locals)?;
                        matches!(inner.name.as_str(), "Option" | "Result")
                            .then(|| inner.arguments.first().cloned())
                            .flatten()
                    }
                    _ => None,
                }
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => match operator.as_str() {
                "==" | "!=" | "=:=" | "=/=" | "<" | "<=" | ">" | ">=" | "&&" | "||" => {
                    Some(plain("bool"))
                }
                "=" | "+=" | "-=" | "*=" | "/=" | "%=" => self.infer_expr(left, locals),
                "+" | "-" | "*" | "/" | "%" | "band" | "bor" | "bxor" | "bsl" | "bsr" => {
                    let l_untyped = untyped_signed_int(left).is_some();
                    let r_untyped = untyped_signed_int(right).is_some();
                    match (l_untyped, r_untyped) {
                        (true, true) => Some(plain("i64")),
                        (true, false) => self.infer_expr(right, locals),
                        (false, true) => self.infer_expr(left, locals),
                        (false, false) => self
                            .infer_expr(left, locals)
                            .or_else(|| self.infer_expr(right, locals)),
                    }
                }
                _ => None,
            },
            Expr::Array(values) => {
                let first = values.first()?;
                let elem = values
                    .iter()
                    .find(|v| untyped_nonneg_int(v).is_none())
                    .and_then(|v| self.infer_expr(v, locals))
                    .or_else(|| self.infer_expr(first, locals))?;
                if self.is_copy_type(&elem, 0) {
                    Some(Type {
                        name: "Array".into(),
                        arguments: vec![elem, plain(&values.len().to_string())],
                    })
                } else {
                    Some(Type {
                        name: "Vec".into(),
                        arguments: vec![elem],
                    })
                }
            }
            Expr::MapLiteral(entries) => {
                let (k, v) = entries.first()?;
                Some(Type {
                    name: "Map".into(),
                    arguments: vec![
                        self.infer_expr(k, locals)?,
                        self.infer_expr(v, locals)?,
                    ],
                })
            }
            Expr::Comprehension { output, qualifiers } => {
                let mut scope = locals.clone();
                for q in qualifiers {
                    match q {
                        Qualifier::Generate { name, iterable } => {
                            let elem = sequence_element_type(&self.infer_expr(iterable, &scope)?)?;
                            if name != "_" {
                                scope.insert(name.clone(), elem);
                            }
                        }
                        Qualifier::BinaryGenerate { name, .. } => {
                            if name != "_" {
                                scope.insert(name.clone(), plain("u64"));
                            }
                        }
                        Qualifier::MapGenerate {
                            key,
                            value,
                            iterable,
                        } => {
                            let m = self.infer_expr(iterable, &scope)?;
                            if m.name != "Map" || m.arguments.len() != 2 {
                                return None;
                            }
                            if key != "_" {
                                scope.insert(key.clone(), m.arguments[0].clone());
                            }
                            if value != "_" {
                                scope.insert(value.clone(), m.arguments[1].clone());
                            }
                        }
                        Qualifier::Filter(_) => {}
                    }
                }
                match output {
                    ComprehensionOutput::List(head) => Some(Type {
                        name: "Vec".into(),
                        arguments: vec![self.infer_expr(head, &scope)?],
                    }),
                    ComprehensionOutput::Map { key, value } => Some(Type {
                        name: "Map".into(),
                        arguments: vec![
                            self.infer_expr(key, &scope)?,
                            self.infer_expr(value, &scope)?,
                        ],
                    }),
                    ComprehensionOutput::Binary(_) => Some(plain("Binary")),
                }
            }
            Expr::Index { base, .. } => sequence_element_type(&self.infer_expr(base, locals)?),
            Expr::Slice { base, .. } => {
                let base_ty = self.infer_expr(base, locals)?;
                match base_ty.name.as_str() {
                    "String" | "Binary" | "Vec" => Some(base_ty),
                    "Array" | "Slice" => Some(Type {
                        name: "Slice".into(),
                        arguments: vec![sequence_element_type(&base_ty)?],
                    }),
                    _ => None,
                }
            }
            Expr::Record { name, fields } => {
                if name == TUPLE_TYPE {
                    let args = fields
                        .iter()
                        .map(|(_, v)| self.infer_expr(v, locals))
                        .collect::<Option<Vec<_>>>()?;
                    Some(Type {
                        name: TUPLE_TYPE.into(),
                        arguments: args,
                    })
                } else {
                    self.structs.contains_key(name).then(|| plain(name))
                }
            }
            Expr::Field { base, name } => {
                let base_ty = self.infer_expr(base, locals)?;
                if base_ty.name == TUPLE_TYPE {
                    let arity = base_ty.arguments.len();
                    for (idx, item) in base_ty.arguments.into_iter().enumerate() {
                        if *name == tuple_field(arity, idx) {
                            return Some(item);
                        }
                    }
                    return None;
                }
                self.structs
                    .get(&base_ty.name)?
                    .iter()
                    .find(|f| f.name == *name)
                    .map(|f| f.ty.clone())
            }
            Expr::Case { scrutinee, arms } => {
                if let Some(body) = unconditional_block(scrutinee, arms) {
                    return self.infer_block_tail(body, locals);
                }
                for arm in arms {
                    if let Some(ty) = self.infer_block_tail(&arm.body, locals) {
                        return Some(ty);
                    }
                }
                None
            }
            Expr::Try(t) => {
                if let Some((_, of_expr)) = &t.of_matcher {
                    if let Some(ty) = self.infer_expr(of_expr, locals) {
                        return Some(ty);
                    }
                } else if let Some(ty) = self.infer_block_tail(&t.body, locals) {
                    return Some(ty);
                }
                if let Some((_, _, catch_expr)) = &t.catch_matcher {
                    if let Some(ty) = self.infer_expr(catch_expr, locals) {
                        return Some(ty);
                    }
                }
                None
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Field { base, name: method } = unwrap_groups(callee) {
                    return match method.as_str() {
                        "len" | "capacity" => Some(plain("u64")),
                        "is_empty" | "contains" | "starts_with" | "ends_with" | "has" | "eq" => {
                            Some(plain("bool"))
                        }
                        "find" => Some(Type {
                            name: "Option".into(),
                            arguments: vec![plain("u64")],
                        }),
                        "clone" | "slice" | "concat" => self.infer_expr(base, locals),
                        "pop" => {
                            let recv = self.infer_expr(base, locals)?;
                            let elem = sequence_element_type(&recv)?;
                            Some(Type {
                                name: "Option".into(),
                                arguments: vec![elem],
                            })
                        }
                        "remove" => {
                            let recv = self.infer_expr(base, locals)?;
                            if recv.name == "Map" && recv.arguments.len() == 2 {
                                Some(Type {
                                    name: "Option".into(),
                                    arguments: vec![recv.arguments[1].clone()],
                                })
                            } else {
                                sequence_element_type(&recv)
                            }
                        }
                        "get" => {
                            let recv = self.infer_expr(base, locals)?;
                            (recv.name == "Map" && recv.arguments.len() == 2).then(|| Type {
                                name: "Option".into(),
                                arguments: vec![recv.arguments[1].clone()],
                            })
                        }
                        _ => None,
                    };
                }
                let Expr::Variable(name) = unwrap_groups(callee) else {
                    return None;
                };
                if crate::is_diverging_exception_intrinsic(name) {
                    return None;
                }
                match name.as_str() {
                    "len" | "str_len" | "vec_capacity" | crate::FIELD_INDEX_MARKER => {
                        return Some(plain("u64"));
                    }
                    "str_eq" | "vec_is_empty" | "map_has" | "map_is_empty" | "str_contains"
                    | "str_starts_with" | "str_ends_with" | "str_is_empty" => {
                        return Some(plain("bool"));
                    }
                    "str_find" => {
                        return Some(Type {
                            name: "Option".into(),
                            arguments: vec![plain("u64")],
                        });
                    }
                    "to_string"
                    | "__cel_format_values"
                    | "__cel_codec_to_json"
                    | "str_concat"
                    | "str_slice"
                    | "str_clone"
                    | "str_remove_range" => return Some(plain("String")),
                    "binary_new" | "binary_concat" | "binary_slice" | "__cel_codec_to_term" => {
                        return Some(plain("Binary"));
                    }
                    "clone"
                    | list_patterns::MATCH_BIND
                    | list_patterns::CASE_BIND
                    | list_patterns::MATCH_SUBJECT
                    | list_patterns::MATCH_SHAPE
                    | list_patterns::VARIANT_PROBE => {
                        return arguments.first().and_then(|a| self.infer_expr(a, locals));
                    }
                    list_patterns::MATCH_INDEXED_ITEM => {
                        let seq = self.infer_expr(arguments.first()?, locals)?;
                        return sequence_element_type(&seq);
                    }
                    "vec_from" | "vec_clone" => {
                        let seq = self.infer_expr(arguments.first()?, locals)?;
                        let elem = sequence_element_type(&seq)?;
                        return Some(Type {
                            name: "Vec".into(),
                            arguments: vec![elem],
                        });
                    }
                    "vec_pop" => {
                        let seq = self.infer_expr(arguments.first()?, locals)?;
                        let elem = sequence_element_type(&seq)?;
                        return Some(Type {
                            name: "Option".into(),
                            arguments: vec![elem],
                        });
                    }
                    "vec_remove" => {
                        let seq = self.infer_expr(arguments.first()?, locals)?;
                        return sequence_element_type(&seq);
                    }
                    "map_get" | "map_remove" => {
                        let m = self.infer_expr(arguments.first()?, locals)?;
                        return (m.name == "Map" && m.arguments.len() == 2).then(|| Type {
                            name: "Option".into(),
                            arguments: vec![m.arguments[1].clone()],
                        });
                    }
                    "map_at" => {
                        let m = self.infer_expr(arguments.first()?, locals)?;
                        return (m.name == "Map" && m.arguments.len() == 2).then(|| Type {
                            name: super::TUPLE_TYPE.into(),
                            arguments: m.arguments,
                        });
                    }
                    "Some" if arguments.len() == 1 => {
                        return Some(Type {
                            name: "Option".into(),
                            arguments: vec![self.infer_expr(&arguments[0], locals)?],
                        });
                    }
                    _ => {}
                }
                if let Some((owner, _)) = name.rsplit_once("::") {
                    if self.enums.contains_key(owner) {
                        return Some(plain(owner));
                    }
                }
                if let Some((_, Some(ret), tparams)) = self.functions.get(name) {
                    if is_concrete_type(ret, tparams) {
                        return Some(ret.clone());
                    }
                }
                if let Some(fn_ty) = locals.get(name) {
                    if fn_ty.name == "Fn" {
                        return fn_ty.arguments.last().cloned();
                    }
                }
                None
            }
        }
    }

    fn infer_block_tail(&self, body: &[Statement], locals: &HashMap<String, Type>) -> Option<Type> {
        let mut scope = locals.clone();
        let (last, prefix) = body.split_last()?;
        for s in prefix {
            if let Statement::Let { name, ty, value } = s {
                if let Some(t) = ty.clone().or_else(|| self.infer_expr(value, &scope)) {
                    scope.insert(name.clone(), t);
                }
            }
        }
        match last {
            Statement::Expr(e) | Statement::Return(Some(e)) => self.infer_expr(e, &scope),
            _ => None,
        }
    }
}

#[derive(Default)]
struct IntScan {
    constraints: HashSet<String>,
    literals: Vec<i128>,
    has_negative: bool,
}

#[derive(Default)]
struct VecScan {
    used_as_vec: bool,
    concrete_elems: Vec<Type>,
    literal_elems: Vec<Type>,
}

impl VecScan {
    fn record_elem(&mut self, ty: Type, from_untyped_int: bool) {
        let bucket = if from_untyped_int {
            &mut self.literal_elems
        } else {
            &mut self.concrete_elems
        };
        if !bucket.contains(&ty) {
            bucket.push(ty);
        }
    }

    fn resolved_elem(&self) -> Option<Type> {
        if self.concrete_elems.len() == 1 {
            Some(self.concrete_elems[0].clone())
        } else if self.concrete_elems.is_empty() && self.literal_elems.len() == 1 {
            Some(self.literal_elems[0].clone())
        } else {
            None
        }
    }
}

fn pattern_binds(pattern: &Pattern, target: &str) -> bool {
    matches!(pattern, Pattern::Variant { binding: Some(b), .. } if b == target)
}

impl Env {
    fn scan_int_in_stmts(
        &self,
        stmts: &[Statement],
        target: &str,
        locals: &mut HashMap<String, Type>,
        return_ty: Option<&Type>,
        is_tail_block: bool,
        out: &mut IntScan,
    ) {
        for (idx, stmt) in stmts.iter().enumerate() {
            let is_tail = is_tail_block && idx + 1 == stmts.len();
            match stmt {
                Statement::Let { name, ty, value } => {
                    self.scan_int_in_expr(
                        value,
                        target,
                        locals,
                        ty.as_ref(),
                        return_ty,
                        out,
                    );
                    if name == target {
                        return;
                    }
                    if let Some(inferred) = ty.clone().or_else(|| self.infer_expr(value, locals)) {
                        locals.insert(name.clone(), inferred);
                    }
                }
                Statement::Expr(expr) => {
                    let expected = if is_tail { return_ty } else { None };
                    self.scan_int_in_expr(expr, target, locals, expected, return_ty, out);
                }
                Statement::Return(Some(expr)) => {
                    self.scan_int_in_expr(expr, target, locals, return_ty, return_ty, out);
                }
                Statement::Block(inner) => {
                    let mut sub = locals.clone();
                    self.scan_int_in_stmts(inner, target, &mut sub, return_ty, is_tail, out);
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.scan_int_in_expr(condition, target, locals, None, return_ty, out);
                    let mut s1 = locals.clone();
                    self.scan_int_in_stmts(then_body, target, &mut s1, return_ty, is_tail, out);
                    let mut s2 = locals.clone();
                    self.scan_int_in_stmts(else_body, target, &mut s2, return_ty, is_tail, out);
                }
                Statement::While { condition, body } => {
                    self.scan_int_in_expr(condition, target, locals, None, return_ty, out);
                    let mut sub = locals.clone();
                    self.scan_int_in_stmts(body, target, &mut sub, return_ty, false, out);
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    self.scan_int_in_expr(iterable, target, locals, None, return_ty, out);
                    if name != target {
                        let mut sub = locals.clone();
                        if name != "_" {
                            if let Some(seq) = self.infer_expr(iterable, locals) {
                                if let Some(elem) = sequence_element_type(&seq) {
                                    sub.insert(name.clone(), elem);
                                }
                            }
                        }
                        self.scan_int_in_stmts(body, target, &mut sub, return_ty, false, out);
                    }
                }
                Statement::Match { scrutinee, arms } => {
                    self.scan_int_in_expr(scrutinee, target, locals, None, return_ty, out);
                    for arm in arms {
                        if !pattern_binds(&arm.pattern, target) {
                            let mut sub = locals.clone();
                            self.scan_int_in_stmts(
                                &arm.body, target, &mut sub, return_ty, is_tail, out,
                            );
                        }
                    }
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
    }

    fn scan_int_in_expr(
        &self,
        expr: &Expr,
        target: &str,
        locals: &HashMap<String, Type>,
        expected: Option<&Type>,
        return_ty: Option<&Type>,
        out: &mut IntScan,
    ) {
        if is_var(expr, target) {
            if let Some(t) = expected.and_then(is_fixed_int_type) {
                out.constraints.insert(t.to_owned());
            }
            return;
        }
        match expr {
            Expr::Group(inner) => {
                self.scan_int_in_expr(inner, target, locals, expected, return_ty, out);
            }
            Expr::Unary { operator, operand } => {
                if operator == "-" && is_var(operand, target) {
                    out.has_negative = true;
                }
                self.scan_int_in_expr(operand, target, locals, None, return_ty, out);
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => {
                let peer_op = matches!(
                    operator.as_str(),
                    "+" | "-"
                        | "*"
                        | "/"
                        | "%"
                        | "=="
                        | "!="
                        | "<"
                        | "<="
                        | ">"
                        | ">="
                        | "band"
                        | "bor"
                        | "bxor"
                        | "bsl"
                        | "bsr"
                        | "="
                        | "+="
                        | "-="
                        | "*="
                        | "/="
                        | "%="
                );
                if peer_op {
                    for (side, other) in [(left.as_ref(), right.as_ref()), (right.as_ref(), left.as_ref())] {
                        if is_var(side, target) {
                            if let Some(lit) = untyped_signed_int(other) {
                                if lit < 0 {
                                    out.has_negative = true;
                                }
                                out.literals.push(lit);
                            }
                            if untyped_nonneg_int(other).is_none() {
                                if let Some(ty) = self.infer_expr(other, locals) {
                                    if let Some(int_name) = is_fixed_int_type(&ty) {
                                        out.constraints.insert(int_name.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
                self.scan_int_in_expr(left, target, locals, None, return_ty, out);
                self.scan_int_in_expr(right, target, locals, None, return_ty, out);
            }
            Expr::Index { base, index } => {
                self.scan_int_in_expr(base, target, locals, None, return_ty, out);
                // Indexing accepts both i64 and u64, so `index` imposes no width preference.
                if !is_var(index, target) {
                    self.scan_int_in_expr(index, target, locals, None, return_ty, out);
                }
            }
            Expr::Slice { base, start, end } => {
                self.scan_int_in_expr(base, target, locals, None, return_ty, out);
                for bound in [start.as_deref(), end.as_deref()].into_iter().flatten() {
                    if !is_var(bound, target) {
                        self.scan_int_in_expr(bound, target, locals, None, return_ty, out);
                    }
                }
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Field { base, name: method } = unwrap_groups(callee) {
                    self.scan_int_in_expr(base, target, locals, None, return_ty, out);
                    let recv_ty = self.infer_expr(base, locals);
                    for (idx, arg) in arguments.iter().enumerate() {
                        let arg_exp = match (method.as_str(), idx, recv_ty.as_ref()) {
                            ("push", 0, Some(r)) => vec_element_type(r).cloned(),
                            ("insert", 1, Some(r)) => vec_element_type(r).cloned(),
                            ("put" | "get" | "has" | "remove", 0, Some(r))
                                if r.name == "Map" && r.arguments.len() == 2 =>
                            {
                                Some(r.arguments[0].clone())
                            }
                            ("put", 1, Some(r)) if r.name == "Map" && r.arguments.len() == 2 => {
                                Some(r.arguments[1].clone())
                            }
                            // Method index/length positions accept both i64 and u64.
                            ("insert" | "remove" | "reserve" | "truncate", 0, _)
                            | ("swap" | "slice" | "remove_range" | "replace_range", 0 | 1, _) => {
                                if is_var(arg, target) {
                                    continue;
                                }
                                None
                            }
                            _ => None,
                        };
                        self.scan_int_in_expr(
                            arg,
                            target,
                            locals,
                            arg_exp.as_ref(),
                            return_ty,
                            out,
                        );
                    }
                    return;
                }
                self.scan_int_in_expr(callee, target, locals, None, return_ty, out);
                let fn_name = match unwrap_groups(callee) {
                    Expr::Variable(n) => Some(n.as_str()),
                    _ => None,
                };
                for (idx, arg) in arguments.iter().enumerate() {
                    if let Some(fname) = fn_name {
                        if is_index_arg_builtin(fname, idx) && is_var(arg, target) {
                            continue;
                        }
                    }
                    let mut arg_exp: Option<Type> = None;
                    if let Some(fname) = fn_name {
                        match (fname, idx) {
                            ("vec_push", 1) | ("vec_insert", 2) => {
                                arg_exp = arguments
                                    .first()
                                    .and_then(|r| self.infer_expr(r, locals))
                                    .and_then(|r| vec_element_type(&r).cloned());
                            }
                            ("map_put" | "map_get" | "map_has" | "map_remove", 1) => {
                                arg_exp = arguments
                                    .first()
                                    .and_then(|r| self.infer_expr(r, locals))
                                    .filter(|r| r.name == "Map" && r.arguments.len() == 2)
                                    .map(|r| r.arguments[0].clone());
                            }
                            ("map_at", 1) => {
                                arg_exp = Some(plain("u64"));
                            }
                            ("map_put", 2) => {
                                arg_exp = arguments
                                    .first()
                                    .and_then(|r| self.infer_expr(r, locals))
                                    .filter(|r| r.name == "Map" && r.arguments.len() == 2)
                                    .map(|r| r.arguments[1].clone());
                            }
                            _ => {
                                if let Some((params, _, tparams)) = self.functions.get(fname) {
                                    if let Some(formal) = params.get(idx) {
                                        if is_concrete_type(formal, tparams) {
                                            arg_exp = Some(formal.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    self.scan_int_in_expr(arg, target, locals, arg_exp.as_ref(), return_ty, out);
                }
            }
            Expr::Record { name, fields } => {
                let declared = (name != TUPLE_TYPE)
                    .then(|| self.structs.get(name))
                    .flatten();
                for (fname, fval) in fields {
                    let fexp = declared
                        .and_then(|fs| fs.iter().find(|p| p.name == *fname))
                        .map(|p| &p.ty);
                    self.scan_int_in_expr(fval, target, locals, fexp, return_ty, out);
                }
            }
            Expr::Field { base, .. } => {
                self.scan_int_in_expr(base, target, locals, None, return_ty, out);
            }
            Expr::Array(items) | Expr::BinaryLiteral(items) => {
                let elem_exp = expected.and_then(sequence_element_type);
                for item in items {
                    self.scan_int_in_expr(item, target, locals, elem_exp.as_ref(), return_ty, out);
                }
            }
            Expr::MapLiteral(entries) => {
                for (k, v) in entries {
                    self.scan_int_in_expr(k, target, locals, None, return_ty, out);
                    self.scan_int_in_expr(v, target, locals, None, return_ty, out);
                }
            }
            Expr::Case { scrutinee, arms } => {
                self.scan_int_in_expr(scrutinee, target, locals, None, return_ty, out);
                for arm in arms {
                    if !pattern_binds(&arm.pattern, target) {
                        let mut sub = locals.clone();
                        self.scan_int_in_stmts(&arm.body, target, &mut sub, return_ty, false, out);
                    }
                }
            }
            Expr::Try(t) => {
                let mut s_body = locals.clone();
                self.scan_int_in_stmts(&t.body, target, &mut s_body, return_ty, false, out);
                if let Some((scrut, of_e)) = &t.of_matcher {
                    if scrut != target {
                        self.scan_int_in_expr(of_e, target, locals, expected, return_ty, out);
                    }
                }
                if let Some((scrut, _, catch_e)) = &t.catch_matcher {
                    if scrut != target {
                        self.scan_int_in_expr(catch_e, target, locals, expected, return_ty, out);
                    }
                }
                let mut s_after = locals.clone();
                self.scan_int_in_stmts(&t.after_body, target, &mut s_after, return_ty, false, out);
            }
            Expr::Comprehension { output, qualifiers } => {
                let mut sub = locals.clone();
                for q in qualifiers {
                    match q {
                        Qualifier::Generate { name, iterable }
                        | Qualifier::BinaryGenerate { name, iterable } => {
                            self.scan_int_in_expr(iterable, target, &sub, None, return_ty, out);
                            if name == target {
                                return;
                            }
                            if let Some(seq) = self.infer_expr(iterable, &sub) {
                                if let Some(elem) = sequence_element_type(&seq) {
                                    sub.insert(name.clone(), elem);
                                }
                            }
                        }
                        Qualifier::MapGenerate {
                            key,
                            value,
                            iterable,
                        } => {
                            self.scan_int_in_expr(iterable, target, &sub, None, return_ty, out);
                            if key == target || value == target {
                                return;
                            }
                        }
                        Qualifier::Filter(cond) => {
                            self.scan_int_in_expr(cond, target, &sub, None, return_ty, out);
                        }
                    }
                }
                match output {
                    ComprehensionOutput::List(e) => {
                        self.scan_int_in_expr(e, target, &sub, None, return_ty, out);
                    }
                    ComprehensionOutput::Binary(es) => {
                        for e in es {
                            self.scan_int_in_expr(e, target, &sub, None, return_ty, out);
                        }
                    }
                    ComprehensionOutput::Map { key, value } => {
                        self.scan_int_in_expr(key, target, &sub, None, return_ty, out);
                        self.scan_int_in_expr(value, target, &sub, None, return_ty, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn scan_vec_in_stmts(
        &self,
        stmts: &[Statement],
        target: &str,
        locals: &mut HashMap<String, Type>,
        return_ty: Option<&Type>,
        is_tail_block: bool,
        out: &mut VecScan,
    ) {
        for (idx, stmt) in stmts.iter().enumerate() {
            let is_tail = is_tail_block && idx + 1 == stmts.len();
            match stmt {
                Statement::Let { name, ty, value } => {
                    self.scan_vec_in_expr(value, target, locals, ty.as_ref(), return_ty, out);
                    if name == target {
                        return;
                    }
                    if let Some(inferred) = ty.clone().or_else(|| self.infer_expr(value, locals)) {
                        locals.insert(name.clone(), inferred);
                    }
                }
                Statement::Expr(expr) => {
                    let expected = if is_tail { return_ty } else { None };
                    self.scan_vec_in_expr(expr, target, locals, expected, return_ty, out);
                }
                Statement::Return(Some(expr)) => {
                    self.scan_vec_in_expr(expr, target, locals, return_ty, return_ty, out);
                }
                Statement::Block(inner) => {
                    let mut sub = locals.clone();
                    self.scan_vec_in_stmts(inner, target, &mut sub, return_ty, is_tail, out);
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.scan_vec_in_expr(condition, target, locals, None, return_ty, out);
                    let mut s1 = locals.clone();
                    self.scan_vec_in_stmts(then_body, target, &mut s1, return_ty, is_tail, out);
                    let mut s2 = locals.clone();
                    self.scan_vec_in_stmts(else_body, target, &mut s2, return_ty, is_tail, out);
                }
                Statement::While { condition, body } => {
                    self.scan_vec_in_expr(condition, target, locals, None, return_ty, out);
                    let mut sub = locals.clone();
                    self.scan_vec_in_stmts(body, target, &mut sub, return_ty, false, out);
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    self.scan_vec_in_expr(iterable, target, locals, None, return_ty, out);
                    if name != target {
                        let mut sub = locals.clone();
                        if name != "_" {
                            if let Some(seq) = self.infer_expr(iterable, locals) {
                                if let Some(elem) = sequence_element_type(&seq) {
                                    sub.insert(name.clone(), elem);
                                }
                            }
                        }
                        self.scan_vec_in_stmts(body, target, &mut sub, return_ty, false, out);
                    }
                }
                Statement::Match { scrutinee, arms } => {
                    self.scan_vec_in_expr(scrutinee, target, locals, None, return_ty, out);
                    for arm in arms {
                        if !pattern_binds(&arm.pattern, target) {
                            let mut sub = locals.clone();
                            self.scan_vec_in_stmts(
                                &arm.body, target, &mut sub, return_ty, is_tail, out,
                            );
                        }
                    }
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
    }

    fn scan_vec_in_expr(
        &self,
        expr: &Expr,
        target: &str,
        locals: &HashMap<String, Type>,
        expected: Option<&Type>,
        return_ty: Option<&Type>,
        out: &mut VecScan,
    ) {
        if is_var(expr, target) {
            if let Some(elem) = expected.and_then(vec_element_type) {
                out.used_as_vec = true;
                out.record_elem(elem.clone(), false);
            }
            return;
        }
        match expr {
            Expr::Group(inner) => {
                self.scan_vec_in_expr(inner, target, locals, expected, return_ty, out);
            }
            Expr::Unary { operand, .. } => {
                self.scan_vec_in_expr(operand, target, locals, None, return_ty, out);
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => {
                if operator == "=" && is_var(left, target) {
                    if let Some(rhs_ty) = self.infer_expr(right, locals) {
                        if let Some(elem) = vec_element_type(&rhs_ty) {
                            out.used_as_vec = true;
                            out.record_elem(elem.clone(), false);
                        }
                    }
                }
                self.scan_vec_in_expr(left, target, locals, None, return_ty, out);
                self.scan_vec_in_expr(right, target, locals, None, return_ty, out);
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Field { base, name: method } = unwrap_groups(callee) {
                    if is_var(base, target) && is_vec_only_method(method) {
                        out.used_as_vec = true;
                        match (method.as_str(), arguments.as_slice()) {
                            ("push", [val]) | ("insert", [_, val]) => {
                                if let Some(t) = self.infer_expr(val, locals) {
                                    out.record_elem(t, untyped_nonneg_int(val).is_some());
                                }
                            }
                            ("extend", [src]) => {
                                if let Some(seq) = self.infer_expr(src, locals) {
                                    if let Some(elem) = sequence_element_type(&seq) {
                                        out.record_elem(elem, false);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    self.scan_vec_in_expr(base, target, locals, None, return_ty, out);
                    for arg in arguments {
                        self.scan_vec_in_expr(arg, target, locals, None, return_ty, out);
                    }
                    return;
                }
                if let Expr::Variable(fname) = unwrap_groups(callee) {
                    if is_vec_builtin_fn(fname)
                        && arguments.first().is_some_and(|a| is_var(a, target))
                    {
                        out.used_as_vec = true;
                        match (fname.as_str(), arguments.as_slice()) {
                            ("vec_push", [_, val]) | ("vec_insert", [_, _, val]) => {
                                if let Some(t) = self.infer_expr(val, locals) {
                                    out.record_elem(t, untyped_nonneg_int(val).is_some());
                                }
                            }
                            ("vec_extend", [_, src]) => {
                                if let Some(seq) = self.infer_expr(src, locals) {
                                    if let Some(elem) = sequence_element_type(&seq) {
                                        out.record_elem(elem, false);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if matches!(fname.as_str(), "Some" | "Ok") && arguments.len() == 1 {
                        let payload_exp = expected.and_then(|e| {
                            matches!(e.name.as_str(), "Option" | "Result")
                                .then(|| e.arguments.first())
                                .flatten()
                        });
                        self.scan_vec_in_expr(
                            &arguments[0],
                            target,
                            locals,
                            payload_exp,
                            return_ty,
                            out,
                        );
                        return;
                    }
                    if let Some((params, _, tparams)) = self.functions.get(fname) {
                        for (idx, arg) in arguments.iter().enumerate() {
                            if let Some(formal) = params.get(idx) {
                                if formal.name == "Vec"
                                    && formal.arguments.len() == 1
                                    && is_var(arg, target)
                                {
                                    out.used_as_vec = true;
                                    let elem_formal = &formal.arguments[0];
                                    if is_concrete_type(elem_formal, tparams) {
                                        out.record_elem(elem_formal.clone(), false);
                                    } else if elem_formal.arguments.is_empty()
                                        && tparams.contains(&elem_formal.name)
                                    {
                                        let tp = &elem_formal.name;
                                        for (oidx, oformal) in params.iter().enumerate() {
                                            if oidx == idx {
                                                continue;
                                            }
                                            let Some(oarg) = arguments.get(oidx) else {
                                                continue;
                                            };
                                            if oformal.name == *tp && oformal.arguments.is_empty() {
                                                if let Some(t) = self.infer_expr(oarg, locals) {
                                                    out.record_elem(
                                                        t,
                                                        untyped_nonneg_int(oarg).is_some(),
                                                    );
                                                }
                                            } else if oformal.name == "Vec"
                                                && oformal.arguments.len() == 1
                                                && oformal.arguments[0].name == *tp
                                                && oformal.arguments[0].arguments.is_empty()
                                            {
                                                if let Some(seq) = self.infer_expr(oarg, locals) {
                                                    if let Some(elem) = sequence_element_type(&seq) {
                                                        out.record_elem(elem, false);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let arg_exp = params
                                .get(idx)
                                .filter(|p| is_concrete_type(p, tparams));
                            self.scan_vec_in_expr(arg, target, locals, arg_exp, return_ty, out);
                        }
                        return;
                    }
                }
                self.scan_vec_in_expr(callee, target, locals, None, return_ty, out);
                for arg in arguments {
                    self.scan_vec_in_expr(arg, target, locals, None, return_ty, out);
                }
            }
            Expr::Record { name, fields } => {
                let declared = (name != TUPLE_TYPE)
                    .then(|| self.structs.get(name))
                    .flatten();
                for (idx, (fname, fval)) in fields.iter().enumerate() {
                    let fexp = if name == TUPLE_TYPE {
                        expected
                            .filter(|e| e.name == TUPLE_TYPE && e.arguments.len() == fields.len())
                            .and_then(|e| e.arguments.get(idx))
                    } else {
                        declared
                            .and_then(|fs| fs.iter().find(|p| p.name == *fname))
                            .map(|p| &p.ty)
                    };
                    self.scan_vec_in_expr(fval, target, locals, fexp, return_ty, out);
                }
            }
            Expr::Field { base, .. } => {
                self.scan_vec_in_expr(base, target, locals, None, return_ty, out);
            }
            Expr::Index { base, index } => {
                self.scan_vec_in_expr(base, target, locals, None, return_ty, out);
                self.scan_vec_in_expr(index, target, locals, None, return_ty, out);
            }
            Expr::Slice { base, start, end } => {
                self.scan_vec_in_expr(base, target, locals, None, return_ty, out);
                for b in [start.as_deref(), end.as_deref()].into_iter().flatten() {
                    self.scan_vec_in_expr(b, target, locals, None, return_ty, out);
                }
            }
            Expr::Array(items) | Expr::BinaryLiteral(items) => {
                let elem_exp = expected.and_then(sequence_element_type);
                for item in items {
                    self.scan_vec_in_expr(item, target, locals, elem_exp.as_ref(), return_ty, out);
                }
            }
            Expr::MapLiteral(entries) => {
                for (k, v) in entries {
                    self.scan_vec_in_expr(k, target, locals, None, return_ty, out);
                    self.scan_vec_in_expr(v, target, locals, None, return_ty, out);
                }
            }
            Expr::Case { scrutinee, arms } => {
                self.scan_vec_in_expr(scrutinee, target, locals, None, return_ty, out);
                for arm in arms {
                    if !pattern_binds(&arm.pattern, target) {
                        let mut sub = locals.clone();
                        self.scan_vec_in_stmts(&arm.body, target, &mut sub, return_ty, false, out);
                    }
                }
            }
            Expr::Try(t) => {
                let mut s_body = locals.clone();
                self.scan_vec_in_stmts(&t.body, target, &mut s_body, return_ty, false, out);
                if let Some((scrut, of_e)) = &t.of_matcher {
                    if scrut != target {
                        self.scan_vec_in_expr(of_e, target, locals, expected, return_ty, out);
                    }
                }
                if let Some((scrut, _, catch_e)) = &t.catch_matcher {
                    if scrut != target {
                        self.scan_vec_in_expr(catch_e, target, locals, expected, return_ty, out);
                    }
                }
                let mut s_after = locals.clone();
                self.scan_vec_in_stmts(&t.after_body, target, &mut s_after, return_ty, false, out);
            }
            Expr::Comprehension { output, qualifiers } => {
                for q in qualifiers {
                    match q {
                        Qualifier::Generate { name, iterable }
                        | Qualifier::BinaryGenerate { name, iterable } => {
                            self.scan_vec_in_expr(iterable, target, locals, None, return_ty, out);
                            if name == target {
                                return;
                            }
                        }
                        Qualifier::MapGenerate {
                            key,
                            value,
                            iterable,
                        } => {
                            self.scan_vec_in_expr(iterable, target, locals, None, return_ty, out);
                            if key == target || value == target {
                                return;
                            }
                        }
                        Qualifier::Filter(cond) => {
                            self.scan_vec_in_expr(cond, target, locals, None, return_ty, out);
                        }
                    }
                }
                match output {
                    ComprehensionOutput::List(e) => {
                        self.scan_vec_in_expr(e, target, locals, None, return_ty, out);
                    }
                    ComprehensionOutput::Binary(es) => {
                        for e in es {
                            self.scan_vec_in_expr(e, target, locals, None, return_ty, out);
                        }
                    }
                    ComprehensionOutput::Map { key, value } => {
                        self.scan_vec_in_expr(key, target, locals, None, return_ty, out);
                        self.scan_vec_in_expr(value, target, locals, None, return_ty, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn rewrite_block(
        &self,
        stmts: &mut [Statement],
        locals: &mut HashMap<String, Type>,
        return_ty: Option<&Type>,
        is_tail_block: bool,
        changed: &mut bool,
    ) {
        // Up to 2 pre-passes resolve multi-variable chains within the same block
        // (e.g., `a = 0, b = a, while b < v.len()` or `for i in v.len()..10`).
        for _ in 0..2 {
            let mut pass_changed = false;
            let mut scope = locals.clone();
            for idx in 0..stmts.len() {
                let (head, rest) = stmts.split_at_mut(idx + 1);
                let Statement::Let { name, ty, value } = &mut head[idx] else {
                    continue;
                };
                if ty.is_none() {
                    if let Some(init_n) = untyped_nonneg_int(value) {
                        let mut scan = IntScan {
                            constraints: HashSet::new(),
                            literals: vec![i128::from(init_n)],
                            has_negative: false,
                        };
                        let mut scan_scope = scope.clone();
                        self.scan_int_in_stmts(
                            rest,
                            name,
                            &mut scan_scope,
                            return_ty,
                            is_tail_block,
                            &mut scan,
                        );
                        if scan.constraints.len() == 1 {
                            let target_ty = scan.constraints.into_iter().next().unwrap();
                            if target_ty != "i64"
                                && !(target_ty.starts_with('u') && scan.has_negative)
                                && scan
                                    .literals
                                    .iter()
                                    .all(|&lit| fits_in_int_type(lit, &target_ty))
                            {
                                *ty = Some(plain(&target_ty));
                                if target_ty == "u64" {
                                    *value = Expr::UnsignedInteger(init_n as u64);
                                }
                                pass_changed = true;
                                *changed = true;
                            }
                        }
                    } else if let Expr::Array(elems) = unwrap_groups(value).clone() {
                        let mut vscan = VecScan::default();
                        let mut scan_scope = scope.clone();
                        self.scan_vec_in_stmts(
                            rest,
                            name,
                            &mut scan_scope,
                            return_ty,
                            is_tail_block,
                            &mut vscan,
                        );
                        if elems.is_empty() {
                            if let Some(elem_ty) = vscan.resolved_elem() {
                                *ty = Some(Type {
                                    name: "Vec".into(),
                                    arguments: vec![elem_ty],
                                });
                                *value = Expr::Call {
                                    callee: Box::new(Expr::Variable("vec_new".into())),
                                    arguments: Vec::new(),
                                };
                                pass_changed = true;
                                *changed = true;
                            }
                        } else {
                            let elem_ty = self.choose_array_vec_elem(&elems, &scope, &vscan);
                            if let Some(elem_ty) = elem_ty {
                                let non_copy = !self.is_copy_type(&elem_ty, 0);
                                if vscan.used_as_vec || non_copy {
                                    let coerced_elems = if elem_ty == plain("u64") {
                                        elems
                                            .iter()
                                            .map(|e| match untyped_nonneg_int(e) {
                                                Some(n) => Expr::UnsignedInteger(n as u64),
                                                None => e.clone(),
                                            })
                                            .collect()
                                    } else {
                                        elems
                                    };
                                    *ty = Some(Type {
                                        name: "Vec".into(),
                                        arguments: vec![elem_ty],
                                    });
                                    *value = Expr::Call {
                                        callee: Box::new(Expr::Variable("vec_from".into())),
                                        arguments: vec![Expr::Array(coerced_elems)],
                                    };
                                    pass_changed = true;
                                    *changed = true;
                                }
                            }
                        }
                    }
                }
                if let Some(inferred) = ty.clone().or_else(|| self.infer_expr(value, &scope)) {
                    scope.insert(name.clone(), inferred);
                }
            }
            if !pass_changed {
                break;
            }
        }

        // Recurse into nested expressions and blocks with finalized outer `locals`.
        let total = stmts.len();
        for (idx, stmt) in stmts.iter_mut().enumerate() {
            let is_tail = is_tail_block && idx + 1 == total;
            match stmt {
                Statement::Let { name, ty, value } => {
                    self.rewrite_expr(value, locals, return_ty, changed);
                    if let Some(inferred) = ty.clone().or_else(|| self.infer_expr(value, locals)) {
                        locals.insert(name.clone(), inferred);
                    }
                }
                Statement::Expr(expr) => {
                    self.rewrite_expr(expr, locals, return_ty, changed);
                }
                Statement::Return(Some(expr)) => {
                    self.rewrite_expr(expr, locals, return_ty, changed);
                }
                Statement::Block(inner) => {
                    let mut sub = locals.clone();
                    self.rewrite_block(inner, &mut sub, return_ty, is_tail, changed);
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.rewrite_expr(condition, locals, return_ty, changed);
                    let mut s1 = locals.clone();
                    self.rewrite_block(then_body, &mut s1, return_ty, is_tail, changed);
                    let mut s2 = locals.clone();
                    self.rewrite_block(else_body, &mut s2, return_ty, is_tail, changed);
                }
                Statement::While { condition, body } => {
                    self.rewrite_expr(condition, locals, return_ty, changed);
                    let mut sub = locals.clone();
                    self.rewrite_block(body, &mut sub, return_ty, false, changed);
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    self.rewrite_expr(iterable, locals, return_ty, changed);
                    let mut sub = locals.clone();
                    if name != "_" {
                        if let Some(seq) = self.infer_expr(iterable, locals) {
                            if let Some(elem) = sequence_element_type(&seq) {
                                sub.insert(name.clone(), elem);
                            }
                        }
                    }
                    self.rewrite_block(body, &mut sub, return_ty, false, changed);
                }
                Statement::Match { scrutinee, arms } => {
                    self.rewrite_expr(scrutinee, locals, return_ty, changed);
                    self.rewrite_arms(scrutinee, arms, locals, return_ty, is_tail, changed);
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
    }

    fn choose_array_vec_elem(
        &self,
        elems: &[Expr],
        locals: &HashMap<String, Type>,
        vscan: &VecScan,
    ) -> Option<Type> {
        let all_untyped_nonneg = elems.iter().all(|e| untyped_nonneg_int(e).is_some());
        if all_untyped_nonneg {
            if let Some(constrained) = vscan.resolved_elem() {
                if let Some(int_name) = is_fixed_int_type(&constrained) {
                    if elems
                        .iter()
                        .filter_map(untyped_nonneg_int)
                        .all(|n| fits_in_int_type(i128::from(n), int_name))
                    {
                        return Some(constrained);
                    }
                }
            }
            return Some(plain("i64"));
        }
        let concrete_elem = elems
            .iter()
            .find(|e| untyped_nonneg_int(e).is_none())
            .and_then(|e| self.infer_expr(e, locals))?;
        let compatible = elems.iter().all(|e| {
            if let Some(n) = untyped_nonneg_int(e) {
                is_fixed_int_type(&concrete_elem)
                    .is_some_and(|int_name| fits_in_int_type(i128::from(n), int_name))
            } else {
                self.infer_expr(e, locals).as_ref() == Some(&concrete_elem)
            }
        });
        compatible.then_some(concrete_elem)
    }

    fn rewrite_arms(
        &self,
        scrutinee: &Expr,
        arms: &mut [MatchArm],
        locals: &HashMap<String, Type>,
        return_ty: Option<&Type>,
        is_tail: bool,
        changed: &mut bool,
    ) {
        let scrut_ty = self.infer_expr(scrutinee, locals);
        for arm in arms {
            let mut sub = locals.clone();
            if let (Some(st), Pattern::Variant { name, binding: Some(b) }) =
                (&scrut_ty, &arm.pattern)
            {
                if b != "_" {
                    let payload = match (st.name.as_str(), name.as_str()) {
                        ("Option", "Some") | ("Result", "Ok") => st.arguments.first().cloned(),
                        ("Result", "Err") => st.arguments.get(1).cloned(),
                        (owner, qualified) => qualified
                            .strip_prefix(&format!("{owner}::"))
                            .and_then(|short| {
                                self.enums
                                    .get(owner)?
                                    .iter()
                                    .find(|(v, _)| v == short)
                                    .and_then(|(_, p)| p.clone())
                            }),
                    };
                    if let Some(p) = payload {
                        sub.insert(b.clone(), p);
                    }
                }
            }
            self.rewrite_block(&mut arm.body, &mut sub, return_ty, is_tail, changed);
        }
    }

    fn rewrite_expr(
        &self,
        expr: &mut Expr,
        locals: &HashMap<String, Type>,
        return_ty: Option<&Type>,
        changed: &mut bool,
    ) {
        if let Expr::Case { scrutinee, arms } = expr {
            self.rewrite_expr(scrutinee, locals, return_ty, changed);
            self.rewrite_arms(scrutinee, arms, locals, return_ty, false, changed);
            return;
        }
        if let Expr::Try(t) = expr {
            let mut s_body = locals.clone();
            let body_ty = self.infer_block_tail(&t.body, locals);
            self.rewrite_block(&mut t.body, &mut s_body, return_ty, false, changed);
            if let Some((scrut, of_e)) = &mut t.of_matcher {
                let mut s_of = locals.clone();
                if let Some(bt) = body_ty {
                    s_of.insert(scrut.clone(), bt);
                }
                self.rewrite_expr(of_e, &s_of, return_ty, changed);
            }
            if let Some((scrut, has_trace, catch_e)) = &mut t.catch_matcher {
                let mut s_catch = locals.clone();
                let mut tup_args = vec![plain("atom"), plain("atom")];
                if *has_trace {
                    tup_args.push(plain("String"));
                }
                s_catch.insert(
                    scrut.clone(),
                    Type {
                        name: TUPLE_TYPE.into(),
                        arguments: tup_args,
                    },
                );
                self.rewrite_expr(catch_e, &s_catch, return_ty, changed);
            }
            let mut s_after = locals.clone();
            self.rewrite_block(&mut t.after_body, &mut s_after, return_ty, false, changed);
            return;
        }
        crate::ast_walk::children(expr, &mut |child| {
            self.rewrite_expr(child, locals, return_ty, changed);
        });
    }

    fn rewrite_function(&self, f: &mut Function, extra_locals: Option<&HashMap<String, Type>>) -> bool {
        if !f.type_params.is_empty() {
            return false;
        }
        let mut locals: HashMap<String, Type> = f
            .params
            .iter()
            .map(|p| (p.name.clone(), p.ty.clone()))
            .collect();
        if let Some(extra) = extra_locals {
            for (k, v) in extra {
                locals.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        let mut changed = false;
        self.rewrite_block(&mut f.body, &mut locals, f.output.as_ref(), f.output.is_some(), &mut changed);
        changed
    }
}

fn block_has_candidate(stmts: &[Statement]) -> bool {
    stmts.iter().any(|s| match s {
        Statement::Let { ty: None, value, .. }
            if untyped_nonneg_int(value).is_some()
                || matches!(unwrap_groups(value), Expr::Array(_)) =>
        {
            true
        }
        Statement::Let { value, .. }
        | Statement::Expr(value)
        | Statement::Return(Some(value)) => expr_has_candidate(value),
        Statement::Block(inner) => block_has_candidate(inner),
        Statement::If {
            condition,
            then_body,
            else_body,
        } => {
            expr_has_candidate(condition)
                || block_has_candidate(then_body)
                || block_has_candidate(else_body)
        }
        Statement::While { condition, body } => {
            expr_has_candidate(condition) || block_has_candidate(body)
        }
        Statement::For { iterable, body, .. } => {
            expr_has_candidate(iterable) || block_has_candidate(body)
        }
        Statement::Match { scrutinee, arms } => {
            expr_has_candidate(scrutinee) || arms.iter().any(|a| block_has_candidate(&a.body))
        }
        Statement::Return(None) | Statement::Break | Statement::Continue => false,
    })
}

fn expr_has_candidate(expr: &Expr) -> bool {
    match expr {
        Expr::Case { scrutinee, arms } => {
            expr_has_candidate(scrutinee) || arms.iter().any(|a| block_has_candidate(&a.body))
        }
        Expr::Try(t) => {
            block_has_candidate(&t.body)
                || t.of_matcher.as_ref().is_some_and(|(_, e)| expr_has_candidate(e))
                || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| expr_has_candidate(e))
                || block_has_candidate(&t.after_body)
        }
        Expr::Group(inner)
        | Expr::Unary { operand: inner, .. }
        | Expr::Field { base: inner, .. }
        | Expr::Typed { expression: inner, .. } => expr_has_candidate(inner),
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            expr_has_candidate(left) || expr_has_candidate(right)
        }
        Expr::Slice { base, start, end } => {
            expr_has_candidate(base)
                || start.as_deref().is_some_and(expr_has_candidate)
                || end.as_deref().is_some_and(expr_has_candidate)
        }
        Expr::Call { callee, arguments } => {
            expr_has_candidate(callee) || arguments.iter().any(expr_has_candidate)
        }
        Expr::Record { fields, .. } => fields.iter().any(|(_, v)| expr_has_candidate(v)),
        Expr::Array(items) | Expr::BinaryLiteral(items) => items.iter().any(expr_has_candidate),
        Expr::MapLiteral(entries) => entries
            .iter()
            .any(|(k, v)| expr_has_candidate(k) || expr_has_candidate(v)),
        Expr::Comprehension { output, qualifiers } => {
            qualifiers.iter().any(|q| match q {
                Qualifier::Generate { iterable, .. }
                | Qualifier::BinaryGenerate { iterable, .. }
                | Qualifier::MapGenerate { iterable, .. } => expr_has_candidate(iterable),
                Qualifier::Filter(c) => expr_has_candidate(c),
            }) || match output {
                ComprehensionOutput::List(e) => expr_has_candidate(e),
                ComprehensionOutput::Binary(es) => es.iter().any(expr_has_candidate),
                ComprehensionOutput::Map { key, value } => {
                    expr_has_candidate(key) || expr_has_candidate(value)
                }
            }
        }
        _ => false,
    }
}

pub fn program_has_candidates(program: &Program) -> bool {
    program.items.iter().any(|item| match item {
        Item::Function(f) => f.type_params.is_empty() && block_has_candidate(&f.body),
        Item::Actor(a) => {
            a.type_params.is_empty() && a.handlers.iter().any(|h| block_has_candidate(&h.body))
        }
    })
}

/// Normalize unannotated integer and array/Vec local bindings in `program`.
/// Returns `Some(updated_program)` only when at least one binding was promoted,
/// avoiding allocations on programs with nothing to promote.
pub fn normalize_program(program: &Program) -> Option<Program> {
    if !program_has_candidates(program) {
        return None;
    }
    let env = Env::from_program(program);
    let mut cloned = program.clone();
    let mut any_changed = false;
    for item in &mut cloned.items {
        match item {
            Item::Function(f) => {
                if block_has_candidate(&f.body) {
                    any_changed |= env.rewrite_function(f, None);
                }
            }
            Item::Actor(a) if a.type_params.is_empty() => {
                for h in &mut a.handlers {
                    if block_has_candidate(&h.body) {
                        any_changed |= env.rewrite_function(h, None);
                    }
                }
            }
            Item::Actor(_) => {}
        }
    }
    any_changed.then_some(cloned)
}
