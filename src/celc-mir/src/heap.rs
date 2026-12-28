use super::*;
use celc_parser::{Parameter, StructDecl};
pub const PREFIX: &str = "__cel_heap_";
pub const FIELD: &str = "__cel_heap_bytes";
pub fn operation(n: &str) -> bool {
    matches!(n, "heap_new" | "heap_unbox" | "own_new" | "own_unbox")
}
pub fn owned_operation(n: &str) -> bool {
    matches!(n, "own_new" | "own_unbox")
}
pub fn helper(t: &Type, unpack: bool) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}_{}",
        if unpack { "unbox" } else { "new" },
        nominal::instance_name(t)?.trim_start_matches("__cel_instance_")
    ))
}
pub fn needed(p: &Program) -> bool {
    fn ty(t: &Type) -> bool {
        matches!(t.name.as_str(), "Heap" | "Owned") || t.arguments.iter().any(ty)
    }
    fn expr(e: &Expr) -> bool {
        match e {
            Expr::Case { scrutinee, arms } => expr(scrutinee) || arms.iter().any(|arm| body(&arm.body)),
            Expr::Try(t) => {
                body(&t.body)
                    || t.of_matcher.as_ref().is_some_and(|(_, e)| expr(e))
                    || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| expr(e))
                    || body(&t.after_body)
            }
            Expr::Typed { ty: t, expression } => ty(t) || expr(expression),
            Expr::Call { callee, arguments } => {
                matches!(callee.as_ref(),Expr::Variable(n)if operation(n))
                    || expr(callee)
                    || arguments.iter().any(expr)
            }
            Expr::Group(e) | Expr::Unary { operand: e, .. } | Expr::Field { base: e, .. } => {
                expr(e)
            }
            Expr::Binary { left, right, .. }
            | Expr::Index {
                base: left,
                index: right,
            } => expr(left) || expr(right),
            Expr::Record { fields, .. } => fields.iter().any(|(_, e)| expr(e)),
            Expr::Array(v) => v.iter().any(expr),
            Expr::Slice { base, start, end } => {
                expr(base) || start.iter().chain(end).any(|e| expr(e))
            }
            _ => celc_parser::comprehension::children(e)
                .into_iter()
                .any(expr),
        }
    }
    fn body(b: &[Statement]) -> bool {
        b.iter().any(|s| match s {
            Statement::Let { ty: t, value, .. } => t.as_ref().is_some_and(ty) || expr(value),
            Statement::Expr(e) | Statement::Return(Some(e)) => expr(e),
            Statement::Block(b) => body(b),
            Statement::While { condition, body: b } => expr(condition) || body(b),
            Statement::For {
                iterable, body: b, ..
            } => expr(iterable) || body(b),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => expr(condition) || body(then_body) || body(else_body),
            Statement::Match { scrutinee, arms } => {
                expr(scrutinee) || arms.iter().any(|a| body(&a.body))
            }
            _ => false,
        })
    }
    fn function(f: &Function) -> bool {
        operation(&f.name)
            || f.params.iter().any(|p| ty(&p.ty))
            || f.output.as_ref().is_some_and(ty)
            || body(&f.body)
    }
    p.types.iter().any(|d| match d {
        TypeDecl::Struct(s) => s.fields.iter().any(|p| ty(&p.ty)),
        TypeDecl::Enum(e) => e
            .variants
            .iter()
            .any(|v| v.payload.as_ref().is_some_and(ty)),
    }) || p.items.iter().any(|i| match i {
        Item::Function(f) => function(f),
        Item::Actor(a) => {
            a.state.iter().any(|s| ty(&s.ty) || expr(&s.initial)) || a.handlers.iter().any(function)
        }
    }) || p
        .impls
        .iter()
        .any(|i| ty(&i.for_type) || i.methods.iter().any(function))
}
/// Includes the reachable recursive schema so saved cells cannot silently adopt
/// a different payload schema with an identical outer byte carrier.
pub fn identity(t: &Type, p: &Program) -> Result<String> {
    fn visit(t: &Type, p: &Program, seen: &mut HashSet<String>, depth: usize) -> Result<String> {
        let _ = depth;
        if matches!(
            t.name.as_str(),
            "Fn" | "Shared"
                | "ActorRef"
                | "MonitorRef"
                | "ChildRef"
                | "RemoteRef"
                | "RequestRef"
                | "RemoteMonitorRef"
                | "Ref"
        ) || ["__cel_local_", "__cel_shared_", "__cel_fn_", "__cel_callable_"]
            .iter()
            .any(|s| t.name.starts_with(s))
        {
            return fail(
                "Heap payloads are data-only; capabilities and callbacks must stay outside Heap",
            );
        }
        let key = type_name(t)?;
        if !seen.insert(key.clone()) {
            return Ok(format!("ref({key})"));
        }
        if let Some(d) = p.types.iter().find(|d| match d {
            TypeDecl::Struct(s) => s.name == t.name,
            TypeDecl::Enum(e) => e.name == t.name,
        }) {
            let params = match d {
                TypeDecl::Struct(s) => &s.type_params,
                TypeDecl::Enum(e) => &e.type_params,
            };
            if params.len() != t.arguments.len() {
                return fail("Heap nominal payload type arity mismatch");
            }
            let mut bindings = params
                .iter()
                .zip(&t.arguments)
                .map(|(n, t)| Ok((n.clone(), type_name(t)?)))
                .collect::<Result<HashMap<_, _>>>()?;
            let bounds = match d { TypeDecl::Struct(s)=>&s.type_bounds,TypeDecl::Enum(e)=>&e.type_bounds };
            crate::traits::Registry::from_program(p).finish_requirements(params,bounds,nominal::predicates(d),&mut bindings)?;
            let members = match d {
                TypeDecl::Struct(s) => s
                    .fields
                    .iter()
                    .map(|f| {
                        Ok(format!(
                            "{}={}",
                            f.name,
                            visit(&substitute(&f.ty, &bindings)?, p, seen, depth + 1)?
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
                TypeDecl::Enum(e) => e
                    .variants
                    .iter()
                    .map(|v| {
                        Ok(format!(
                            "{}={}",
                            v.name,
                            if let Some(t) = &v.payload {
                                visit(&substitute(t, &bindings)?, p, seen, depth + 1)?
                            } else {
                                "unit".into()
                            }
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
            };
            return Ok(format!("{key}:{members:?}"));
        }
        if !matches!(
            t.name.as_str(),
            "Heap"
                | "Owned"
                | "Vec"
                | "Map"
                | "Array"
                | "Slice"
                | "Result"
                | "Option"
                | "Json"
                | "String"
                | "string"
                | "Text"
                | "Binary"
                | "atom"
                | "char"
                | "i64"
                | "u64"
                | "bool"
                | celc_parser::TUPLE_TYPE
        ) && celc_parser::narrow::NarrowInt::from_name(&t.name).is_none()
          && celc_parser::wide::WideInt::from_name(&t.name).is_none()
          && celc_parser::float::FloatKind::from_name(&t.name).is_none()
          && t.name.parse::<usize>().is_err()
        {
            return fail(format!("unknown Heap payload type {}", t.name));
        }
        Ok(format!(
            "{key}:{:?}",
            t.arguments
                .iter()
                .map(|t| visit(t, p, seen, depth + 1))
                .collect::<Result<Vec<_>>>()?
        ))
    }
    let descriptor = visit(t, p, &mut HashSet::new(), 0)?;
    let mut a = 0xcbf29ce484222325u64;
    let mut b = 0x84222325cbf29ce4u64;
    for byte in descriptor.bytes() {
        a = (a ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        b = (b ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    Ok(format!("{PREFIX}{a:016x}{b:016x}"))
}
/// Distinct carrier namespace for `Owned<T>`; the payload schema hash is
/// identical to `Heap<T>` but the two must never share a carrier struct.
pub fn owned_identity(t: &Type, p: &Program) -> Result<String> {
    Ok(format!("__cel_owned_{}", &identity(t, p)?[PREFIX.len()..]))
}
pub fn carrier(name: String) -> TypeDecl {
    TypeDecl::Struct(StructDecl {
        name,
        type_params: vec![],
        type_bounds: vec![],where_clause:vec![],
        public: false,
        fields: vec![Parameter {
            name: FIELD.into(),
            ty: typ("Binary"),
        }],
    })
}
/// An `Owned<T>` handle is a plain integer, not a heap-owned byte buffer.
/// Keeping it out of `contains_heap()` removes reference-count traffic from
/// every aggregate that links through it, while real Text/Vec values keep
/// their retain/release management.
pub fn owned_carrier(name: String) -> TypeDecl {
    TypeDecl::Struct(StructDecl {
        name,
        type_params: vec![],
        type_bounds: vec![],where_clause:vec![],
        public: false,
        fields: vec![Parameter {
            name: FIELD.into(),
            ty: typ("u64"),
        }],
    })
}

pub(super) fn codec_functions(kind: &str, name: &str, ty: &Type, types: &[TypeDecl]) -> Result<[Item; 2]> {
    let shape = crate::sum_layout::ValueShape::parse_with_defs(ty, types).map_err(|error| Error(error.0))?;
    let codec = crate::heap_codec::codec_name(kind, &shape).map_err(Error)?;
    let (param_ty, out_ty, placeholder) = match kind {
        "to_json" => (ty.clone(), typ("String"), Expr::String(String::new())),
        "from_json" => (
            typ("String"),
            Type { name: "Result".into(), arguments: vec![ty.clone(), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        "to_term" => (ty.clone(), typ("Binary"), Expr::BinaryLiteral(Vec::new())),
        "from_term" => (
            typ("Binary"),
            Type { name: "Result".into(), arguments: vec![ty.clone(), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        "uct_encode" => (
            ty.clone(),
            Type { name: "Result".into(), arguments: vec![typ("Binary"), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        "uct_decode" | "uct_decode_default" => (
            typ("Binary"),
            Type { name: "Result".into(), arguments: vec![ty.clone(), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        "term_eq" => (
            ty.clone(),
            typ("bool"),
            Expr::Boolean(false),
        ),
        "iolist_size" => (
            ty.clone(),
            Type { name: "Result".into(), arguments: vec![typ("u64"), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        "iolist_to_binary" => (
            ty.clone(),
            Type { name: "Result".into(), arguments: vec![typ("Binary"), typ("String")] },
            Expr::Call { callee: Box::new(Expr::Variable("Err".into())), arguments: vec![Expr::String(String::new())] },
        ),
        _ => return fail("unknown codec kind"),
    };
    let params = if kind == "uct_decode" {
        vec![
            Parameter { name: "value".into(), ty: param_ty },
            Parameter { name: "allowed".into(), ty: Type { name: "Vec".into(), arguments: vec![typ("atom")] } },
        ]
    } else if kind == "term_eq" {
        vec![
            Parameter { name: "left".into(), ty: param_ty.clone() },
            Parameter { name: "right".into(), ty: param_ty },
        ]
    } else {
        vec![Parameter { name: "value".into(), ty: param_ty }]
    };
    let forward_args = params.iter().map(|p| Expr::Variable(p.name.clone())).collect();
    let function = |name: String, value: Expr| Item::Function(Function {
        name, type_params: Vec::new(), type_bounds: Vec::new(), where_clause: Vec::new(),
        is_async: false, public: false, message_id: None,
        params: params.clone(), output: Some(out_ty.clone()), body: vec![Statement::Return(Some(value))],
    });
    Ok([
        function(codec.clone(), placeholder),
        function(name.into(), Expr::Call {
            callee: Box::new(Expr::Variable(codec)),
            arguments: forward_args,
        }),
    ])
}

pub(super) fn match_functions(name: &str, ty: &Type, lists: &[String], types: &[TypeDecl]) -> Result<[Item; 2]> {
    let shape = crate::sum_layout::ValueShape::parse_with_defs(ty, types).map_err(|error| Error(error.0))?;
    let codec = crate::heap_codec::match_name(&shape, lists).map_err(Error)?;
    let params = ["left", "right"].map(|name| Parameter { name: name.into(), ty: ty.clone() }).to_vec();
    let function = |name: String, value: Expr| Item::Function(Function {
        name, type_params: Vec::new(), type_bounds: Vec::new(), where_clause: Vec::new(),
        is_async: false, public: false, message_id: None,
        params: params.clone(), output: Some(typ("bool")), body: vec![Statement::Return(Some(value))],
    });
    Ok([
        function(codec.clone(), Expr::Boolean(false)),
        function(name.into(), Expr::Call {
            callee: Box::new(Expr::Variable(codec)), arguments: params.iter().map(|p| Expr::Variable(p.name.clone())).collect(),
        }),
    ])
}
pub fn functions(
    source: &Type,
    carrier: &Type,
    payload: &Type,
    defs: &[TypeDecl],
) -> Result<Vec<Item>> {
    let shape =
        crate::sum_layout::ValueShape::parse_with_defs(payload, defs).map_err(|e| Error(e.0))?;
    let mut output = vec![];
    let result = |t: Type| Type {
        name: "Result".into(),
        arguments: vec![t, typ("String")],
    };
    let call = |name: String, arguments: Vec<Expr>| Expr::Call {
        callee: Box::new(Expr::Variable(name)),
        arguments,
    };
    let function = |name: String, input: Type, out: Type, body: Vec<Statement>| {
        Item::Function(Function {
            name,
            type_params: vec![],
            type_bounds: vec![],where_clause:vec![],
            is_async: false,
            public: false,
            message_id: None,
            params: vec![Parameter {
                name: "value".into(),
                ty: input,
            }],
            output: Some(result(out)),
            body,
        })
    };
    for unpack in [false, true] {
        let name = if source.name == "Owned" {
            crate::heap_codec::owned_name(&shape, unpack)
        } else {
            crate::heap_codec::name(&shape, unpack)
        }
        .map_err(Error)?;
        let handle = if source.name == "Owned" { typ("u64") } else { typ("Binary") };
        let input = if unpack { handle.clone() } else { payload.clone() };
        let out = if unpack { payload.clone() } else { handle.clone() };
        output.push(function(
            name.clone(),
            input,
            out,
            vec![Statement::Return(Some(call(
                "Err".into(),
                vec![Expr::String("compiler-owned Heap codec".into())],
            )))],
        ));
        let value = Expr::Variable("value".into());
        let body = if unpack {
            vec![Statement::Return(Some(call(
                name,
                vec![Expr::Field {
                    base: Box::new(value),
                    name: FIELD.into(),
                }],
            )))]
        } else {
            vec![
                Statement::Let {
                    name: "bytes".into(),
                    ty: Some(handle),
                    value: Expr::Unary {
                        operator: "try".into(),
                        operand: Box::new(call(name, vec![value])),
                    },
                },
                Statement::Return(Some(call(
                    "Ok".into(),
                    vec![Expr::Record {
                        name: carrier.name.clone(),
                        fields: vec![(FIELD.into(), Expr::Variable("bytes".into()))],
                    }],
                ))),
            ]
        };
        output.push(function(
            helper(source, unpack)?,
            if unpack {
                carrier.clone()
            } else {
                payload.clone()
            },
            if unpack {
                payload.clone()
            } else {
                carrier.clone()
            },
            body,
        ));
    }
    Ok(output)
}

/// The ABI carries the argument shape and each reachable heap payload layout.
/// Heap links stay finite, including links back to the root of a recursive type.
pub(super) fn format_functions(name: &str, ty: &Type, heaps: &[(Type, Type, Type)],
    identities: &HashMap<String,String>, defs: &[TypeDecl]) -> Result<[Item; 2]> {
    use crate::sum_layout::ValueShape as S;
    let shape = |t| S::parse_with_defs(t, defs).map_err(|e| Error(e.0));
    let mut fields = vec![("args".to_string(), shape(ty)?)];
    let mut lists = Vec::new();
    let mut seen = HashSet::new();
    let mut index = 0;
    while index < fields.len() {
        let mut pending = vec![&fields[index].1];
        let mut extra = Vec::new();
        while let Some(item) = pending.pop() {
            match item {
                S::Struct { name, fields } => {
                    if seen.insert(name.clone()) {
                        if let Some((_, _, payload)) = heaps.iter().find(|(src, carrier, _)| src.name == "Heap" && carrier.name == *name) {
                            extra.push((name.clone(), shape(payload)?));
                        }
                        pending.extend(fields.iter().map(|(_, s)| s));
                    }
                }
                S::Enum { name, variants } => {
                    if identities.get(name).is_some_and(|t| t.starts_with(&format!("{}<", list_patterns::LINKED_LIST))) {
                        lists.push(name.clone());
                    }
                    pending.extend(variants.iter().filter_map(|(_, s)| s.as_ref()));
                }
                S::Array(s, _) | S::Slice(s) | S::Option(s) | S::Vector(s) | S::Map(s) => pending.push(s),
                S::Result(ok, err) => { pending.push(ok); pending.push(err); }
                _ => {}
            }
        }
        fields.extend(extra);
        index += 1;
    }
    let schema = S::Struct { name: "FormatArguments".into(), fields };
    let codec = crate::heap_codec::format_name(&schema, &lists).map_err(Error)?;
    let params = vec![Parameter { name: "pattern".into(), ty: typ("String") }, Parameter { name: "args".into(), ty: ty.clone() }];
    let function = |name: String, value| Item::Function(Function { name, type_params: vec![], type_bounds: vec![],
        where_clause: vec![], is_async: false, public: false, message_id: None, params: params.clone(),
        output: Some(typ("String")), body: vec![Statement::Return(Some(value))] });
    Ok([function(codec.clone(), Expr::String(String::new())), function(name.into(), Expr::Call {
        callee: Box::new(Expr::Variable(codec)), arguments: params.iter().map(|p| Expr::Variable(p.name.clone())).collect() })])
}
