use super::*;

pub(super) fn list_type(name: &str) -> Option<Type> {
    concrete(name).ok().filter(|ty| ty.name == LINKED_LIST && ty.arguments.len() == 1)
}

fn bracket_elements(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Array(values) => Some(values),
        Expr::Group(inner) => bracket_elements(inner),
        _ => None,
    }
}

pub(super) fn contextual_list(expr: &Expr) -> bool {
    match expr {
        Expr::Array(_) => true,
        Expr::Call { callee, .. } => matches!(callee.as_ref(), Expr::Variable(name) if name == LINKED_BUILD),
        Expr::Group(inner) => contextual_list(inner),
        _ => false,
    }
}

fn list_of(element: Type) -> Type {
    Type { name: LINKED_LIST.into(), arguments: vec![element] }
}

impl State {
    fn infer_bracket_element(
        &self, expr: &Expr, formal: Option<&Type>, locals: &HashMap<String, String>,
    ) -> Option<Type> {
        if let Some(formal) = formal.filter(|ty| ty.name == LINKED_LIST) {
            if let Some(values) = bracket_elements(expr) {
                return self.infer_list_elements(values, formal.arguments.first(), locals).map(list_of);
            }
        }
        concrete(&self.infer(expr, locals)?).ok()
    }

    fn infer_list_elements(
        &self, values: &[Expr], formal: Option<&Type>, locals: &HashMap<String, String>,
    ) -> Option<Type> {
        // Known element types take precedence over default numeric literals.
        values.iter().filter(|value| !deferred_numeric_literal(value))
            .chain(values.iter())
            .find_map(|value| self.infer_bracket_element(value, formal, locals))
    }

    pub(super) fn list_argument_hint(
        &self, formal: &Type, argument: &Expr, locals: &HashMap<String, String>,
    ) -> Option<String> {
        let context = (formal.name == LINKED_LIST).then_some(formal)?;
        let values = bracket_elements(argument)?;
        let element = self.infer_list_elements(values, context.arguments.first(), locals)?;
        type_name(&list_of(element)).ok()
    }

    pub(super) fn infer_list_link(
        &self, arguments: &[Expr], locals: &HashMap<String, String>,
    ) -> Option<String> {
        let [head, tail] = arguments else { return None; };
        if let Some(ty) = self.infer(tail, locals).and_then(|name| list_type(&name)) {
            if self.validate_concrete(&ty).is_ok() {
                return type_name(&ty).ok();
            }
        }
        let tail_values = bracket_elements(tail).unwrap_or_default();
        let tail_element = tail_values.iter().filter(|value| !deferred_numeric_literal(value))
            .find_map(|value| self.infer_bracket_element(value, None, locals));
        let element = if deferred_numeric_literal(head) { tail_element } else { None }
            .or_else(|| self.infer_bracket_element(head, None, locals))
            .or_else(|| self.infer_list_elements(tail_values, None, locals))?;
        type_name(&list_of(element)).ok()
    }

