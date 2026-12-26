//! Parser-level desugaring for LC-08 (struct field defaults & `..base` update
//! syntax) and LC-06 (`maybe ... ?= ... [else ...] end` expressions).

use super::*;
use std::collections::HashMap;

pub(super) const RECORD_BASE_FIELD: &str = "__cel_record_base__";

fn pattern_family(pat: &list_patterns::CasePattern) -> Option<&'static str> {
    let name = match pat {
        list_patterns::CasePattern::Ordinary(Pattern::Variant { name, .. }) => name.as_str(),
        list_patterns::CasePattern::Aggregate(list_patterns::ListElement::Variant(v)) => {
            v.name.as_str()
        }
        _ => return None,
    };
    match name {
        "Some" | "None" => Some("Option"),
        "Ok" | "Err" => Some("Result"),
        _ => None,
    }
}

fn arm_matches_family(arm: &list_patterns::CaseArm, family: Option<&'static str>) -> bool {
    let Some(expected) = family else {
        return true;
    };
    match pattern_family(&arm.pattern) {
        Some(actual) => actual == expected,
        None => true, // Wildcards, bindings, or non-Option/Result patterns apply
    }
}

enum MaybeStep {
    Bind {
        pattern: list_patterns::CasePattern,
        rhs: Expr,
    },
    Stmt(Statement),
}

