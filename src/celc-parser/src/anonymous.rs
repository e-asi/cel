//! Anonymous syntax lifts to ordinary typed helpers and fn_ref captures.
//! Keeping the existing expression AST lets all backends share one lowering.
use super::*;
pub const LAMBDA_INPUT: &str = "__cel_inferred_lambda_input";
pub const LAMBDA_OUTPUT: &str = "__cel_inferred_lambda_output";
pub const LAMBDA_CAPTURE: &str = "__cel_inferred_lambda_capture";
impl Parser<'_> {
    pub(super) fn anonymous(&mut self) -> Result<Expr, Diagnostic> {
        let mut captures = Vec::new();
        let mut values = Vec::new();
        let mut names = HashSet::new();
        if self.eat("[") {
            while !self.at("]") {
                let name = self.name()?;
                if !names.insert(name.clone()) {
                    return self.fail("duplicate anonymous capture");
                }
                self.expect(":")?;
                let ty = self.ty()?;
                let value = if self.eat("=") {
                    self.expression(0)?
                } else {
                    Expr::Variable(name.clone())
                };
                captures.push(Parameter { name, ty });
                values.push(value);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect("]")?;
        }
        let open_paren = self.current().span.start;
        self.expect("(")?;
        let mut params = Vec::new();
        let mut inferred = Vec::new();
        while !self.at(")") {
            let name = self.binding_name()?;
            let ty = if self.eat(":") { self.ty()? } else {
                let name = format!("{LAMBDA_INPUT}{}", params.len());
                inferred.push(name.clone());
                Type { name, arguments: Vec::new() }
            };
            params.push(Parameter { name, ty });
            if !self.eat(",") { break; }
        }
        self.expect(")")?;
        let close_paren_end = self.prev_token_end(open_paren);
        for p in &params {
            if !names.insert(p.name.clone()) {
                return self.fail("anonymous parameter shadows a capture");
            }
        }
        let colon = self.eat(":");
        let legacy_arrow = self.at("->") && self.legacy_function_arrow();
        let shorthand = colon || (self.at("->") && !legacy_arrow);
        let output = if colon {
            self.output_type()?
        } else if shorthand {
            inferred.push(LAMBDA_OUTPUT.into());
            Some(Type { name: LAMBDA_OUTPUT.into(), arguments: Vec::new() })
        } else if Self::is_migrating() {
            if !inferred.is_empty() {
                return self.fail("inferred anonymous parameters require fn (...) -> ... end");
            }
            if self.at("->") {
                let arrow_span = self.current().span.clone();
                let out = self.return_type()?;
                self.record_migration_edit(close_paren_end..arrow_span.end, ":");
                out
            } else {
                self.record_migration_edit(close_paren_end..close_paren_end, ": void");
                None
            }
        } else {
            return self.fail(
                "anonymous closures use `fn (params) -> body end` or `fn (params): Ret -> body end`, not `{ ... }`",
            );
        };
        let tail = if output.is_some() { BlockTail::Return } else { BlockTail::Discard };
        let saved_loops = std::mem::take(&mut self.loop_stack);
        let body_res = if shorthand {
            self.expect("->")?;
            self.arrow_body("end", tail)
        } else {
            self.migrating_function_block_body(tail, "end")
        };
        self.loop_stack = saved_loops;
        let body = body_res?;
        self.finish_anonymous(captures, values, params, inferred, output, body)
    }

    /// E4: short non-capturing closure `|x| expr`, `|x: i64| expr`, `|a, b| { y = a + b, y }`.
    pub(super) fn short_lambda(&mut self) -> Result<Expr, Diagnostic> {
        self.expect("|")?;
        if self.at("|") {
            return self.fail("short closure requires at least one parameter; use `fn () -> ... end` for zero parameters");
        }
        let mut params = Vec::new();
        let mut inferred = Vec::new();
        let mut names = HashSet::new();
        while !self.at("|") {
            let name = self.binding_name()?;
            if !names.insert(name.clone()) {
                return self.fail("duplicate short closure parameter");
            }
            let ty = if self.eat(":") {
                self.ty()?
            } else {
                let name = format!("{LAMBDA_INPUT}{}", params.len());
                inferred.push(name.clone());
                Type { name, arguments: Vec::new() }
            };
            params.push(Parameter { name, ty });
            if !self.eat(",") {
                break;
            }
        }
        self.expect("|")?;
        let output = if self.eat(":") {
            self.output_type()?
        } else {
            inferred.push(LAMBDA_OUTPUT.into());
            Some(Type { name: LAMBDA_OUTPUT.into(), arguments: Vec::new() })
        };
        let saved_loops = std::mem::take(&mut self.loop_stack);
        let body_res = if self.at("{") && self.is_brace_statement_block() {
            if Self::is_migrating() && !self.is_brace_statement_block_without_semis(self.pos) {
                self.migrating_brace_to_begin_block(BlockTail::Return)
            } else {
                self.comma_brace_block_tail(BlockTail::Return)
            }
        } else {
            self.expression(0).map(|e| vec![Statement::Return(Some(e))])
        };
        self.loop_stack = saved_loops;
        let body = body_res?;
        self.finish_anonymous(Vec::new(), Vec::new(), params, inferred, output, body)
    }

    fn finish_anonymous(
        &mut self,
        mut captures: Vec<Parameter>,
        mut values: Vec<Expr>,
        params: Vec<Parameter>,
        inferred: Vec<String>,
        output: Option<Type>,
        body: Vec<Statement>,
    ) -> Result<Expr, Diagnostic> {
        captures.extend(params);
        fn uses(t: &Type, name: &str) -> bool {
            t.name == name
                || t.name
                    .split_once("::")
                    .is_some_and(|(owner, _)| owner == name)
                || t.arguments.iter().any(|t| uses(t, name))
        }
        let initial = self
            .type_scope
            .iter()
            .filter(|(n, _)| {
                captures.iter().any(|p| uses(&p.ty, n))
                    || output.as_ref().is_some_and(|t| uses(t, n))
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut selected = initial
            .iter()
            .map(|(n, _)| n.clone())
            .collect::<HashSet<_>>();
        for _ in 0..self.type_scope.len() {
            let before = selected.len();
            for (owner, bound) in &self.type_scope {
                if selected.contains(owner) {
                    if let Some(bound) = bound {
                        if let Ok(parts) = bounds::parse(bound) {
                            for eq in parts.iter().flat_map(|b| &b.equalities) {
                                for (n, _) in &self.type_scope {
                                    if uses(&eq.ty, n) {
                                        selected.insert(n.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if before == selected.len() {
                break;
            }
        }
        let generics = self
            .type_scope
            .iter()
            .filter(|(n, _)| selected.contains(n))
            .cloned()
            .chain(inferred.into_iter().map(|name| (name, None)))
            .collect::<Vec<_>>();
        let where_clause = self
            .where_scope
            .iter()
            .filter(|predicate| {
                self.type_scope.iter().all(|(name, _)| {
                    let mentioned = uses(&predicate.ty, name)
                        || bounds::parse(&predicate.bound).is_ok_and(|bs| {
                            bs.iter()
                                .any(|b| b.equalities.iter().any(|p| uses(&p.ty, name)))
                        });
                    !mentioned || selected.contains(name)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        // Stable across Shell submissions and independent of byte offsets. Equality
        // is checked at insertion, so a digest collision cannot alias two bodies.
        let mut spelling = format!("{captures:?}:{output:?}:{body:?}:{generics:?}");
        if !where_clause.is_empty() {
            spelling.push_str(&format!(":{where_clause:?}"));
        }
        let mut a = 0xcbf29ce484222325u64;
        let mut b = 0x84222325cbf29ce4u64;
        for byte in spelling.bytes() {
            a = (a ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            b = (b ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        let name = format!("__cel_lambda_{a:016x}{b:016x}");
        self.lifted.push(Function {
            name: name.clone(),
            type_params: generics.iter().map(|(n, _)| n.clone()).collect(),
            type_bounds: generics.into_iter().map(|(_, b)| b).collect(),
            where_clause,
            is_async: false,
            public: false,
            message_id: None,
            params: captures,
            output,
            body,
        });
        values.insert(0, Expr::Variable(name));
        Ok(Expr::Call {
            callee: Box::new(Expr::Variable("fn_ref".into())),
            arguments: values,
        })
    }
}
