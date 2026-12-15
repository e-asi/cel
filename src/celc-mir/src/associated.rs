//! Dependent associated types are resolved before ordinary layout/ownership.
use super::*;
pub(crate) fn projection(name: &str) -> Option<(&str, &str)> {
    let (owner, item) = name.split_once("::")?;
    (symbol(owner) && symbol(item)).then_some((owner, item))
}
impl Registry {
    pub fn valid_bound(&self, bound: Option<&str>) -> bool {
        let Some(bound) = bound else { return true };
        celc_parser::bounds::parse(bound).is_ok_and(|parts| {
            parts.iter().all(|b| {
                if matches!(b.name.as_str(), "Scalar" | "Integer" | "Bool") {
                    return b.equalities.is_empty();
                }
                self.contains(&b.name)
                    && b.equalities
                        .iter()
                        .all(|e| self.association_owner(Some(&b.name), &e.name).is_ok())
            })
        })
    }
    pub(super) fn association_owner<'a>(
        &'a self,
        bound: Option<&str>,
        item: &str,
    ) -> Result<&'a str> {
        let mut found = None;
        let mut owners = HashSet::new();
        for constraint in super::requirements::constraints(bound)? {
            let name = constraint.name;
            for t in self.hierarchy(&name)? {
                if t.associated_types.iter().any(|a| a.name == item)
                    && owners.insert(t.name.as_str())
                    && found.replace(t.name.as_str()).is_some() {
                        return fail(format!(
                            "ambiguous associated type {item} in multiple constraints"
                        ));
                    }
            }
        }
        found.ok_or_else(|| {
            Error(format!(
                "associated type {item} is not declared by its owner's constraints"
            ))
        })
    }
    pub fn validate_projections(
        &self,
        ty: &Type,
        params: &[String],
        bounds: &[Option<String>],
        self_trait: Option<&str>,
    ) -> Result<()> {
        if let Some((owner, item)) = projection(&ty.name) {
            if !ty.arguments.is_empty() {
                return fail("associated types cannot have type arguments");
            }
            let bound = if owner == "Self" && self_trait.is_some() {
                self_trait
            } else {
                params
                    .iter()
                    .position(|p| p == owner)
                    .and_then(|i| bounds.get(i))
                    .and_then(|b| b.as_deref())
            };
            self.association_owner(bound, item)?;
            return Ok(());
        }
        for child in &ty.arguments {
            self.validate_projections(child, params, bounds, self_trait)?;
        }
        Ok(())
    }
    pub(super) fn selected_associated(
        &self,
        i: &ImplDecl,
        ty: &Type,
        item: &str,
        active: &mut HashSet<String>,
    ) -> Result<Type> {
        let ty_str = type_name(ty)?;
        let key = format!("assoc:{}:{ty_str}:{item}", i.trait_name);
        if !active.insert(key.clone()) {
            return fail("recursive associated type");
        }
        let result = (|| -> Result<Type> {
        let definition = i
            .associated_types
            .iter()
            .find(|a| a.name == item)
            .ok_or_else(|| Error(format!("missing associated type {item}")))?;
        let vars = i.type_params.iter().cloned().collect();
        let mut bindings = HashMap::new();
        bind_formal(&i.for_type, &ty_str, &vars, &mut bindings)?;
        bindings.insert("Self".into(), ty_str);
        fn resolve(
            r: &Registry,
            t: &Type,
            i: &ImplDecl,
            ty: &Type,
            b: &HashMap<String, String>,
            active: &mut HashSet<String>,
            depth: usize,
        ) -> Result<Type> {
            if depth > crate::sum_layout::max_type_depth() {
                return fail("associated type nesting exceeds configured depth budget");
            }
            if let Some((owner, item)) = projection(&t.name) {
                if !t.arguments.is_empty() {
                    return fail("associated types cannot have type arguments");
                }
                if owner == "Self" {
                    if i.associated_types.iter().any(|a| a.name == item) {
                        return r.selected_associated(i, ty, item, active);
                    }
                    let declaring = r.association_owner(Some(&i.trait_name), item)?;
                    return r.associated(declaring, ty, item, active);
                }
                let base = concrete(
                    b.get(owner)
                        .ok_or_else(|| Error("unresolved associated type owner".into()))?,
                )?;
                let bound = i
                    .type_params
                    .iter()
                    .position(|p| p == owner)
                    .and_then(|j| i.type_bounds[j].as_deref());
                let trait_name = r.association_owner(bound, item)?;
                return r.associated(trait_name, &base, item, active);
            }
            if let Some(value) = b.get(&t.name) {
                return concrete(value);
            }
            Ok(Type {
                name: t.name.clone(),
                arguments: t
                    .arguments
                    .iter()
                    .map(|a| resolve(r, a, i, ty, b, active, depth + 1))
                    .collect::<Result<_>>()?,
            })
        }
        resolve(self, &definition.ty, i, ty, &bindings, active, 0)
        })();
        active.remove(&key);
        result
    }
    pub(super) fn associated(
        &self,
        trait_name: &str,
        ty: &Type,
        item: &str,
        active: &mut HashSet<String>,
    ) -> Result<Type> {
        let declaring = self.association_owner(Some(trait_name), item)?;
        let i = self.select(declaring, ty, active)?;
        self.selected_associated(i, ty, item, active)
    }
    pub(super) fn check_associated_bounds(
        &self,
        trait_name: &str,
        ty: &Type,
        i: &ImplDecl,
        active: &mut HashSet<String>,
    ) -> Result<()> {
        let ty_str = type_name(ty)?;
        let key = format!("contract:{trait_name}:{ty_str}");
        if !active.insert(key.clone()) {
            return Ok(());
        }
        let outcome = (|| -> Result<()> {
            let declaration = self
                .traits
                .iter()
                .find(|t| t.name == trait_name)
                .ok_or_else(|| Error(format!("unknown trait {trait_name}")))?;
            let mut bindings = HashMap::from([("Self".into(), ty_str.clone())]);
            for a in &declaration.associated_types {
                bindings.insert(
                    format!("Self::{}", a.name),
                    type_name(&self.selected_associated(i, ty, &a.name, active)?)?,
                );
            }
            for item in self.associated_names(trait_name)? {
                let item_key = format!("Self::{item}");
                if bindings.contains_key(&item_key) {
                    continue;
                }
                if let Ok(owner) = self.association_owner(Some(trait_name), &item) {
                    bindings.insert(item_key, type_name(&self.associated(owner, ty, &item, active)?)?);
                }
            }
            let parents =
                super::requirements::substitute_bound(declaration.supertraits.as_deref(), &bindings)?;
            let prerequisite = format!("prerequisite:{trait_name}:{ty_str}");
            if parents.is_some() {
                active.insert(prerequisite.clone());
            }
            let parent_res = self.bound_inner(parents.as_deref(), ty, active);
            active.remove(&prerequisite);
            parent_res?;
            for p in &declaration.where_clause {
                let subject = substitute(&p.ty, &bindings)?;
                let bound = super::requirements::substitute_bound(Some(&p.bound), &bindings)?;
                self.bound_inner(bound.as_deref(), &subject, active)?;
            }
            for a in &declaration.associated_types {
                let concrete = self.selected_associated(i, ty, &a.name, active)?;
                let bound = super::requirements::substitute_bound(a.bound.as_deref(), &bindings)?;
                self.bound_inner(bound.as_deref(), &concrete, active)?;
            }
            Ok(())
        })();
        active.remove(&key);
        outcome
    }
    /// Add checked dependent substitutions after an owner's type is inferred.
    /// Equal result hints constrain the projection but never infer its owner.
    pub fn extend_bindings(
        &self,
        params: &[String],
        bounds: &[Option<String>],
        bindings: &mut HashMap<String, String>,
    ) -> Result<()> {
        self.infer_bindings(params, bounds, &[], bindings)
    }
    pub(super) fn extend_inner(
        &self,
        params: &[String],
        bounds: &[Option<String>],
        bindings: &mut HashMap<String, String>,
        active: &mut HashSet<String>,
    ) -> Result<()> {
        for (param, bound) in params.iter().zip(bounds) {
            let Some(value) = bindings.get(param).cloned() else {
                continue;
            };
            let ty = concrete(&value)?;
            for c in super::requirements::constraints(bound.as_deref())? {
                self.bound_inner(Some(&c.name), &ty, active)?;
            }
            let mut items = HashSet::new();
            for c in super::requirements::constraints(bound.as_deref())? {
                let name = c.name;
                if self.contains(&name) {
                    items.extend(self.associated_names(&name)?);
                }
            }
            for item in items {
                let key = format!("{param}::{item}");
                let owner = match self.association_owner(bound.as_deref(), &item) {
                    Ok(t) => t,
                    Err(e) => {
                        if bindings.contains_key(&key) {
                            return Err(e);
                        }
                        continue;
                    }
                };
                let actual = type_name(&self.associated(owner, &ty, &item, active)?)?;
                if bindings.get(&key).is_some_and(|old| old != &actual) {
                    return fail(format!(
                        "associated type {key} does not match its implementation"
                    ));
                }
                bindings.insert(key, actual);
            }
        }
        Ok(())
    }
}
/// Expand Self projections symbolically while lifting a generic impl. Generic
/// owners retain their projections until concrete specialization supplies them.
pub(super) fn impl_bindings(i: &ImplDecl) -> Result<HashMap<String, String>> {
    fn resolve(t: &Type, i: &ImplDecl, active: &mut HashSet<String>, depth: usize) -> Result<Type> {
        if depth > crate::sum_layout::max_type_depth() {
            return fail("associated type nesting exceeds configured depth budget");
        }
        if t.name == "Self" && t.arguments.is_empty() {
            return Ok(i.for_type.clone());
        }
        if let Some(("Self", item)) = projection(&t.name) {
            if !t.arguments.is_empty() || !active.insert(item.into()) {
                return fail("recursive associated type definition");
            }
            let Some(definition) = i.associated_types.iter().find(|a| a.name == item) else {
                active.remove(item);
                return Ok(t.clone());
            };
            let result = resolve(&definition.ty, i, active, depth + 1);
            active.remove(item);
            return result;
        }
        Ok(Type {
            name: t.name.clone(),
            arguments: t
                .arguments
                .iter()
                .map(|a| resolve(a, i, active, depth + 1))
                .collect::<Result<_>>()?,
        })
    }
    let mut b = HashMap::from([("Self".into(), type_name(&i.for_type)?)]);
    for a in &i.associated_types {
        let ty = resolve(
            &Type {
                name: format!("Self::{}", a.name),
                arguments: vec![],
            },
            i,
            &mut HashSet::new(),
            0,
        )?;
        b.insert(format!("Self::{}", a.name), type_name(&ty)?);
    }
    Ok(b)
}
