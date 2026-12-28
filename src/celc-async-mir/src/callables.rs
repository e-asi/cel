//! Closed-world, typed named-function values. Defunctionalization happens
//! before effect inference, so selected targets use the ordinary implicit
//! suspension and native continuation protocol. No code pointer enters a frame.
use crate::control::hints::{child, plain, Hints};
use crate::{fail, Error, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use celc_parser::{
    self as ast, Expr, Function, Item, Parameter, Program, Statement, Type, TypeDecl, VOID_TYPE,
};

const PREFIX: &str = "__cel_callable_";
#[path = "callable_registry.rs"]
mod registry;
pub use registry::{prepare_registered, Prepared, Registry};
fn bare(e: &Expr) -> &Expr {
    if let Expr::Group(e) = e {
        bare(e)
    } else {
        e
    }
}
fn key(t: &Type) -> String {
    format!(
        "{}<{}>",
        match t.name.as_str() {
            "string" | "Text" => "String",
            // Keep the existing identity of callable layouts in stored state.
            VOID_TYPE => "unit",
            name => name,
        },
        t.arguments.iter().map(key).collect::<Vec<_>>().join(",")
    )
}
fn signature(f: &Function) -> Type {
    Type {
        name: "Fn".into(),
        arguments: f
            .params
            .iter()
            .map(|p| p.ty.clone())
            .chain(std::iter::once(
                f.output.clone().unwrap_or_else(|| plain(VOID_TYPE)),
            ))
            .collect(),
    }
}
fn concrete(t: &Type, parameters: &[String]) -> Result<()> {
    fn variable(t: &Type, parameters: &[String]) -> bool {
        parameters.contains(&t.name) || t.arguments.iter().any(|t| variable(t, parameters))
    }
    if t.name == "Fn" && variable(t, parameters) {
        return fail("Fn signatures must be concrete; use a concrete higher-order wrapper before taking a function reference");
    }
    for t in &t.arguments {
        concrete(t, parameters)?;
    }
    Ok(())
}
fn identity(t: &Type) -> String {
    let hash = Sha256::digest(key(t).as_bytes());
    format!(
        "{PREFIX}{}",
        hash[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}
fn format_type(t: &Type) -> String {
    if t.arguments.is_empty() {
        t.name.clone()
    } else {
        format!(
            "{}<{}>",
            t.name,
            t.arguments.iter().map(format_type).collect::<Vec<_>>().join(", ")
        )
    }
}

pub(crate) fn resolve_function<'a>(
    p: &'a Program,
    name: &str,
    capture_count: usize,
    expected: Option<&Type>,
) -> Result<&'a Function> {
    if let Some(f) = p.items.iter().find_map(|i| match i {
        Item::Function(f) if f.name == name => Some(f),
        _ => None,
    }) {
        if !f.type_params.is_empty() {
            return fail("fn_ref of a generic template requires a concrete wrapper function");
        }
        return Ok(f);
    }

    let overload_prefix = format!("{name}__cel_arity_");
    let overloads: Vec<&'a Function> = p
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Function(f)
                if f.name.starts_with(&overload_prefix)
                    && !f.name[overload_prefix.len()..].is_empty()
                    && f.name[overload_prefix.len()..]
                        .bytes()
                        .all(|b| b.is_ascii_digit()) =>
            {
                Some(f)
            }
            _ => None,
        })
        .collect();
    if overloads.is_empty() {
        return Err(Error(format!(
            "fn_ref requires a declared named function: {name}"
        )));
    }
    let concrete_overloads: Vec<&'a Function> = overloads
        .into_iter()
        .filter(|f| f.type_params.is_empty())
        .collect();
    if concrete_overloads.is_empty() {
        return fail("fn_ref of a generic template requires a concrete wrapper function");
    }
    let eligible: Vec<&'a Function> = concrete_overloads
        .into_iter()
        .filter(|f| capture_count <= f.params.len())
        .collect();
    if eligible.is_empty() {
        return fail("fn_ref has more captures than the function has parameters");
    }

    let format_candidates = |cands: &[&Function]| -> String {
        cands
            .iter()
            .filter_map(|f| residual(f, capture_count).ok().map(|t| format_type(&t)))
            .collect::<Vec<_>>()
            .join(", ")
    };

    if let Some(exp) = expected.filter(|t| t.name == "Fn") {
        let exp_key = key(exp);
        let matched: Vec<&'a Function> = eligible
            .iter()
            .copied()
            .filter(|f| residual(f, capture_count).is_ok_and(|res| key(&res) == exp_key))
            .collect();
        return match matched.as_slice() {
            [single] => Ok(*single),
            [] => Err(Error(format!(
                "no overload of `{name}` matches expected callable type `{}` (candidates: {})",
                format_type(exp),
                format_candidates(&eligible)
            ))),
            _ => Err(Error(format!(
                "ambiguous overloaded fn_ref(`{name}`) for expected type `{}` (candidates: {})",
                format_type(exp),
                format_candidates(&matched)
            ))),
        };
    }

    if eligible.len() == 1 {
        return Ok(eligible[0]);
    }
    Err(Error(format!(
        "ambiguous overloaded fn_ref(`{name}`): candidates {}; add an explicit Fn<...> type annotation",
        format_candidates(&eligible)
    )))
}