    pub(super) fn case_subject<'a>(
        &mut self, subject: &Expr, mut arms: &'a [MatchArm], locals: &HashMap<String, String>,
        result: Option<&str>,
    ) -> Result<(Expr, &'a [MatchArm], bool)> {
        let (mut subject, array_coverage) = self.sequence_coverage(subject, locals);
        let mut probe = false;
        if let Expr::Call { callee, arguments } = subject {
            if matches!(callee.as_ref(), Expr::Variable(name) if name == list_patterns::VARIANT_PROBE) {
                let [value] = arguments.as_slice() else { return fail("variant probe requires a subject"); };
                subject = value;
                probe = true;
            }
        }
        let mut expected = celc_parser::coalesce::constructor_hint(subject, arms)
            .and_then(|hint| result.map(str::to_owned).or_else(|| self.infer(hint, locals)))
            .map(|payload| format!("Option<{payload}>"));
        if let Some(values) = bracket_elements(subject) {
            if arms.iter().any(|arm| matches!(&arm.pattern, Pattern::Variant { name, .. }
                if name.rsplit_once("::").is_some_and(|(owner, _)| owner == LINKED_LIST))) {
                let element = self.infer_list_elements(values, None, locals)
                    .ok_or_else(|| Error("cannot infer empty list element type; provide List<T> context".into()))?;
                expected = Some(type_name(&list_of(element))?);
            }
        }
        let subject = self.expr(subject, locals, expected.as_deref())?;
        if probe && matches!(arms.last().map(|arm| &arm.pattern), Some(Pattern::Wildcard))
            && self.variant_tags_complete(&subject, arms, locals)
        {
            arms = &arms[..arms.len() - 1];
        }
        Ok((subject, arms, array_coverage))
    }

    fn variant_tags_complete(&self, subject: &Expr, arms: &[MatchArm], locals: &HashMap<String, String>) -> bool {
        let Some(ty) = self.infer(subject, locals).and_then(|name| concrete(&name).ok()) else { return false; };
        let contains = |name: &str| arms.iter().any(|arm|
            matches!(&arm.pattern, Pattern::Variant { name: pattern, .. } if pattern == name));
        match ty.name.as_str() {
            "Option" => contains("Some") && contains("None"),
            "Result" => contains("Ok") && contains("Err"),
            owner => self.types.iter().any(|declaration| match declaration {
                TypeDecl::Enum(declaration) if declaration.name == owner =>
                    declaration.variants.iter().all(|variant| contains(&format!("{owner}::{}", variant.name))),
                _ => false,
            }),
        }
    }

    pub(super) fn case_list_context(
        &self, subject: &Expr, arms: &[MatchArm], locals: &HashMap<String, String>,
    ) -> Option<String> {
        fn has_contextual_list(expr: &Expr) -> bool {
            match expr {
                Expr::Group(inner) => has_contextual_list(inner),
                Expr::Case { arms, .. } => arms.iter().any(|arm| {
                    matches!(arm.body.last(), Some(Statement::Expr(e)) if has_contextual_list(e))
                }),
                Expr::Try(t) => {
                    t.of_matcher.as_ref().is_some_and(|(_, e)| has_contextual_list(e))
                        || (t.of_matcher.is_none()
                            && matches!(t.body.last(), Some(Statement::Expr(e)) if has_contextual_list(e)))
                        || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| has_contextual_list(e))
                }
                _ => contextual_list(expr),
            }
        }
        if !arms.iter().any(|arm| matches!(arm.body.last(), Some(Statement::Expr(expr)) if has_contextual_list(expr))) {
            return None;
        }
        let subject = self.infer(subject, locals).and_then(|ty| concrete(&ty).ok());
        arms.iter().find_map(|arm| {
            let (Statement::Expr(expr), prefix) = arm.body.split_last()? else { return None; };
            let mut scope = self.arm_locals(locals, subject.as_ref(), &arm.pattern).ok()?;
            for statement in prefix {
                if let Statement::Let { name, ty, value } = statement {
                    let kind = ty.as_ref().and_then(|ty| type_name(ty).ok()).or_else(|| self.infer(value, &scope));
                    if let Some(kind) = kind {
                        scope.insert(name.clone(), kind);
                    }
                }
            }
            self.infer(expr, &scope).filter(|name| list_type(name).is_some())
        })
    }

    pub(super) fn case_u64_context(
        &self, subject: &Expr, arms: &[MatchArm], locals: &HashMap<String, String>,
    ) -> Option<String> {
        fn is_nonneg_int_expr(expr: &Expr) -> bool {
            match expr {
                Expr::Integer(n) => *n >= 0,
                Expr::Group(inner) => is_nonneg_int_expr(inner),
                Expr::Case { arms, .. } => !arms.is_empty() && arms.iter().all(|arm| {
                    matches!(arm.body.last(), Some(Statement::Expr(e)) if is_nonneg_int_expr(e))
                }),
                Expr::Try(t) => {
                    let norm_ok = if let Some((_, e)) = &t.of_matcher {
                        is_nonneg_int_expr(e)
                    } else {
                        matches!(t.body.last(), Some(Statement::Expr(e)) if is_nonneg_int_expr(e))
                    };
                    norm_ok && t.catch_matcher.as_ref().is_none_or(|(_, _, e)| is_nonneg_int_expr(e))
                }
                _ => false,
            }
        }
        if !arms.iter().any(|arm| matches!(arm.body.last(), Some(Statement::Expr(e)) if is_nonneg_int_expr(e))) {
            return None;
        }
        let subject = self.infer(subject, locals).and_then(|ty| concrete(&ty).ok());
        let mut saw_u64 = false;
        for arm in arms {
            let (Statement::Expr(expr), prefix) = arm.body.split_last()? else { return None; };
            if is_nonneg_int_expr(expr) {
                continue;
            }
            let mut scope = self.arm_locals(locals, subject.as_ref(), &arm.pattern).ok()?;
            for statement in prefix {
                if let Statement::Let { name, ty, value } = statement {
                    let kind = ty.as_ref().and_then(|ty| type_name(ty).ok()).or_else(|| self.infer(value, &scope));
                    if let Some(kind) = kind {
                        scope.insert(name.clone(), kind);
                    }
                }
            }
            if self.infer(expr, &scope).as_deref() == Some("u64") {
                saw_u64 = true;
            } else {
                return None;
            }
        }
        saw_u64.then(|| "u64".to_owned())
    }
}
