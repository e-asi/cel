//! Inherent instance methods share ordinary function specialization and ABI.
use super::*;

impl Registry {
    pub(crate) fn has_inherent(&self) -> bool {
        !self.inherent.is_empty()
    }

    fn inherent_method(&self, receiver: &str, name: &str)
        -> Option<(&ImplDecl, &Function, HashMap<String, String>)> {
        let receiver_type = concrete(receiver).ok()?;
        for declaration in self.inherent.iter().filter(|i| i.for_type.name == receiver_type.name) {
            let Some(method) = declaration.methods.iter().find(|method| method.name == name) else {
                continue;
            };
            let variables = declaration.type_params.iter().cloned().collect();
            let mut bindings = HashMap::new();
            if bind_formal(&declaration.for_type, receiver, &variables, &mut bindings).is_ok() {
                bindings.insert("Self".into(), receiver.into());
                return Some((declaration, method, bindings));
            }
        }
        None
    }

    pub(crate) fn inherent_return(&self, receiver: &str, name: &str) -> Option<String> {
        let (_, method, bindings) = self.inherent_method(receiver, name)?;
        type_name(&substitute(method.output.as_ref()?, &bindings).ok()?).ok()
    }

    pub(crate) fn inherent_target(&self, receiver: &str, name: &str) -> Result<Option<String>> {
        self.inherent_method(receiver, name)
            .map(|(declaration, _, _)| method_name(declaration, name))
            .transpose()
    }

    pub(super) fn lower_inherent(&self, program: &mut Program) -> Result<()> {
        for (index, declaration) in self.inherent.iter().enumerate() {
            let owner = &declaration.for_type;
            if nominal::parameters(&owner.name, &program.types).is_none() {
                return fail(format!("inherent impl target {} must be a struct or enum", owner.name));
            }
            nominal::validate_signature_type(owner, &declaration.type_params, program)?;
            let owner_name = type_name(owner)?;
            if declaration.type_params.iter().any(|name| !uses(owner, name)) {
                return fail("inherent impl type parameters must occur in its target");
            }
            let self_binding = HashMap::from([("Self".into(), owner_name.clone())]);
            let mut seen_methods = HashSet::new();
            for method in &declaration.methods {
                if !seen_methods.insert(method.name.as_str()) || self.inherent[..index].iter().any(|other| {
                    other.methods.iter().any(|old| old.name == method.name)
                        && overlaps(other, declaration)
                }) {
                    return fail(format!("duplicate inherent method {} for {owner_name}", method.name));
                }
                let mut function = method.clone();
                for parameter in &mut function.params {
                    parameter.ty = substitute(&parameter.ty, &self_binding)?;
                }
                if function.params.first().map(|parameter| type_name(&parameter.ty)).transpose()?
                    != Some(owner_name.clone())
                {
                    return fail(format!("inherent method {} needs a first parameter of type Self ({owner_name})", method.name));
                }
                function.output = function.output.as_ref().map(|ty| substitute(ty, &self_binding)).transpose()?;
                nominal::substitute_body(&mut function.body, &self_binding)?;
                function.name = method_name(declaration, &method.name)?;
                let mut merged_params = declaration.type_params.clone();
                let mut merged_bounds: Vec<Option<String>> = declaration.type_bounds.iter()
                    .map(|bound| requirements::substitute_bound(bound.as_deref(), &self_binding))
                    .collect::<Result<_>>()?;
                for (mp, mb) in method.type_params.iter().zip(method.type_bounds.iter().chain(std::iter::repeat(&None))) {
                    if !merged_params.contains(mp) {
                        merged_params.push(mp.clone());
                        merged_bounds.push(requirements::substitute_bound(mb.as_deref(), &self_binding)?);
                    }
                }
                let merged_where: Vec<celc_parser::WherePredicate> = declaration.where_clause.iter().chain(method.where_clause.iter()).map(|predicate| {
                    Ok(celc_parser::WherePredicate {
                        ty: substitute(&predicate.ty, &self_binding)?,
                        bound: requirements::substitute_bound(Some(&predicate.bound), &self_binding)?.unwrap(),
                    })
                }).collect::<Result<_>>()?;
                function.type_params = merged_params;
                function.type_bounds = merged_bounds;
                function.where_clause = merged_where;
                function.public = false;
                program.items.push(Item::Function(function));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_and_overlapping_instance_methods() {
        for (source, diagnostic) in [
            ("struct Point { x: u64 } impl Point { get(): u64 -> 7. }", "first parameter"),
            ("struct Point { x: u64 } impl Point { get(self: u64): u64 -> self. }", "first parameter"),
            ("impl u64 { get(self): u64 -> self. }", "must be a struct or enum"),
            ("struct Point { x: u64 } impl Point { get(self): u64 -> self.x. }
              impl Point { get(self): u64 -> self.x. }", "duplicate inherent method"),
            ("struct Point<T> { x: T } impl<T> Point<T> { get(self): T -> self.x. }
              impl Point<u64> { get(self): u64 -> self.x. }", "duplicate inherent method"),
        ] {
            let program = celc_parser::parse(source).unwrap();
            let error = specialize(&program).unwrap_err();
            assert!(error.0.contains(diagnostic), "unexpected diagnostic for {source}: {error:?}");
        }
    }
}