fn callee_arg_types(
    p: &Program,
    callee: &Expr,
    arg_count: usize,
    expected: Option<&Type>,
) -> Vec<Option<Type>> {
    let Expr::Variable(name) = bare(callee) else {
        return vec![None; arg_count];
    };
    let arity_name = format!("{name}__cel_arity_{arg_count}");
    if let Some(f) = p.items.iter().find_map(|i| match i {
        Item::Function(f) if f.name == *name || f.name == arity_name => Some(f),
        _ => None,
    }) {
        return f.params.iter().map(|param| Some(param.ty.clone())).collect();
    }
    if let Some((owner, variant)) = name.rsplit_once("::") {
        if let Some(payload) = p.types.iter().find_map(|ty| match ty {
            TypeDecl::Enum(e) if e.name == owner => e
                .variants
                .iter()
                .find(|v| v.name == variant)
                .and_then(|v| v.payload.clone()),
            _ => None,
        }) {
            return vec![Some(payload)];
        }
    }
    match name.as_str() {
        "Some" | "Ok" => vec![child(expected, 0)],
        "Err" => vec![child(expected, 1)],
        "clone" => vec![expected.cloned()],
        _ => vec![None; arg_count],
    }
}

fn struct_field_type(p: &Program, struct_name: &str, field_name: &str) -> Option<Type> {
    p.types.iter().find_map(|ty| match ty {
        TypeDecl::Struct(s) if s.name == struct_name => s
            .fields
            .iter()
            .find(|f| f.name == field_name)
            .map(|f| f.ty.clone()),
        _ => None,
    })
}
#[derive(Clone)]
struct Target {
    name: String,
    captures: Vec<Type>,
    variant: String,
}
fn target_key(name: &str, count: usize) -> String {
    format!("{name}#{count}")
}
fn residual(f: &Function, count: usize) -> Result<Type> {
    if count > f.params.len() {
        return fail("fn_ref has more captures than the function has parameters");
    }
    let mut ty = signature(f);
    ty.arguments.drain(..count);
    Ok(ty)
}
#[derive(Clone, Default)]
struct Groups(BTreeMap<String, (Type, BTreeMap<String, Target>)>);
impl Groups {
    fn ty(&mut self, t: &Type) -> Result<()> {
        if t.name.starts_with(PREFIX) {
            return fail("callable compiler identifiers are reserved");
        }
        for arg in &t.arguments {
            self.ty(arg)?;
        }
        if t.name == "Fn" {
            let Some((output, parameters)) = t.arguments.split_last() else {
                return fail("Fn requires parameter types followed by a return type; Fn<void> has no parameters");
            };
            if parameters.iter().any(|ty| ty.name == VOID_TYPE) {
                return fail("void can only be used as a return type");
            }
            if output.name == VOID_TYPE && !output.arguments.is_empty() {
                return fail("void takes no type arguments");
            }
            self.0
                .entry(key(t))
                .or_insert_with(|| (t.clone(), BTreeMap::new()));
        }
        Ok(())
    }
    fn expr(&mut self, e: &Expr, p: &Program, expected: Option<&Type>, fn_output: Option<&Type>) -> Result<()> {
        if let Expr::Group(inner) = e {
            return self.expr(inner, p, expected, fn_output);
        }
        if let Expr::Case { scrutinee, arms } = e {
            self.expr(scrutinee, p, None, fn_output)?;
            for arm in arms {
                self.body(&arm.body, p, fn_output, expected)?;
            }
            return Ok(());
        }
        if let Expr::Try(t) = e {
            let body_exp = if t.of_matcher.is_some() { None } else { expected };
            self.body(&t.body, p, fn_output, body_exp)?;
            if let Some((_, of_e)) = &t.of_matcher {
                self.expr(of_e, p, expected, fn_output)?;
            }
            if let Some((_, _, catch_e)) = &t.catch_matcher {
                self.expr(catch_e, p, expected, fn_output)?;
            }
            self.body(&t.after_body, p, fn_output, None)?;
            return Ok(());
        }
        if let Expr::Call { callee, arguments } = e {
            if matches!(bare(callee), Expr::Variable(n) if n == "fn_ref") {
                let Some((target, captures)) = arguments.split_first() else {
                    return fail(
                        "fn_ref expects a named function followed by optional captured arguments",
                    );
                };
                let Expr::Variable(name) = bare(target) else {
                    return fail("fn_ref expects a named function, without calling it");
                };
                let f = resolve_function(p, name, captures.len(), expected)?;
                let ty = residual(f, captures.len())?;
                self.ty(&ty)?;
                let targets = &mut self.0.get_mut(&key(&ty)).unwrap().1;
                // Variant identity is derived from its target, never a pointer
                // or a traversal ordinal. Layout changes remain schema checked.
                let capture_tys = f.params[..captures.len()]
                    .iter()
                    .map(|p| p.ty.clone())
                    .collect::<Vec<_>>();
                let target_key = target_key(&f.name, capture_tys.len());
                let hash = Sha256::digest(
                    format!(
                        "{target_key}:{}",
                        capture_tys.iter().map(key).collect::<Vec<_>>().join(",")
                    )
                    .as_bytes(),
                );
                let variant = format!(
                    "Target{}",
                    hash[..10]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                );
                targets.insert(
                    target_key,
                    Target {
                        name: f.name.clone(),
                        captures: capture_tys.clone(),
                        variant,
                    },
                );
                for (i, cap) in captures.iter().enumerate() {
                    self.expr(cap, p, capture_tys.get(i), fn_output)?;
                }
                return Ok(());
            }
            self.expr(callee, p, None, fn_output)?;
            let arg_tys = callee_arg_types(p, callee, arguments.len(), expected);
            for (i, arg) in arguments.iter().enumerate() {
                let arg_exp = arg_tys.get(i).and_then(|t| t.as_ref());
                self.expr(arg, p, arg_exp, fn_output)?;
            }
            return Ok(());
        }
        if let Expr::Record { name, fields } = e {
            if name == ast::TUPLE_TYPE {
                let tuple_tys = expected
                    .filter(|t| t.name == ast::TUPLE_TYPE && t.arguments.len() == fields.len());
                for (i, (_, fexpr)) in fields.iter().enumerate() {
                    let fexp = tuple_tys.and_then(|t| t.arguments.get(i));
                    self.expr(fexpr, p, fexp, fn_output)?;
                }
            } else {
                for (fname, fexpr) in fields {
                    let fexp = struct_field_type(p, name, fname);
                    self.expr(fexpr, p, fexp.as_ref(), fn_output)?;
                }
            }
            return Ok(());
        }
        if let Expr::Array(values) = e {
            let elem_ty = expected
                .filter(|t| matches!(t.name.as_str(), "Array" | "Vec"))
                .and_then(|t| t.arguments.first());
            for v in values {
                self.expr(v, p, elem_ty, fn_output)?;
            }
            return Ok(());
        }
        if matches!(e, Expr::Variable(n) if n.starts_with(PREFIX)) {
            return fail("callable compiler identifiers are reserved");
        }
        for e in children(e) {
            self.expr(e, p, None, fn_output)?;
        }
        Ok(())
    }
    fn body(&mut self, body: &[Statement], p: &Program, fn_output: Option<&Type>, tail_expected: Option<&Type>) -> Result<()> {
        let last_idx = body.len().saturating_sub(1);
        for (idx, s) in body.iter().enumerate() {
            let is_last = idx == last_idx;
            match s {
                Statement::Let { name, ty, value } => {
                    reserved(name)?;
                    if let Some(t) = ty {
                        self.ty(t)?;
                    }
                    self.expr(value, p, ty.as_ref(), fn_output)?;
                }
                Statement::Return(Some(e)) => self.expr(e, p, fn_output, fn_output)?,
                Statement::Expr(e) => self.expr(e, p, if is_last { tail_expected } else { None }, fn_output)?,
                Statement::Block(b) => self.body(b, p, fn_output, if is_last { tail_expected } else { None })?,
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.expr(condition, p, None, fn_output)?;
                    let branch_exp = if is_last { tail_expected } else { None };
                    self.body(then_body, p, fn_output, branch_exp)?;
                    self.body(else_body, p, fn_output, branch_exp)?;
                }
                Statement::While { condition, body } => {
                    self.expr(condition, p, None, fn_output)?;
                    self.body(body, p, fn_output, None)?;
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    reserved(name)?;
                    self.expr(iterable, p, None, fn_output)?;
                    self.body(body, p, fn_output, None)?;
                }
                Statement::Match { scrutinee, arms } => {
                    self.expr(scrutinee, p, None, fn_output)?;
                    let arm_exp = if is_last { tail_expected } else { None };
                    for a in arms {
                        if let ast::Pattern::Variant {
                            binding: Some(n), ..
                        } = &a.pattern
                        {
                            reserved(n)?;
                        }
                        self.body(&a.body, p, fn_output, arm_exp)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn mapped(t: &Type) -> Type {
        if t.name == "Fn" {
            plain(&identity(t))
        } else {
            Type {
                name: t.name.clone(),
                arguments: t.arguments.iter().map(Groups::mapped).collect(),
            }
        }
    }
}
fn reserved(n: &str) -> Result<()> {
    if n.starts_with(PREFIX) || matches!(n, "Fn" | "fn_ref") {
        fail("reserved callable identifier")
    } else {
        Ok(())
    }
}
fn children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Call { callee, arguments } => {
            std::iter::once(callee.as_ref()).chain(arguments).collect()
        }
        Expr::Unary { operand, .. } | Expr::Group(operand) | Expr::Field { base: operand, .. } => {
            vec![operand]
        }
        Expr::Binary { left, right, .. }
        | Expr::Index {
            base: left,
            index: right,
        } => vec![left, right],
        Expr::Slice { base, start, end } => std::iter::once(base.as_ref())
            .chain(start.iter().chain(end).map(Box::as_ref))
            .collect(),
        Expr::Record { fields, .. } => fields.iter().map(|(_, v)| v).collect(),
        Expr::Array(v) => v.iter().collect(),
        _ => ast::comprehension::children(e),
    }
}
struct Rewrite<'a> {
    groups: &'a Groups,
    hints: Hints<'a>,
}
impl Rewrite<'_> {
    fn expr(&mut self, e: &Expr) -> Result<Expr> {
        self.expr_expected(e, None)
    }
    fn expr_expected(&mut self, e: &Expr, expected: Option<&Type>) -> Result<Expr> {
        if let Expr::Group(inner) = e {
            return Ok(Expr::Group(Box::new(self.expr_expected(inner, expected)?)));
        }
        if let Expr::Case { scrutinee, arms } = e {
            let ty = self.hints.ty(scrutinee, None);
            let scrutinee = Box::new(self.expr(scrutinee)?);
            return Ok(Expr::Case { scrutinee, arms: self.arms(arms, ty.as_ref(), expected)? });
        }
        if let Expr::Try(t) = e {
            let saved = self.hints.locals.clone();
            let new_body = if t.of_matcher.is_some() {
                self.body(&t.body, None)?
            } else {
                self.body(&t.body, expected)?
            };
            let body_ty = new_body.last().and_then(|st| match st {
                Statement::Expr(tail) => self.hints.ty(tail, None),
                _ => None,
            });
            self.hints.locals = saved.clone();
            let of_matcher = if let Some((scrut, of_e)) = &t.of_matcher {
                if let Some(bt) = body_ty {
                    self.hints.locals.insert(scrut.clone(), bt);
                }
                let rw = self.expr_expected(of_e, expected)?;
                self.hints.locals = saved.clone();
                Some((scrut.clone(), Box::new(rw)))
            } else {
                None
            };
            let catch_matcher = if let Some((c_scrut, ht, catch_e)) = &t.catch_matcher {
                let tup_ty = Type {
                    name: ast::TUPLE_TYPE.into(),
                    arguments: if *ht {
                        vec![crate::control::hints::plain("atom"), crate::control::hints::plain("atom"), crate::control::hints::plain("String")]
                    } else {
                        vec![crate::control::hints::plain("atom"), crate::control::hints::plain("atom")]
                    },
                };
                self.hints.locals.insert(c_scrut.clone(), tup_ty);
                let rw = self.expr_expected(catch_e, expected)?;
                self.hints.locals = saved.clone();
                Some((c_scrut.clone(), *ht, Box::new(rw)))
            } else {
                None
            };
            let new_after = self.body(&t.after_body, None)?;
            self.hints.locals = saved;
            return Ok(Expr::Try(Box::new(ast::TryCatchExpr {
                body: new_body,
                of_matcher,
                catch_matcher,
                after_body: new_after,
            })));
        }
        if let Expr::Call { callee, arguments } = e {
            if matches!(bare(callee), Expr::Variable(n) if n == "fn_ref") {
                let Expr::Variable(target) = bare(&arguments[0]) else {
                    unreachable!()
                };
                let f = resolve_function(self.hints.program, target, arguments.len() - 1, expected)?;
                let ty = residual(f, arguments.len() - 1)?;
                let target = &self.groups.0[&key(&ty)].1[&target_key(&f.name, arguments.len() - 1)];
                let variant = format!("{}::{}", identity(&ty), target.variant);
                if target.captures.is_empty() {
                    return Ok(Expr::Variable(variant));
                }
                let fields = arguments[1..]
                    .iter()
                    .enumerate()
                    .map(|(i, e)| Ok((format!("capture{i}"), self.expr_expected(e, target.captures.get(i))?)))
                    .collect::<Result<_>>()?;
                return Ok(Expr::Call {
                    callee: Box::new(Expr::Variable(variant)),
                    arguments: vec![Expr::Record {
                        name: format!("{}_{}_env", identity(&ty), target.variant),
                        fields,
                    }],
                });
            }
            let ty = self.hints.ty(callee, None);
            if let Some(ty) = ty.filter(|t| t.name == "Fn") {
                // Fn is reusable: invocation reads its immutable environment.
                // Creation still moves Owned captures; users clone explicitly
                // when the original source binding must remain available.
                let fn_arg_tys = ty.arguments.split_last().map(|(_, a)| a).unwrap_or(&[]);
                let mut values = vec![Expr::Call {
                    callee: Box::new(Expr::Variable("clone".into())),
                    arguments: vec![self.expr(callee)?],
                }];
                values.extend(
                    arguments
                        .iter()
                        .enumerate()
                        .map(|(i, e)| self.expr_expected(e, fn_arg_tys.get(i)))
                        .collect::<Result<Vec<_>>>()?,
                );
                return Ok(Expr::Call {
                    callee: Box::new(Expr::Variable(format!("{}_invoke", identity(&ty)))),
                    arguments: values,
                });
            }
            let arg_tys = callee_arg_types(self.hints.program, callee, arguments.len(), expected);
            return Ok(Expr::Call {
                callee: Box::new(self.expr(callee)?),
                arguments: arguments
                    .iter()
                    .enumerate()
                    .map(|(i, e)| self.expr_expected(e, arg_tys.get(i).and_then(|t| t.as_ref())))
                    .collect::<Result<_>>()?,
            });
        }
        if let Expr::Comprehension { output, qualifiers } = e {
            let old = self.hints.locals.clone();
            let mut rewritten = vec![];
            for q in qualifiers {
                rewritten.push(match q {
                    ast::Qualifier::Generate { name, iterable } => {
                        let ty = child(self.hints.ty(iterable, None).as_ref(), 0);
                        let iterable = self.expr(iterable)?;
                        if let Some(t) = ty {
                            self.hints.locals.insert(name.clone(), t);
                        }
                        ast::Qualifier::Generate {
                            name: name.clone(),
                            iterable,
                        }
                    }
                    ast::Qualifier::BinaryGenerate { name, iterable } => {
                        let iterable = self.expr(iterable)?;
                        self.hints.locals.insert(name.clone(), plain("u64"));
                        ast::Qualifier::BinaryGenerate {
                            name: name.clone(),
                            iterable,
                        }
                    }
                    ast::Qualifier::MapGenerate {
                        key,
                        value,
                        iterable,
                    } => {
                        let ty = self.hints.ty(iterable, None);
                        let iterable = self.expr(iterable)?;
                        if let Some(t) = child(ty.as_ref(), 0) {
                            self.hints.locals.insert(key.clone(), t);
                        }
                        if let Some(t) = child(ty.as_ref(), 1) {
                            self.hints.locals.insert(value.clone(), t);
                        }
                        ast::Qualifier::MapGenerate {
                            key: key.clone(),
                            value: value.clone(),
                            iterable,
                        }
                    }
                    ast::Qualifier::Filter(e) => ast::Qualifier::Filter(self.expr(e)?),
                });
            }
            let output = match output {
                ast::ComprehensionOutput::List(e) => {
                    ast::ComprehensionOutput::List(Box::new(self.expr(e)?))
                }
                ast::ComprehensionOutput::Map { key, value } => ast::ComprehensionOutput::Map {
                    key: Box::new(self.expr(key)?),
                    value: Box::new(self.expr(value)?),
                },
                ast::ComprehensionOutput::Binary(v) => ast::ComprehensionOutput::Binary(
                    v.iter().map(|e| self.expr(e)).collect::<Result<_>>()?,
                ),
            };
            self.hints.locals = old;
            return Ok(Expr::Comprehension {
                output,
                qualifiers: rewritten,
            });
        }
        if let Some(e) = ast::comprehension::map_children(e, &mut |e| self.expr(e)) {
            return e;
        }
        Ok(match e {
            Expr::Unary { operator, operand } => Expr::Unary {
                operator: operator.clone(),
                operand: Box::new(self.expr(operand)?),
            },
            Expr::Binary {
                operator,
                left,
                right,
            } => Expr::Binary {
                operator: operator.clone(),
                left: Box::new(self.expr(left)?),
                right: Box::new(self.expr(right)?),
            },
            Expr::Group(e) => Expr::Group(Box::new(self.expr(e)?)),
            Expr::Field { base, name } => Expr::Field {
                base: Box::new(self.expr(base)?),
                name: name.clone(),
            },
            Expr::Index { base, index } => Expr::Index {
                base: Box::new(self.expr(base)?),
                index: Box::new(self.expr(index)?),
            },
            Expr::Slice { base, start, end } => Expr::Slice {
                base: Box::new(self.expr(base)?),
                start: start
                    .as_ref()
                    .map(|e| self.expr(e).map(Box::new))
                    .transpose()?,
                end: end
                    .as_ref()
                    .map(|e| self.expr(e).map(Box::new))
                    .transpose()?,
            },
            Expr::Array(v) => {
                let elem_ty = expected
                    .filter(|t| matches!(t.name.as_str(), "Array" | "Vec"))
                    .and_then(|t| t.arguments.first());
                Expr::Array(
                    v.iter()
                        .map(|e| self.expr_expected(e, elem_ty))
                        .collect::<Result<_>>()?,
                )
            }
            Expr::Record { name, fields } => {
                if name == ast::TUPLE_TYPE {
                    let tuple_tys = expected
                        .filter(|t| t.name == ast::TUPLE_TYPE && t.arguments.len() == fields.len());
                    Expr::Record {
                        name: name.clone(),
                        fields: fields
                            .iter()
                            .enumerate()
                            .map(|(i, (n, e))| {
                                Ok((
                                    n.clone(),
                                    self.expr_expected(e, tuple_tys.and_then(|t| t.arguments.get(i)))?,
                                ))
                            })
                            .collect::<Result<_>>()?,
                    }
                } else {
                    Expr::Record {
                        name: name.clone(),
                        fields: fields
                            .iter()
                            .map(|(n, e)| {
                                let fexp = struct_field_type(self.hints.program, name, n);
                                Ok((n.clone(), self.expr_expected(e, fexp.as_ref())?))
                            })
                            .collect::<Result<_>>()?,
                    }
                }
            }
            _ => e.clone(),
        })
    }
    fn scoped(&mut self, b: &[Statement], tail_expected: Option<&Type>) -> Result<Vec<Statement>> {
        let old = self.hints.locals.clone();
        let result = self.body(b, tail_expected);
        self.hints.locals = old;
        result
    }
    fn body(&mut self, b: &[Statement], tail_expected: Option<&Type>) -> Result<Vec<Statement>> {
        let last_idx = b.len().saturating_sub(1);
        b.iter()
            .enumerate()
            .map(|(idx, s)| {
                let is_last = idx == last_idx;
                Ok(match s {
                    Statement::Let { name, ty, value } => {
                        let inferred = ty.clone().or_else(|| self.hints.ty(value, None));
                        let value = self.expr_expected(value, ty.as_ref())?;
                        if let Some(t) = &inferred {
                            self.hints.locals.insert(name.clone(), t.clone());
                        }
                        Statement::Let {
                            name: name.clone(),
                            ty: ty.as_ref().map(Groups::mapped),
                            value,
                        }
                    }
                    Statement::Return(e) => {
                        let ret_ty = self.hints.result.clone();
                        Statement::Return(
                            e.as_ref()
                                .map(|e| self.expr_expected(e, ret_ty.as_ref()))
                                .transpose()?,
                        )
                    }
                    Statement::Expr(e) => Statement::Expr(
                        self.expr_expected(e, if is_last { tail_expected } else { None })?,
                    ),
                    Statement::Block(b) => {
                        Statement::Block(self.scoped(b, if is_last { tail_expected } else { None })?)
                    }
                    Statement::If {
                        condition,
                        then_body,
                        else_body,
                    } => {
                        let branch_exp = if is_last { tail_expected } else { None };
                        Statement::If {
                            condition: self.expr(condition)?,
                            then_body: self.scoped(then_body, branch_exp)?,
                            else_body: self.scoped(else_body, branch_exp)?,
                        }
                    }
                    Statement::While { condition, body } => Statement::While {
                        condition: self.expr(condition)?,
                        body: self.scoped(body, None)?,
                    },
                    Statement::For {
                        name,
                        iterable,
                        body,
                    } => {
                        let ty = child(self.hints.ty(iterable, None).as_ref(), 0);
                        let iterable = self.expr(iterable)?;
                        let old = self.hints.locals.clone();
                        if let Some(t) = ty {
                            self.hints.locals.insert(name.clone(), t);
                        }
                        let body = self.body(body, None)?;
                        self.hints.locals = old;
                        Statement::For {
                            name: name.clone(),
                            iterable,
                            body,
                        }
                    }
                    Statement::Match { scrutinee, arms } => {
                        let ty = self.hints.ty(scrutinee, None);
                        let scrutinee = self.expr(scrutinee)?;
                        let arm_exp = if is_last { tail_expected } else { None };
                        Statement::Match {
                            scrutinee,
                            arms: self.arms(arms, ty.as_ref(), arm_exp)?,
                        }
                    }
                    _ => s.clone(),
                })
            })
            .collect()
    }
    fn arms(
        &mut self,
        arms: &[ast::MatchArm],
        ty: Option<&Type>,
        expected: Option<&Type>,
    ) -> Result<Vec<ast::MatchArm>> {
        let outer = self.hints.locals.clone();
        let mut result = Vec::with_capacity(arms.len());
        for arm in arms {
            self.hints.locals = outer.clone();
            if let Some(ty) = ty {
                if matches!(ty.name.as_str(), "Option" | "Result")
                    || self
                        .hints
                        .program
                        .types
                        .iter()
                        .any(|t| matches!(t, TypeDecl::Enum(e) if e.name == ty.name))
                {
                    if let Some(p) = crate::control::matching::binding(
                        ty,
                        &arm.pattern,
                        &self.hints.program.types,
                    )? {
                        self.hints.locals.insert(p.name, p.ty);
                    }
                }
            }
            result.push(ast::MatchArm {
                pattern: arm.pattern.clone(),
                body: self.body(&arm.body, expected)?,
            });
        }
        self.hints.locals = outer;
        Ok(result)
    }
    fn function(&mut self, f: &Function) -> Result<Function> {
        let actor_fields = std::mem::take(&mut self.hints.actor_fields);
        self.hints = Hints::new(self.hints.program, f);
        self.hints.actor_fields = actor_fields;
        let mut result = f.clone();
        result.body = self.body(&f.body, f.output.as_ref())?;
        for p in &mut result.params {
            p.ty = Groups::mapped(&p.ty);
        }
        result.output = f.output.as_ref().map(Groups::mapped);
        Ok(result)
    }
}
pub fn prepare(program: &Program) -> Result<Program> {
    Ok(prepare_registered(program, &Registry::default())?.program)
}