impl Parser<'_> {
    /// Contextual lookahead for `maybe ... end`: returns true only when `maybe`
    /// is followed by something that starts a `maybe` body (and NOT a variable
    /// use like `maybe: T = ...`, `maybe = ...`, `f(maybe)`, `maybe.x`).
    pub(super) fn starts_maybe_expression(&self) -> bool {
        syntax_boundaries::starts_maybe_block(&self.tokens[self.pos..])
    }

    /// Scan ahead at nesting depth 0 to check whether the next item inside
    /// `maybe` is a conditional match `<Pattern> ?= <Expr>`.
    fn looks_like_maybe_bind(&self) -> bool {
        let mut depth = 0usize;
        let mut i = self.pos;
        while let Some(tok) = self.tokens.get(i) {
            match &tok.kind {
                Kind::Eof => return false,
                Kind::Symbol("(" | "[" | "{" | "<<") => depth += 1,
                Kind::Symbol(")" | "]" | "}" | ">>") => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                Kind::Symbol("?=") if depth == 0 => return true,
                Kind::Symbol("," | ";" | "=" | "->") if depth == 0 => return false,
                Kind::Keyword("else" | "end") if depth == 0 => return false,
                Kind::Ident(s) if depth == 0 && matches!(s.as_str(), "else" | "end") => {
                    return false;
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn looks_like_maybe_let(&self) -> bool {
        if !matches!(self.current().kind, Kind::Ident(_)) {
            return false;
        }
        match self.tokens.get(self.pos + 1).map(|t| &t.kind) {
            Some(Kind::Symbol("=")) => true,
            Some(Kind::Symbol(":")) => {
                // Distinguish `x: Type = expr` from `mod:func(...)`
                let mut depth = 0usize;
                let mut i = self.pos + 2;
                while let Some(tok) = self.tokens.get(i) {
                    match &tok.kind {
                        Kind::Eof => return false,
                        Kind::Symbol("<" | "(" | "[" | "{") => depth += 1,
                        Kind::Symbol(">" | ")" | "]" | "}") => {
                            if depth == 0 { return false; }
                            depth -= 1;
                        }
                        Kind::Symbol("=") if depth == 0 => return true,
                        Kind::Symbol("," | ";" | "->") if depth == 0 => return false,
                        _ => {}
                    }
                    i += 1;
                }
                false
            }
            _ => false,
        }
    }

    /// Parse `maybe step1, step2, ..., tail [else arm1; arm2] end` and desugar
    /// directly into nested `case` CFG expressions (LC-06).
    pub(super) fn maybe_expression(&mut self) -> Result<Expr, Diagnostic> {
        self.expect("maybe")?;
        let mut steps: Vec<MaybeStep> = Vec::new();
        while !self.at("else") && !self.at("end") && !self.eof() {
            if self.looks_like_maybe_bind() {
                let pattern = self.case_pattern()?;
                self.expect("?=")?;
                let rhs = self.expression(0)?;
                steps.push(MaybeStep::Bind { pattern, rhs });
            } else if self.looks_like_maybe_let() {
                let name = self.name()?;
                let ty = if self.eat(":") { Some(self.ty()?) } else { None };
                self.expect("=")?;
                let value = self.expression(0)?;
                steps.push(MaybeStep::Stmt(Statement::Let { name, ty, value }));
            } else {
                let expr = self.expression(0)?;
                steps.push(MaybeStep::Stmt(Statement::Expr(expr)));
            }
            if self.at(",") {
                let comma_span = self.current().span.clone();
                self.advance();
                if self.at("else") || self.at("end") {
                    if Self::is_migrating() {
                        self.record_migration_edit(comma_span, "");
                        break;
                    }
                    return self.fail("unexpected trailing ',' before 'else' or 'end' in maybe");
                }
                continue;
            }
            if self.at(";") {
                if Self::is_migrating() {
                    let semi_span = self.current().span.clone();
                    self.advance();
                    if self.at("else") || self.at("end") {
                        self.record_migration_edit(semi_span, "");
                        break;
                    }
                    self.record_migration_edit(semi_span, ",");
                    continue;
                }
                return self.fail("maybe sequential steps use ',' as separator, not ';'");
            }
            break;
        }
        if steps.is_empty() {
            return self.fail("maybe expression requires at least one body expression");
        }

        let mut else_arms: Vec<(list_patterns::CaseArm, Option<String>)> = Vec::new();
        if self.eat("else") {
            while !self.at("end") && !self.eof() {
                let first = self.case_pattern_with_alias()?;
                let mut alternatives = vec![first];
                while self.eat("|") {
                    alternatives.push(self.case_pattern_with_alias()?);
                }
                if alternatives.len() > 1 {
                    let expected = alternatives[0].0.binding_names(alternatives[0].1.as_deref());
                    if alternatives
                        .iter()
                        .skip(1)
                        .any(|(p, a)| p.binding_names(a.as_deref()) != expected)
                    {
                        return self.fail("maybe else pattern alternatives must bind identical names");
                    }
                }
                let mut iter = alternatives.into_iter();
                let (first_pat, first_alias) = iter.next().expect("at least one else pattern");
                let first_arm = self.pattern_branch(first_pat, true)?;
                self.charge_pattern_expansion(&first_arm.body, first_arm.guard.as_ref(), iter.len())?;
                let first=else_arms.len();
                else_arms.push((first_arm, first_alias));
                for (extra_pat, extra_alias) in iter {
                    let template=&else_arms[first].0;
                    let arm=list_patterns::CaseArm{
                        pattern:extra_pat,guard:template.guard.clone(),body:template.body.clone(),
                    };
                    else_arms.push((arm,extra_alias));
                }
                self.eat_migrated_trailing_semi_before("end");
                if self.at("end") {
                    break;
                }
                self.expect(";")?;
                if self.at("end") {
                    return self.fail("unexpected trailing ';' before 'end'");
                }
            }
        }
        self.expect("end")?;

        // Accumulate straight-line statements in reverse, then prepend an
        // entire segment at once. Each statement moves at most twice.
        fn prepend_segment(pending:&mut Vec<Statement>,tail:&mut Vec<Statement>){
            if pending.is_empty(){return;}
            pending.reverse();
            pending.append(tail);
            *tail=std::mem::take(pending);
        }
        fn variable(name:&str)->Expr{Expr::Variable(name.to_owned())}
        fn clone_subject(name:&str)->Expr{Expr::Call{
            callee:Box::new(variable("clone")),arguments:vec![variable(name)],
        }}
        let mut body=Vec::new();
        let mut pending=Vec::new();
        for step in steps.into_iter().rev(){
            match step{
                MaybeStep::Stmt(stmt)=>pending.push(stmt),
                MaybeStep::Bind{pattern,rhs}=>{
                    prepend_segment(&mut pending,&mut body);
                    let id=self.binding_id();
                    let rhs_var=format!("__cel_maybe_rhs_{id}");
                    let terminal=body.is_empty();
                    let family=pattern_family(&pattern);
                    let selected:Vec<_>=else_arms.iter().filter(|(arm,_)|arm_matches_family(arm,family)).collect();
                    let selected=if selected.is_empty(){else_arms.iter().collect::<Vec<_>>()}else{selected};
                    let preserve=terminal||selected.is_empty()||selected.iter().any(|(_,alias)|alias.is_some());
                    if terminal{body.push(Statement::Expr(variable(&rhs_var)));}
                    // Admission happens on borrowed templates BEFORE any
                    // deep clone, including pattern-owned strings/bytes.
                    for (arm,alias) in &selected{
                        self.charge_pattern_expansion(&arm.body,arm.guard.as_ref(),1)?;
                        let cost=arm.pattern.clone_cost()?.saturating_add(alias.as_ref().map_or(0,|a|a.len().div_ceil(128)+1));
                        self.charge_pattern_cost(cost)?;
                    }
                    let mut arms=Vec::with_capacity(1+selected.len().max(1));
                    arms.push(list_patterns::CaseArm{pattern,guard:None,body});
                    if selected.is_empty(){
                        arms.push(list_patterns::CaseArm{
                            pattern:list_patterns::CasePattern::Ordinary(Pattern::Wildcard),guard:None,
                            body:vec![Statement::Expr(variable(&rhs_var))],
                        });
                    }else{
                        for (template,alias) in selected{
                            let mut arm=template.clone();
                            if let Some(alias)=alias{arm.bind_reply(alias.clone(),&rhs_var);}
                            arms.push(arm);
                        }
                    }
                    // The matching probe consumes only a clone. A selected
                    // failure/alias can move the original RHS exactly once.
                    // No clone is introduced when no path needs the whole value.
                    if preserve{
                        let lowered=self.lower_list_case(clone_subject(&rhs_var),arms,&id)?;
                        body=vec![
                            Statement::Let{name:rhs_var,ty:None,value:rhs},
                            Statement::Expr(lowered),
                        ];
                    }else{
                        body=vec![Statement::Expr(self.lower_list_case(rhs,arms,&id)?)];
                    }
                }
            }
        }
        prepend_segment(&mut pending,&mut body);
        if matches!(body.as_slice(),[Statement::Expr(_)]){
            if let Some(Statement::Expr(expr))=body.pop(){return Ok(expr);}
        }
        Ok(Expr::Case{scrutinee:Box::new(Expr::Boolean(true)),arms:vec![MatchArm{
            pattern:Pattern::Wildcard,body,
        }]})
    }

    /// Post-parse desugaring for LC-08 struct field defaults and `..base`
    /// update syntax across all functions and actor handlers.
    /// Resolve `name/arity` overloaded top-level functions (LC-05):
    /// Functions with a single arity keep their original name untouched.
    /// Mangle declarations only; call binding is lexical and happens after
    /// module name resolution rather than guessing from bare identifiers.
    pub(super) fn mangle_arity_declarations(&mut self,items:&mut [Item]){
        let mut counts:HashMap<String,usize>=HashMap::new();
        for item in items.iter(){
            if let Item::Function(f)=item{*counts.entry(f.name.clone()).or_default()+=1;}
        }
        for item in items{
            if let Item::Function(f)=item{
                if f.name!="main"&&counts.get(&f.name).copied().unwrap_or(0)>1{
                    let name=format!("{}__cel_arity_{}",f.name,f.params.len());
                    if !self.function_spans.contains_key(&name){if let Some(spans)=self.function_spans.get(&f.name).cloned(){self.function_spans.insert(name.clone(),spans);}}
                    f.name=name;
                }
            }
        }
    }

    /// LC-11: Check whether the current `move` identifier starts a `move <expr>`
    /// traversal modifier rather than a plain variable/call named `move`.
    pub(super) fn starts_move_traversal(&self) -> bool {
        if !matches!(&self.current().kind, Kind::Ident(s) if s == "move") {
            return false;
        }
        match self.tokens.get(self.pos + 1).map(|t| &t.kind) {
            None | Some(Kind::Eof) => false,
            Some(Kind::Symbol(s))
                if matches!(
                    *s,
                    "(" | "{" | "=" | ":" | "." | "," | ";" | ".." | "..=" | ")" | "]" | "}"
                ) =>
            {
                false
            }
            Some(Kind::Ident(s)) if s == "begin" => false,
            _ => true,
        }
    }

    /// LC-11: Parse a traversal iterable with optional `&` (explicit borrow) or
    /// contextual `move` (explicit consuming move) modifier.
    /// Returns `(iterable_expr, Some(temp_binding_name))` when `move` is used.
    pub(super) fn parse_traversal_iterable(
        &mut self,
        followed_by_block: bool,
    ) -> Result<(Expr, Option<String>), Diagnostic> {
        if self.eat("&") {
            let expr = self.expression_context(0, followed_by_block)?;
            return Ok((expr, None));
        }
        if self.starts_move_traversal() {
            self.advance();
            let expr = self.expression_context(0, followed_by_block)?;
            let id = self.binding_id();
            return Ok((expr, Some(format!("{TUPLE_BINDING_PREFIX}move_{id}"))));
        }
        let expr = self.expression_context(0, followed_by_block)?;
        Ok((expr, None))
    }

    /// LC-11: Wrap a `move` comprehension iterable in a single-arm `case` block
    /// that binds the source into a fresh temporary so ownership analysis marks
    /// the source moved before iteration.
    pub(super) fn wrap_move_iterable_expr(iterable: Expr, temp: String) -> Expr {
        Expr::Case {
            scrutinee: Box::new(Expr::Boolean(true)),
            arms: vec![MatchArm {
                pattern: Pattern::Wildcard,
                body: vec![
                    Statement::Let {
                        name: temp.clone(),
                        ty: None,
                        value: iterable,
                    },
                    Statement::Expr(Expr::Variable(temp)),
                ],
            }],
        }
    }

    /// LC-13: Contextual Actor call sugar:
    /// `send actor.Handler(args)`, `call actor.Handler(args)`,
    /// `request actor.Handler(args)`, `try_request actor.Handler(args)`,
    /// `remote_request actor.Handler(args)` (including field-access receivers
    /// such as `call state.worker.Ping()`).
    pub(super) fn try_actor_call_sugar(&mut self) -> Result<Option<Expr>, Diagnostic> {
        let op = match &self.current().kind {
            Kind::Ident(s)
                if matches!(
                    s.as_str(),
                    "send" | "call" | "request" | "try_request" | "remote_request"
                ) =>
            {
                s.clone()
            }
            _ => return Ok(None),
        };
        // Look ahead for: <ident> ( . <ident> )+ (
        let Some(Kind::Ident(first_ident)) = self.tokens.get(self.pos + 1).map(|t| &t.kind) else {
            return Ok(None);
        };
        if matches!(
            first_ident.as_str(),
            "if" | "case"
                | "for"
                | "while"
                | "fn"
                | "return"
                | "begin"
                | "receive"
                | "true"
                | "false"
                | "not"
                | "bnot"
                | "await"
                | "break"
                | "continue"
                | "in"
                | "end"
        ) {
            return Ok(None);
        }
        let mut idx = self.pos + 2;
        let mut segments = vec![first_ident.clone()];
        while matches!(self.tokens.get(idx).map(|t| &t.kind), Some(Kind::Symbol("."))) {
            let Some(Kind::Ident(seg)) = self.tokens.get(idx + 1).map(|t| &t.kind) else {
                return Ok(None);
            };
            segments.push(seg.clone());
            idx += 2;
        }
        if segments.len() < 2
            || !matches!(self.tokens.get(idx).map(|t| &t.kind), Some(Kind::Symbol("(")))
        {
            return Ok(None);
        }
        // Advance past op and the dotted path; `idx` now points to `(`.
        self.pos = idx;
        let arguments = self.call_arguments()?;
        let handler = segments.pop().expect("at least two segments");
        let mut seg_iter = segments.into_iter();
        let mut receiver = Expr::Variable(seg_iter.next().expect("receiver root"));
        for field in seg_iter {
            receiver = Expr::Field {
                base: Box::new(receiver),
                name: field,
            };
        }
        Ok(Some(Expr::Call {
            callee: Box::new(Expr::Variable(op)),
            arguments: vec![
                receiver,
                Expr::Call {
                    callee: Box::new(Expr::Variable(format!("__cel_infer_actor__::{handler}"))),
                    arguments,
                },
            ],
        }))
    }
}
