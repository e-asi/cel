use super::*;
impl Parser<'_> {
    pub(super) fn trait_bounds(&mut self) -> Result<String, Diagnostic> {
        Ok(bounds::format(&self.constraint_list()?))
    }
    fn trait_method_output(&mut self, sig_after_params_end: usize) -> Result<Option<Type>, Diagnostic> {
        if self.eat(":") {
            return self.output_type();
        }
        let start = self.pos;
        let arrow_span = self.current().span.clone();
        if !self.eat("->") {
            return Ok(None);
        }
        // Look ahead for legacy `-> Type;` / `-> Type { ... }`. A default method with
        // no explicit output starts its body at `->`, e.g. `log() -> print("ok").`
        self.type_lookahead = Some(Vec::new());
        let output = self.output_type();
        let splits = self.type_lookahead.take().unwrap();
        if output.is_ok() && (self.at(";") || self.at("{") || self.at("begin") || self.at("where")) {
            if Self::is_migrating() {
                self.record_migration_edit(sig_after_params_end..arrow_span.end, ":");
                return output;
            }
            return self.fail("trait method return types use `: Type` (e.g. `method(v: Self): Ret.`), not `-> Type`");
        }
        for (index, token) in splits.into_iter().rev() {
            self.tokens[index] = token;
        }
        self.pos = start;
        Ok(None)
    }
    pub(super) fn trait_decl(&mut self) -> Result<TraitDecl, Diagnostic> {
        let name = self.name()?;
        let mut requirements = [if self.eat(":") {
            Some(self.trait_bounds()?)
        } else {
            None
        }];
        let where_clause = self.where_clause(&["Self".into()], &mut requirements)?;
        let supertraits = requirements[0].take();
        self.expect("{")?;
        let mut methods = Vec::new();
        let mut associated_types = Vec::new();
        let mut names = HashSet::new();
        while !self.at("}") && !self.eof() {
            if self.eat("type") {
                let name = self.name()?;
                if name == "Self" || !names.insert(name.clone()) {
                    return self.fail("duplicate or reserved associated type");
                }
                let bound = if self.eat(":") {
                    Some(self.trait_bounds()?)
                } else {
                    None
                };
                self.expect_decl_period("associated type declaration")?;
                associated_types.push(AssociatedType { name, bound });
                continue;
            }
            if self.at("fn") {
                if Self::is_migrating() {
                    self.eat_migrated_keyword("fn");
                } else {
                    return self.fail("trait methods do not use `fn`; write `name(params): Ret.` or `name(params): Ret -> body.`");
                }
            }
            let m_start = self.current().span.start;
            let method = self.name()?;
            let (mut m_type_params, mut m_type_bounds) = self.generic_params()?;
            let params = self.params()?;
            let sig_after_params_end = self.prev_token_end(m_start);
            let output = self.trait_method_output(sig_after_params_end)?;
            let m_where = self.where_clause(&m_type_params, &mut m_type_bounds)?;
            let previous = self.type_scope.clone();
            self.type_scope.push(("Self".into(), Some(name.clone())));
            self.type_scope
                .extend(m_type_params.iter().cloned().zip(m_type_bounds.iter().cloned()));
            let previous_where = self.where_scope.clone();
            self.where_scope.extend(where_clause.clone());
            self.where_scope.extend(m_where.clone());
            let (has_default, body) = if self.eat(".") {
                (false, Ok(vec![]))
            } else if self.at(";") {
                if Self::is_migrating() {
                    let semi = self.current().span.clone();
                    self.advance();
                    self.record_migration_edit(semi, ".");
                    (false, Ok(vec![]))
                } else {
                    (false, self.fail("abstract trait methods end with '.', not ';'"))
                }
            } else {
                let previous_function = self.macros.function.replace((method.clone(), params.len()));
                let tail = if output.is_some() { BlockTail::Return } else { BlockTail::Discard };
                let body = if self.eat("->") {
                    self.arrow_body(".", tail)
                } else if Self::is_migrating() && (self.at("{") || self.at("begin")) {
                    self.migrating_function_block_body(tail, ".")
                } else {
                    self.fail("expected '.' for abstract trait method or '->' for default trait method")
                };
                self.macros.function = previous_function;
                (true, body)
            };
            self.type_scope = previous;
            self.where_scope = previous_where;
            let body = body?;
            if !names.insert(method.clone()) {
                return self.fail("duplicate trait method");
            }
            methods.push(TraitMethod {
                has_default,
                function: Function {
                    name: method,
                    type_params: std::mem::take(&mut m_type_params),
                    type_bounds: m_type_bounds,
                    where_clause: m_where,
                    is_async: false,
                    public: true,
                    message_id: None,
                    params,
                    output,
                    body,
                },
            });
        }
        self.expect("}")?;
        if methods.is_empty()
            && associated_types.is_empty()
            && supertraits.is_none()
            && where_clause.is_empty()
        {
            return self.fail("trait requires at least one method or associated type");
        }
        Ok(TraitDecl {
            name,
            supertraits,
            where_clause,
            associated_types,
            methods,
        })
    }
    pub(super) fn impl_decl(&mut self) -> Result<ImplDecl, Diagnostic> {
        let (type_params, mut type_bounds) = self.generic_params()?;
        let start = self.pos;
        let owner = self.qualified_name()?;
        let trait_name = if self.eat("for") {
            owner
        } else {
            self.pos = start;
            String::new()
        };
        let inherent = trait_name.is_empty();
        let for_type = self.ty()?;
        let where_clause = self.where_clause(&type_params, &mut type_bounds)?;
        self.expect("{")?;
        let previous = self.type_scope.clone();
        self.type_scope
            .extend(type_params.iter().cloned().zip(type_bounds.iter().cloned()));
        self.type_scope
            .push(("Self".into(), (!inherent).then(|| trait_name.clone())));
        let previous_where = self.where_scope.clone();
        self.where_scope.extend(where_clause.clone());
        let mut methods = Vec::new();
        let mut associated_types = Vec::new();
        let mut names = HashSet::new();
        while !self.at("}") && !self.eof() {
            if self.eat("type") {
                if inherent {
                    return self.fail("associated type definitions require a trait impl");
                }
                let name = self.name()?;
                if name == "Self" || !names.insert(name.clone()) {
                    return self.fail("duplicate or reserved associated type");
                }
                self.expect("=")?;
                let ty = self.ty()?;
                self.expect_decl_period("associated type definition")?;
                associated_types.push(Parameter { name, ty });
                continue;
            }
            let is_async = self.eat("async");
            if self.at("fn") {
                if Self::is_migrating() {
                    self.eat_migrated_keyword("fn");
                } else {
                    return self.fail("impl methods do not use `fn`; write `name(params): Ret -> body.`");
                }
            }
            let f = self.function_with_receiver(true, is_async, None, inherent, false)?;
            if !f.where_clause.is_empty() && f.type_params.is_empty() {
                return self
                    .fail("impl methods inherit impl where constraints");
            }
            if !names.insert(f.name.clone()) {
                return self.fail("duplicate impl method");
            }
            methods.push(f);
        }
        self.expect("}")?;
        self.type_scope = previous;
        self.where_scope = previous_where;
        if inherent && methods.is_empty() {
            return self.fail("inherent impl requires at least one method");
        }
        Ok(ImplDecl {
            trait_name,
            for_type,
            type_params,
            type_bounds,
            where_clause,
            associated_types,
            methods,
        })
    }
}