/// Prepare a closed synchronous program using the same function-value
/// lowering as managed execution, without a Shell session registry.
pub fn prepare_synchronous(program: &Program) -> Result<Program> {
    let (program, _, _) = lower(program, true)?;
    Ok(program)
}

fn lower(program: &Program, synchronous: bool) -> Result<(Program, Groups,celc_mir::monomorphize::nominal::Registry)> {
    let mut nominals=celc_mir::monomorphize::nominal::Registry::default();
    let specialized = if celc_mir::monomorphize::nominal::needed(program)||program.items.iter().any(|i| matches!(i,Item::Function(f)if !f.type_params.is_empty())){
        // Builtin declarations are inference metadata here. Real effect
        // lowering injects them later; no stub body is emitted or executed.
        let typed=crate::builtins::inject(program)?;
        let mut specialized=if celc_mir::monomorphize::nominal::needed(&typed){let(p,r)=celc_mir::monomorphize::nominal::prepare_registered(&typed).map_err(|e|Error(e.0))?;nominals=r;p}else{celc_mir::monomorphize::specialize(&typed).map_err(|e|Error(e.0))?};
        specialized.items.retain(|item|!matches!(item,Item::Function(f)if crate::builtins::is_builtin(&f.name)));
        Some(specialized)
    } else if synchronous {
        Some(celc_mir::monomorphize::specialize(program).map_err(|e| Error(e.0))?)
    } else {
        None
    };
    let program = specialized.as_ref().unwrap_or(program);
    let mut groups = Groups::default();
    for d in &program.types {
        match d {
            TypeDecl::Struct(s) => {
                reserved(&s.name)?;
                for p in &s.fields {
                    groups.ty(&p.ty)?;
                }
            }
            TypeDecl::Enum(e) => {
                reserved(&e.name)?;
                for v in &e.variants {
                    if let Some(t) = &v.payload {
                        groups.ty(t)?;
                    }
                }
            }
        }
    }
    for item in &program.items {
        let funcs = match item {
            Item::Function(f) => vec![f],
            Item::Actor(a) => {
                reserved(&a.name)?;
                for p in &a.params {
                    groups.ty(&p.ty)?;
                }
                for s in &a.state {
                    groups.ty(&s.ty)?;
                    groups.expr(&s.initial, program, Some(&s.ty), None)?;
                }
                for upgrade in &a.upgrades {
                    groups.body(&upgrade.body, program, None, None)?;
                }
                a.handlers.iter().collect()
            }
        };
        for f in funcs {
            reserved(&f.name)?;
            for p in &f.params {
                reserved(&p.name)?;
                concrete(&p.ty, &f.type_params)?;
                groups.ty(&p.ty)?;
            }
            if let Some(t) = &f.output {
                concrete(t, &f.type_params)?;
                groups.ty(t)?;
            }
            groups.body(&f.body, program, f.output.as_ref(), f.output.as_ref())?;
        }
    }
    if groups.0.is_empty() {
        return Ok((program.clone(), groups,nominals));
    }
    let dummy = Function {
        name: String::new(),
        params: vec![],
        output: None,
        body: vec![],
        type_params: vec![],
        type_bounds: vec![],where_clause:vec![],
        is_async: false,
        public: false,
        message_id: None,
    };
    let mut rewrite = Rewrite {
        groups: &groups,
        hints: Hints::new(program, &dummy),
    };
    let mut result = program.clone();
    for d in &mut result.types {
        match d {
            TypeDecl::Struct(s) => {
                for p in &mut s.fields {
                    p.ty = Groups::mapped(&p.ty);
                }
            }
            TypeDecl::Enum(e) => {
                for v in &mut e.variants {
                    v.payload = v.payload.as_ref().map(Groups::mapped);
                }
            }
        }
    }
    for item in &mut result.items {
        rewrite.hints.actor_fields.clear();
        match item {
            Item::Function(f) => *f = rewrite.function(f)?,
            Item::Actor(a) => {
                rewrite.hints.actor_fields = a
                    .state
                    .iter()
                    .map(|s| (s.name.clone(), s.ty.clone()))
                    .collect();
                for p in &mut a.params {
                    p.ty = Groups::mapped(&p.ty);
                }
                for s in &mut a.state {
                    s.initial = rewrite.expr_expected(&s.initial, Some(&s.ty))?;
                    s.ty = Groups::mapped(&s.ty);
                }
                for f in &mut a.handlers {
                    *f = rewrite.function(f)?;
                }
                for u in &mut a.upgrades {
                    u.body = rewrite.scoped(&u.body, None)?;
                }
            }
        }
    }
    for (ty, targets) in groups.0.values() {
        let name = identity(ty);
        let mapped = ty
            .arguments
            .iter()
            .map(Groups::mapped)
            .collect::<Vec<_>>();
        let (output, arguments) = mapped.split_last().unwrap();
        let output = (output.name != VOID_TYPE).then(|| output.clone());
        for target in targets.values() {
            if !target.captures.is_empty() {
                result.types.push(TypeDecl::Struct(ast::StructDecl {type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
                    name: format!("{name}_{}_env", target.variant),
                    public: false,
                    fields: target
                        .captures
                        .iter()
                        .enumerate()
                        .map(|(i, t)| Parameter {
                            name: format!("capture{i}"),
                            ty: Groups::mapped(t),
                        })
                        .collect(),
                }));
            }
        }
        result.types.push(TypeDecl::Enum(ast::EnumDecl {type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
            name: name.clone(),
            public: false,
            variants: if targets.is_empty() {
                vec![ast::EnumVariant {
                    name: "Unbound".into(),
                    payload: None,
                }]
            } else {
                targets
                    .values()
                    .map(|target| ast::EnumVariant {
                        name: target.variant.clone(),
                        payload: (!target.captures.is_empty())
                            .then(|| plain(&format!("{name}_{}_env", target.variant))),
                    })
                    .collect()
            },
        }));
        let mut params = vec![Parameter {
            name: "target".into(),
            ty: plain(&name),
        }];
        params.extend(arguments.iter().enumerate().map(|(i, t)| Parameter {
            name: format!("arg{i}"),
            ty: t.clone(),
        }));
        let mut arms = targets.values().map(|target| {
                let mut arguments = target
                    .captures
                    .iter()
                    .enumerate()
                    .map(|(i, _)| Expr::Call {
                        callee: Box::new(Expr::Variable("clone".into())),
                        arguments: vec![Expr::Field {
                            base: Box::new(Expr::Variable("environment".into())),
                            name: format!("capture{i}"),
                        }],
                    })
                    .collect::<Vec<_>>();
                arguments.extend(params[1..].iter().map(|p| Expr::Variable(p.name.clone())));
                let call = Expr::Call {
                    callee: Box::new(Expr::Variable(target.name.clone())),
                    arguments,
                };
                ast::MatchArm {
                    pattern: ast::Pattern::Variant {
                        name: format!("{name}::{}", target.variant),
                        binding: (!target.captures.is_empty()).then(|| "environment".into()),
                    },
                    body: if output.is_some() {
                        vec![Statement::Return(Some(call))]
                    } else {
                        vec![Statement::Expr(call), Statement::Return(None)]
                    },
                }
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            // A type may be declared before any value inhabits it (especially
            // in an interactive session). The private placeholder is never a
            // source constructor; a forged host value fails before invocation.
            let call = Expr::Call {
                callee: Box::new(Expr::Variable(format!("{name}_invoke"))),
                arguments: params
                    .iter()
                    .map(|p| Expr::Variable(p.name.clone()))
                    .collect(),
            };
            let mut body = vec![Statement::Expr(Expr::Call {
                callee: Box::new(Expr::Variable("assert".into())),
                arguments: vec![Expr::Boolean(false)],
            })];
            if output.is_some() {
                body.push(Statement::Return(Some(call)));
            } else {
                body.push(Statement::Expr(call));
                body.push(Statement::Return(None));
            }
            arms.push(ast::MatchArm {
                pattern: ast::Pattern::Variant {
                    name: format!("{name}::Unbound"),
                    binding: None,
                },
                body,
            });
        }
        result.items.push(Item::Function(Function {
            name: format!("{name}_invoke"),
            params,
            output,
            body: vec![Statement::Match {
                scrutinee: Expr::Variable("target".into()),
                arms,
            }],
            type_params: vec![],
            type_bounds: vec![],where_clause:vec![],
            is_async: false,
            public: false,
            message_id: None,
        }));
    }
    Ok((result, groups,nominals))
}
