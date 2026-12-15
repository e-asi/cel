//! Static, coherent trait selection for one closed compilation unit.
use super::monomorphize::*;
use std::collections::{HashMap, HashSet};
use celc_parser::{Function, ImplDecl, Item, Program, TraitDecl, Type, TypeDecl};
#[path = "associated.rs"]
mod associated;
#[path = "requirements.rs"]
mod requirements;
#[path = "supertraits.rs"]
mod supertraits;
#[path = "inherent.rs"]
mod inherent;
pub(crate) use associated::projection;
#[derive(Clone, Default)]
pub struct Registry {
    traits: Vec<TraitDecl>,
    implementations: Vec<ImplDecl>,
    inherent: Vec<ImplDecl>,
}
fn uses(t: &Type, n: &str) -> bool {
    t.name == n || t.arguments.iter().any(|t| uses(t, n))
}
fn method_name(i: &ImplDecl, method: &str) -> Result<String> {
    let ty = Type {
        name: format!(
            "t{}_{}_m{}_{}",
            i.trait_name.len(),
            i.trait_name,
            method.len(),
            method
        ),
        arguments: vec![i.for_type.clone()],
    };
    Ok(format!(
        "__cel_trait_impl_{}",
        nominal::instance_name(&ty)?.trim_start_matches("__cel_instance_")
    ))
}
pub fn needed(p: &Program) -> bool {
    !p.traits.is_empty()
        || !p.impls.is_empty()
        || p.items.iter().any(|i| match i {
            Item::Function(f) => !f.where_clause.is_empty(),
            Item::Actor(a) => !a.where_clause.is_empty(),
        })
        || p.types.iter().any(|d| match d {
            TypeDecl::Struct(s) => !s.where_clause.is_empty(),
            TypeDecl::Enum(e) => !e.where_clause.is_empty(),
        })
}
impl Registry {
    pub(crate) fn declarations(&self) -> (Vec<TraitDecl>, Vec<ImplDecl>) {
        (self.traits.clone(), self.implementations.clone())
    }
    pub fn from_program(p: &Program) -> Self {
        Self {
            traits: p.traits.clone(),
            implementations: p.impls.iter().filter(|i| !i.is_inherent()).cloned().collect(),
            inherent: p.impls.iter().filter(|i| i.is_inherent()).cloned().collect(),
        }
    }
    pub fn contains(&self, name: &str) -> bool {
        self.traits.iter().any(|t| t.name == name)
    }
    pub fn method(&self, qualified: &str) -> Result<Option<(String, Function)>> {
        let Some((owner, name)) = qualified.rsplit_once("::") else {
            return Ok(None);
        };
        let Some(decl) = self.method_owner(owner, name)? else {
            return Ok(None);
        };
        Ok(Some((
            decl.name.clone(),
            decl.methods
                .iter()
                .find(|m| m.function.name == name)
                .unwrap()
                .function
                .clone(),
        )))
    }
    fn select(
        &self,
        trait_name: &str,
        ty: &Type,
        active: &mut HashSet<String>,
    ) -> Result<&ImplDecl> {
        let ty_str = type_name(ty)?;
        let key = format!("{trait_name}:{ty_str}");
        if !active.insert(key.clone()) {
            return fail("recursive trait requirement");
        }
        let outcome = (|| -> Result<&ImplDecl> {
            let mut found = None;
            for i in self
                .implementations
                .iter()
                .filter(|i| i.trait_name == trait_name)
            {
                let vars = i.type_params.iter().cloned().collect();
                let mut b = HashMap::new();
                if bind_formal(&i.for_type, &ty_str, &vars, &mut b).is_err() {
                    continue;
                }
                b.insert("Self".into(), ty_str.clone());
                let mut assoc_ok = true;
                for a in &i.associated_types {
                    match self
                        .selected_associated(i, ty, &a.name, active)
                        .and_then(|t| type_name(&t))
                    {
                        Ok(resolved) => {
                            b.insert(format!("Self::{}", a.name), resolved);
                        }
                        Err(_) => {
                            assoc_ok = false;
                            break;
                        }
                    }
                }
                if !assoc_ok {
                    continue;
                }
                if self
                    .finish_inner(&i.type_params, &i.type_bounds, &i.where_clause, &mut b, active)
                    .is_err()
                {
                    continue;
                }
                if found.replace(i).is_some() {
                    return fail("ambiguous trait implementation");
                }
            }
            found.ok_or_else(|| Error(format!("{ty_str} does not implement {trait_name}")))
        })();
        active.remove(&key);
        outcome
    }
    fn bound_inner(
        &self,
        bound: Option<&str>,
        ty: &Type,
        active: &mut HashSet<String>,
    ) -> Result<()> {
        for c in requirements::constraints(bound)? {
            match c.name.as_str() {
                "Integer" | "Scalar" | "Bool" => {
                    if !c.equalities.is_empty() || !bound_allows(Some(&c.name), &type_name(ty)?) {
                        return fail(format!("type {} violates {}", type_name(ty)?, c.name));
                    }
                }
                name => {
                    if !self.contains(name) {
                        return fail(format!("unknown trait {name}"));
                    }
                    let contract = format!("contract:{name}:{}", type_name(ty)?);
                    if active.contains(&contract)
                        && active.contains(&format!("prerequisite:{name}:{}", type_name(ty)?))
                    {
                        return fail("recursive supertrait prerequisite proof");
                    }
                    if !active.contains(&contract) {
                        let implementation = self.select(name, ty, active)?;
                        self.check_associated_bounds(name, ty, implementation, active)?;
                    }
                }
            }
            for eq in c.equalities {
                let actual = self.associated(&c.name, ty, &eq.name, active)?;
                if type_name(&actual)? != type_name(&eq.ty)? {
                    return fail(format!(
                        "associated equality {}::{} mismatch: expected {}, got {}",
                        c.name,
                        eq.name,
                        type_name(&eq.ty)?,
                        type_name(&actual)?
                    ));
                }
            }
        }
        Ok(())
    }
    pub fn check_bound(&self, bound: Option<&str>, ty: &Type) -> Result<()> {
        self.bound_inner(bound, ty, &mut HashSet::new())
    }
    pub fn target(&self, qualified: &str, ty: &Type) -> Result<String> {
        let (owner, method) = qualified
            .rsplit_once("::")
            .ok_or_else(|| Error("trait method must be qualified".into()))?;
        let (declaring, _) = self
            .method(qualified)?
            .ok_or_else(|| Error("unknown trait method".into()))?;
        self.check_bound(Some(owner), ty)?;
        method_name(self.select(&declaring, ty, &mut HashSet::new())?, method)
    }
}
fn overlaps(a: &ImplDecl, b: &ImplDecl) -> bool {
    fn rename(t: &Type, vars: &[String], prefix: &str) -> Type {
        Type {
            name: if vars.contains(&t.name) {
                format!("{prefix}{}", t.name)
            } else {
                t.name.clone()
            },
            arguments: t
                .arguments
                .iter()
                .map(|t| rename(t, vars, prefix))
                .collect(),
        }
    }
    fn resolve(t: &Type, bs: &HashMap<String, Type>, fuel: usize) -> Type {
        if fuel == 0 {
            return t.clone();
        }
        if let Some(t) = bs.get(&t.name) {
            return resolve(t, bs, fuel - 1);
        }
        Type {
            name: t.name.clone(),
            arguments: t
                .arguments
                .iter()
                .map(|t| resolve(t, bs, fuel - 1))
                .collect(),
        }
    }
    fn unify(a: &Type, b: &Type, vars: &HashSet<String>, bs: &mut HashMap<String, Type>) -> bool {
        let a = resolve(a, bs, 32);
        let b = resolve(b, bs, 32);
        if a == b {
            return true;
        }
        if vars.contains(&a.name) && a.arguments.is_empty() {
            if uses(&b, &a.name) {
                return false;
            }
            bs.insert(a.name, b);
            return true;
        }
        if vars.contains(&b.name) && b.arguments.is_empty() {
            return unify(&b, &a, vars, bs);
        }
        a.name == b.name
            && a.arguments.len() == b.arguments.len()
            && a.arguments
                .iter()
                .zip(&b.arguments)
                .all(|(a, b)| unify(a, b, vars, bs))
    }
    let canonical = |t: &Type| {
        type_name(t)
            .ok()
            .and_then(|n| concrete(&n).ok())
            .unwrap_or_else(|| t.clone())
    };
    let av = rename(&canonical(&a.for_type), &a.type_params, "__a_");
    let bv = rename(&canonical(&b.for_type), &b.type_params, "__b_");
    let vars = a
        .type_params
        .iter()
        .map(|n| format!("__a_{n}"))
        .chain(b.type_params.iter().map(|n| format!("__b_{n}")))
        .collect();
    unify(&av, &bv, &vars, &mut HashMap::new())
}
pub fn lower(p: &Program) -> Result<Program> {
    let registry = Registry::from_program(p);
    registry.validate_hierarchy(p)?;
    let mut names = HashSet::new();
    for t in &p.traits {
        if !names.insert(t.name.clone())
            || t.name == "Self"
            || matches!(t.name.as_str(), "Integer" | "Scalar" | "Bool")
            || builtin_type_name(&t.name)
            || p.items.iter().any(|i| match i {
                Item::Function(f) => f.name == t.name,
                Item::Actor(a) => a.name == t.name,
            })
            || p.types.iter().any(|d| match d {
                TypeDecl::Struct(s) => s.name == t.name,
                TypeDecl::Enum(e) => e.name == t.name,
            })
        {
            return fail("duplicate or reserved trait name");
        }
        for m in &t.methods {
            if !m.function.params.iter().any(|p| uses(&p.ty, "Self"))
                && !m.function.output.as_ref().is_some_and(|t| uses(t, "Self"))
            {
                return fail("trait method must expose Self in parameters or result");
            }
            let mut method_scope = vec!["Self".to_string()];
            method_scope.extend(m.function.type_params.iter().cloned());
            for ty in m
                .function
                .params
                .iter()
                .map(|p| &p.ty)
                .chain(m.function.output.iter())
            {
                nominal::validate_signature_type(ty, &method_scope, p)?;
                registry.validate_projections(ty, &m.function.type_params, &m.function.type_bounds, Some(&t.name))?;
            }
        }
        let mut members = HashSet::new();
        for a in &t.associated_types {
            if !symbol(&a.name)
                || a.name == "Self"
                || !members.insert(&a.name)
                || !registry.valid_bound(a.bound.as_deref())
            {
                return fail("invalid, duplicate or unknown associated type constraint");
            }
            let scope = ["Self".into()];
            let bs = [Some(t.name.clone())];
            registry.validate_requirements(&scope, &bs, &[], p)?;
            for c in requirements::constraints(a.bound.as_deref())? {
                for eq in c.equalities {
                    nominal::validate_signature_type(&eq.ty, &scope, p)?;
                    registry.validate_projections(&eq.ty, &[], &[], Some(&t.name))?;
                }
            }
        }
    }
    for (index, i) in p.impls.iter().enumerate() {
        if i.is_inherent() { continue; }
        let t = p
            .traits
            .iter()
            .find(|t| t.name == i.trait_name)
            .ok_or_else(|| Error(format!("unknown impl trait {}", i.trait_name)))?;
        nominal::validate_signature_type(&i.for_type, &i.type_params, p)?;
        let mut scope_params = i.type_params.clone();
        scope_params.push("Self".into());
        let mut scope_bounds = i.type_bounds.clone();
        scope_bounds.push(Some(i.trait_name.clone()));
        registry.validate_requirements(&scope_params, &scope_bounds, &i.where_clause, p)?;
        if i.type_params.len() != i.type_bounds.len() || i.type_params.len() > 8 {
            return fail("invalid impl type parameters");
        }
        let mut params = HashSet::new();
        for (n, bound) in i.type_params.iter().zip(&i.type_bounds) {
            if !symbol(n)
                || builtin_type_name(n)
                || n == "Self"
                || !params.insert(n)
                || !uses(&i.for_type, n)
            {
                return fail("impl parameters must be distinct and occur in its target");
            }
            if !registry.valid_bound(bound.as_deref()) {
                return fail("unknown impl generic constraint");
            }
        }
        if p.impls[..index]
            .iter()
            .any(|old| old.trait_name == i.trait_name && overlaps(old, i))
        {
            return fail("overlapping trait implementations are not allowed");
        }
        for m in &i.methods {
            if !t.methods.iter().any(|tm| tm.function.name == m.name) {
                return fail(format!("extra impl method {}", m.name));
            }
        }
        let mut seen = HashSet::new();
        let mut scope = i.type_params.clone();
        scope.push("Self".into());
        for a in &i.associated_types {
            if !seen.insert(&a.name) || !t.associated_types.iter().any(|d| d.name == a.name) {
                return fail("duplicate or extra associated type definition");
            }
            nominal::validate_signature_type(&a.ty, &scope, p)?;
            registry.validate_projections(
                &a.ty,
                &i.type_params,
                &i.type_bounds,
                Some(&i.trait_name),
            )?;
        }
        if seen.len() != t.associated_types.len() {
            return fail("impl is missing an associated type definition");
        }
        associated::impl_bindings(i)?;
        if i.type_params.is_empty() {
            registry.check_bound(Some(&i.trait_name), &i.for_type)?;
        }
    }
    let mut result = p.clone();
    for i in &registry.implementations {
        let t = p.traits.iter().find(|t| t.name == i.trait_name).unwrap();
        if t.methods.is_empty() {
            continue;
        }
        let b = registry.inherited_bindings(i)?;
        for tm in &t.methods {
            let mut expected = tm.function.clone();
            for p in &mut expected.params {
                p.ty = substitute(&p.ty, &b)?;
            }
            expected.output = expected
                .output
                .as_ref()
                .map(|t| substitute(t, &b))
                .transpose()?;
            let mut method = if let Some(f) = i.methods.iter().find(|m| m.name == tm.function.name)
            {
                f.clone()
            } else if tm.has_default {
                tm.function.clone()
            } else {
                return fail(format!(
                    "impl {} is missing {}",
                    i.trait_name, tm.function.name
                ));
            };
            if method.type_params.len() != tm.function.type_params.len() {
                return fail(format!(
                    "impl method {} generic parameter count does not match its trait signature",
                    method.name
                ));
            }
            for mp in &method.type_params {
                if i.type_params.contains(mp) || mp == "Self" {
                    return fail(format!(
                        "impl method {} generic parameter {} shadows impl scope",
                        method.name, mp
                    ));
                }
            }
            if !method.type_params.is_empty() {
                let mut rename = b.clone();
                for (tp, mp) in tm.function.type_params.iter().zip(&method.type_params) {
                    rename.insert(tp.clone(), mp.clone());
                }
                for p in &mut expected.params {
                    p.ty = substitute(&p.ty, &rename)?;
                }
                expected.output = expected
                    .output
                    .as_ref()
                    .map(|t| substitute(t, &rename))
                    .transpose()?;
            }
            for p in &mut method.params {
                p.ty = substitute(&p.ty, &b)?;
            }
            method.output = method
                .output
                .as_ref()
                .map(|t| substitute(t, &b))
                .transpose()?;
            if method
                .params
                .iter()
                .map(|p| type_name(&p.ty))
                .collect::<Result<Vec<_>>>()?
                != expected
                    .params
                    .iter()
                    .map(|p| type_name(&p.ty))
                    .collect::<Result<Vec<_>>>()?
                || method.output.as_ref().map(type_name).transpose()?
                    != expected.output.as_ref().map(type_name).transpose()?
            {
                return fail(format!(
                    "impl method {} does not match its trait signature",
                    method.name
                ));
            }
            nominal::substitute_body(&mut method.body, &b)?;
            method.name = method_name(i, &tm.function.name)?;
            let own_type_params = std::mem::take(&mut method.type_params);
            let own_type_bounds = std::mem::take(&mut method.type_bounds);
            method.type_params = i.type_params.clone();
            method.type_params.extend(own_type_params);
            method.type_bounds = i
                .type_bounds
                .iter()
                .map(|v| requirements::substitute_bound(v.as_deref(), &b))
                .collect::<Result<_>>()?;
            registry.add_implicit_self_bound(i, &mut method.type_bounds)?;
            for v in &own_type_bounds {
                method.type_bounds.push(requirements::substitute_bound(v.as_deref(), &b)?);
            }
            let own_where = std::mem::take(&mut method.where_clause);
            method.where_clause = i
                .where_clause
                .iter()
                .chain(own_where.iter())
                .map(|v| {
                    Ok(celc_parser::WherePredicate {
                        ty: substitute(&v.ty, &b)?,
                        bound: requirements::substitute_bound(Some(&v.bound), &b)?.unwrap(),
                    })
                })
                .collect::<Result<_>>()?;
            method.public = false;
            result.items.push(Item::Function(method));
        }
    }
    registry.lower_inherent(&mut result)?;
    Ok(result)
}
