//! LC-07 (optional chaining `?.`, checked numeric `as?`),
//! LC-08 (function named & default arguments),
//! and LC-14 (`defer` LIFO scoped cleanup across all exit paths).

use super::*;

pub(super) const NAMED_ARG_MARKER: &str = "__cel_named_arg__";
pub(super) const DEFER_MARKER: &str = "__cel_defer__";

enum OptionalStep{Field(String),Try}


impl Parser<'_> {
    pub(super) fn next_sugar_id(&mut self) -> usize {
        self.sugar_seq += 1;
        self.sugar_seq
    }

    /// Preserve every optional boundary. A field before the first ? is
    /// part of the subject, and a later ? unwraps its own Option.
    fn extract_try_field_chain(expr: &Expr) -> Option<(&Expr, Vec<OptionalStep>)> {
        let mut steps=Vec::new();
        let mut cur=expr;
        loop{
            match cur{
                Expr::Group(inner)=>cur=inner,
                Expr::Field{base,name}=>{steps.push(OptionalStep::Field(name.clone()));cur=base;}
                Expr::Unary{operator,operand} if operator=="try"=>{
                    steps.push(OptionalStep::Try);cur=operand;
                }
                _=>break,
            }
        }
        steps.reverse();
        if !steps.iter().any(|s|matches!(s,OptionalStep::Try)) ||
            steps.iter().enumerate().any(|(i,s)|matches!(s,OptionalStep::Try)&&
                !matches!(steps.get(i+1),Some(OptionalStep::Field(_)))){
            return None;
        }
        Some((cur,steps))
    }

    /// Fuse optional field chains followed by ?? into ordered, short
    /// circuit cases. Standalone postfix ? retains propagation semantics.
    pub(super) fn fuse_coalesce_or_default(&mut self, lhs: Expr, fallback: Expr, binding: String) -> Expr {
        let mut unwrapped = lhs;
        while let Expr::Group(inner) = unwrapped {
            unwrapped = *inner;
        }
        if let Some((root,steps))=Self::extract_try_field_chain(&unwrapped){
            let count=steps.iter().filter(|s|matches!(s,OptionalStep::Try)).count();
            if let Err(error)=self.charge_pattern_expansion(&[],Some(&fallback),count.saturating_sub(1)){
                self.diagnostics.push(error);
                return coalesce::expression(unwrapped,fallback,binding);
            }
            let mut value=root.clone();
            let mut checks=Vec::with_capacity(count);
            for step in steps{
                match step{
                    OptionalStep::Field(name)=>value=Expr::Field{base:Box::new(value),name},
                    OptionalStep::Try=>{
                        let id=self.next_sugar_id();
                        let tmp=format!("{TUPLE_BINDING_PREFIX}opt_{id}");
                        checks.push((value,tmp.clone()));
                        value=Expr::Variable(tmp);
                    }
                }
            }
            let mut fallback=Some(fallback);
            for (i,(subject,tmp)) in checks.into_iter().rev().enumerate(){
                let missing=if i+1==count{fallback.take().unwrap()}else{fallback.as_ref().unwrap().clone()};
                value=Expr::Case{scrutinee:Box::new(subject),arms:vec![
                    MatchArm{pattern:Pattern::Variant{name:"Some".into(),binding:Some(tmp)},body:vec![Statement::Expr(value)]},
                    MatchArm{pattern:Pattern::Variant{name:"None".into(),binding:None},body:vec![Statement::Expr(missing)]},
                ]};
            }
            return Expr::Group(Box::new(value));
        }
        if let Expr::Case { scrutinee, mut arms } = unwrapped {
            if arms.len() == 1 && matches!(arms[0].pattern, Pattern::Wildcard) && arms[0].body.len() == 2 {
                if let Statement::Expr(Expr::Case { arms: inner_arms, .. }) = &mut arms[0].body[1] {
                    let is_cast_case = inner_arms.len() == 2
                        && matches!(inner_arms[0].pattern, Pattern::Bool(true))
                        && matches!(inner_arms[1].pattern, Pattern::Wildcard)
                        && matches!(
                            inner_arms[0].body.as_slice(),
                            [Statement::Expr(Expr::Call { callee, arguments })]
                            if matches!(callee.as_ref(), Expr::Variable(n) if n == "Some") && arguments.len() == 1
                        )
                        && matches!(
                            inner_arms[1].body.as_slice(),
                            [Statement::Expr(Expr::Variable(n))] if n == "None"
                        );
                    if is_cast_case {
                        let Statement::Expr(Expr::Call { mut arguments, .. }) = inner_arms[0].body.remove(0) else {
                            unreachable!()
                        };
                        inner_arms[0].body.push(Statement::Expr(arguments.remove(0)));
                        inner_arms[1].body.clear();
                        inner_arms[1].body.push(Statement::Expr(fallback));
                        return Expr::Case { scrutinee, arms };
                    }
                }
            }
            return coalesce::expression(Expr::Case { scrutinee, arms }, fallback, binding);
        }
        coalesce::expression(unwrapped, fallback, binding)
    }

    /// LC-07 / P1-11: `lhs as? <int_type>` -> typed checked cast unary node producing `Option<target>`.
    pub(super) fn desugar_checked_cast(&mut self, lhs: Expr, target: &str) -> Result<Expr, Diagnostic> {
        if !matches!(target, "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16" | "i32" | "i64" | "i128") {
            return self.fail(format!(
                "unsupported checked cast target '{target}'; expected u8/u16/u32/u64/u128/i8/i16/i32/i64/i128"
            ));
        }
        Ok(Expr::Unary {
            operator: format!("as?{target}"),
            operand: Box::new(lhs),
        })
    }

    /// LC-14: Check whether token at `pos` starts a contextual `defer` statement.
    pub(super) fn starts_defer_statement_at(&self, pos: usize) -> bool {
        if !matches!(self.tokens.get(pos).map(|t| &t.kind), Some(Kind::Ident(s)) if s == "defer") {
            return false;
        }
        match self.tokens.get(pos + 1).map(|t| &t.kind) {
            None | Some(Kind::Eof) => false,
            Some(Kind::Symbol(s))
                if matches!(
                    *s,
                    "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "(" | ":" | "." | "," | ";" | ")" | "]" | "}"
                ) =>
            {
                false
            }
            _ => true,
        }
    }
    pub(super) fn starts_defer_statement(&self) -> bool {
        self.starts_defer_statement_at(self.pos)
    }

    /// LC-14: Parse `defer { ... }` / `defer begin ... end` / `defer <expr>;`
    /// into an internal marker statement lowered by `desugar_defers`.
    pub(super) fn parse_defer_statement(&mut self) -> Result<Statement, Diagnostic> {
        self.parse_defer_impl(true)
    }
    pub(super) fn parse_defer_arrow(&mut self)->Result<Statement,Diagnostic>{
        self.parse_defer_impl(false)
    }
    fn parse_defer_impl(&mut self,semicolon:bool)->Result<Statement,Diagnostic>{
        self.advance(); // consume defer
        let mut body = if self.at("begin") {
            self.block()?
        } else if self.at("{") {
            self.comma_brace_block()?
        } else {
            let expr = self.expression(0)?;
            if semicolon&&!self.eat(";") && !self.at("}") && !self.at("end") {
                return self.fail("expected semicolon after defer statement");
            }
            vec![Statement::Expr(expr)]
        };
        // A cleanup may contain local loops, but it must not jump out of
        // its enclosing cleanup and skip previously registered cleanups.
        ast_budget::block_cost(&body)?;
        if Self::cleanup_escapes(&mut body,0){
            return self.fail("defer cleanup cannot return, propagate ?, or exit an outer loop");
        }
        Ok(Statement::Expr(Expr::Call {
            callee: Box::new(Expr::Variable(DEFER_MARKER.into())),
            arguments: vec![Expr::Case {
                scrutinee: Box::new(Expr::Boolean(true)),
                arms: vec![MatchArm {
                    pattern: Pattern::Wildcard,
                    body,
                }],
            }],
        }))
    }

    fn cleanup_expr_escapes(expr:&mut Expr,loops:usize)->bool{
        match expr{
            Expr::Unary{operator,..} if operator=="try"=>true,
            Expr::Case{scrutinee,arms}=>{
                Self::cleanup_expr_escapes(scrutinee,loops)||
                arms.iter_mut().any(|arm|Self::cleanup_escapes(&mut arm.body,loops))
            }
            Expr::Try(t)=>{
                Self::cleanup_escapes(&mut t.body,loops)||
                t.of_matcher.as_mut().is_some_and(|(_,e)|Self::cleanup_expr_escapes(e,loops))||
                t.catch_matcher.as_mut().is_some_and(|(_,_,e)|Self::cleanup_expr_escapes(e,loops))||
                Self::cleanup_escapes(&mut t.after_body,loops)
            }
            _=>{
                let mut escapes=false;
                ast_walk::children(expr,&mut |child|{
                    if !escapes{escapes=Self::cleanup_expr_escapes(child,loops);}
                });
                escapes
            }
        }
    }
    pub(super) fn cleanup_escapes(body:&mut [Statement],loops:usize)->bool{
        body.iter_mut().any(|stmt|match stmt{
            Statement::Return(_)=>true,
            Statement::Break|Statement::Continue=>loops==0,
            Statement::Let{value,..}|Statement::Expr(value)=>Self::cleanup_expr_escapes(value,loops),
            Statement::Block(body)=>Self::cleanup_escapes(body,loops),
            Statement::If{condition,then_body,else_body}=>{
                Self::cleanup_expr_escapes(condition,loops)||
                Self::cleanup_escapes(then_body,loops)||
                Self::cleanup_escapes(else_body,loops)
            }
            Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>{
                Self::cleanup_expr_escapes(condition,loops)||Self::cleanup_escapes(body,loops+1)
            }
            Statement::Match{scrutinee,arms}=>{
                Self::cleanup_expr_escapes(scrutinee,loops)||
                arms.iter_mut().any(|arm|Self::cleanup_escapes(&mut arm.body,loops))
            }
        })
    }

    fn return_sum_family(output: Option<&Type>) -> Option<&'static str> {
        match output.map(|t| t.name.as_str()) {
            Some("Result") => Some("Result"),
            Some("Option") => Some("Option"),
            _ => None,
        }
    }

    // Retain defer until linked aliases determine the concrete return family.
    fn contains_defer(expr:&mut Expr)->bool{
        if Self::is_defer_expr(expr){return true;}
        let mut found=false;
        ast_walk::children(expr,&mut |child|{if !found{found=Self::contains_defer(child);}});
        found
    }
    fn body_contains_defer(body:&mut [Statement])->bool{
        let mut found=false;
        ast_walk::block(body,&mut |expr|{if !found{found=Self::contains_defer(expr);}});
        found
    }
    fn expr_has_question_prop(expr:&Expr)->bool{
        if matches!(expr,Expr::Unary{operator,..} if operator=="try"){return true;}
        let mut found=false;
        ast_walk::visit_children(expr,&mut |child|{if !found{found=Self::expr_has_question_prop(child);}});
        found
    }
    fn block_has_question_prop(stmts:&[Statement])->bool{
        let mut found=false;
        ast_walk::visit_block(stmts,&mut |expr|{if !found{found=Self::expr_has_question_prop(expr);}});
        found
    }
    fn fold_defer_expr(&mut self,expr:Expr,ret_type:Option<&Type>)->Expr{
        match expr{
            Expr::Case{scrutinee,arms}=>Expr::Case{
                scrutinee:Box::new(self.fold_defer_expr(*scrutinee,ret_type)),
                arms:arms.into_iter().map(|arm|MatchArm{
                    pattern:arm.pattern,
                    body:self.fold_defer_stmts(arm.body,ret_type),
                }).collect(),
            },
            Expr::Try(mut t)=>{
                t.body=self.fold_defer_stmts(t.body,ret_type);
                if let Some((_,e))=&mut t.of_matcher{
                    let inner=std::mem::replace(e.as_mut(),Expr::Boolean(false));
                    **e=self.fold_defer_expr(inner,ret_type);
                }
                if let Some((_,_,e))=&mut t.catch_matcher{
                    let inner=std::mem::replace(e.as_mut(),Expr::Boolean(false));
                    **e=self.fold_defer_expr(inner,ret_type);
                }
                t.after_body=self.fold_defer_stmts(t.after_body,ret_type);
                if !t.after_body.is_empty()&&Self::return_sum_family(ret_type).is_none()&&(
                    Self::block_has_question_prop(&t.body)
                    ||t.of_matcher.as_ref().is_some_and(|(_,e)|Self::expr_has_question_prop(e))
                    ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|Self::expr_has_question_prop(e))
                ){
                    self.diagnostics.push(Diagnostic{
                        span:0..0,
                        message:"`?` with active `defer` requires an explicit `Option` or `Result` return type".into(),
                    });
                }
                Expr::Try(t)
            }
            mut other=>{
                ast_walk::children(&mut other,&mut |child|{
                    let taken=std::mem::replace(child,Expr::Boolean(false));
                    *child=self.fold_defer_expr(taken,ret_type);
                });
                other
            }
        }
    }
    fn fold_defer_stmt(&mut self,stmt:Statement,ret_type:Option<&Type>)->Statement{
        match stmt{
            Statement::Let{name,ty,value}=>Statement::Let{name,ty,value:self.fold_defer_expr(value,ret_type)},
            Statement::Return(v)=>Statement::Return(v.map(|e|self.fold_defer_expr(e,ret_type))),
            Statement::Expr(e)=>Statement::Expr(self.fold_defer_expr(e,ret_type)),
            Statement::Block(b)=>Statement::Block(self.fold_defer_stmts(b,ret_type)),
            Statement::If{condition,then_body,else_body}=>Statement::If{
                condition:self.fold_defer_expr(condition,ret_type),
                then_body:self.fold_defer_stmts(then_body,ret_type),
                else_body:self.fold_defer_stmts(else_body,ret_type),
            },
            Statement::While{condition,body}=>Statement::While{
                condition:self.fold_defer_expr(condition,ret_type),
                body:self.fold_defer_stmts(body,ret_type),
            },
            Statement::For{name,iterable,body}=>Statement::For{
                name,
                iterable:self.fold_defer_expr(iterable,ret_type),
                body:self.fold_defer_stmts(body,ret_type),
            },
            Statement::Match{scrutinee,arms}=>Statement::Match{
                scrutinee:self.fold_defer_expr(scrutinee,ret_type),
                arms:arms.into_iter().map(|arm|MatchArm{
                    pattern:arm.pattern,
                    body:self.fold_defer_stmts(arm.body,ret_type),
                }).collect(),
            },
            Statement::Break|Statement::Continue=>stmt,
        }
    }
    fn fold_defer_stmts(&mut self,stmts:Vec<Statement>,ret_type:Option<&Type>)->Vec<Statement>{
        let mut items:Vec<(Option<Vec<Statement>>,Option<Statement>)>=Vec::with_capacity(stmts.len());
        for mut st in stmts{
            if let Some(defer_body)=Self::extract_defer_body(&mut st){
                let folded_cleanup=self.fold_defer_stmts(defer_body,ret_type);
                items.push((Some(folded_cleanup),None));
            }else{
                items.push((None,Some(self.fold_defer_stmt(st,ret_type))));
            }
        }
        let mut acc:Vec<Statement>=Vec::new();
        for (defer_opt,stmt_opt) in items.into_iter().rev(){
            if let Some(st)=stmt_opt{
                acc.push(st);
            }else if let Some(cleanup)=defer_opt{
                let mut suffix:Vec<Statement>=acc.into_iter().rev().collect();
                if ret_type.is_some() && matches!(suffix.last(), Some(Statement::Match { .. })) {
                    if let Some(Statement::Match { scrutinee, arms }) = suffix.pop() {
                        suffix.push(Statement::Expr(Expr::Case {
                            scrutinee: Box::new(scrutinee),
                            arms,
                        }));
                    }
                }
                if Self::return_sum_family(ret_type).is_none()&&Self::block_has_question_prop(&suffix){
                    self.diagnostics.push(Diagnostic{
                        span:0..0,
                        message:"`?` with active `defer` requires an explicit `Option` or `Result` return type".into(),
                    });
                }
                if cleanup.is_empty(){
                    if suffix.is_empty(){suffix.push(Statement::Block(Vec::new()));}
                    acc=suffix.into_iter().rev().collect();
                }else if suffix.is_empty(){
                    acc=vec![Statement::Block(cleanup)];
                }else{
                    let try_stmt=Statement::Expr(Expr::Try(Box::new(TryCatchExpr{
                        body:suffix,
                        of_matcher:None,
                        catch_matcher:None,
                        after_body:cleanup,
                    })));
                    acc=vec![try_stmt];
                }
            }
        }
        acc.reverse();
        acc
    }
    fn defer_body(&mut self,body:&mut Vec<Statement>,ret_type:Option<&Type>){
        let mut input=std::mem::take(body);
        Self::normalize_defer_tail(&mut input,ret_type);
        *body=self.fold_defer_stmts(input,ret_type);
    }
    fn desugar_program_defers(&mut self,program:&mut Program){
        let _=(Self::body_contains_defer as fn(&mut [Statement])->bool,Self::terminates as fn(&[Statement])->bool);
        let _=(Self::lower_defer_block,Self::lower_defer_expr,Self::clone_cleanup);
        for item in &mut program.items{
            match item{
                Item::Function(f)=>self.defer_body(&mut f.body,f.output.as_ref()),
                Item::Actor(actor)=>{
                    for field in &mut actor.state{
                        if Self::contains_defer(&mut field.initial){
                            let value=std::mem::replace(&mut field.initial,Expr::Boolean(false));
                            field.initial=self.fold_defer_expr(value,None);
                        }
                    }
                    for h in &mut actor.handlers{self.defer_body(&mut h.body,h.output.as_ref());}
                    let result=Type{name:"Result".into(),arguments:vec![
                        Type{name:CODE_CHANGE_STATE.into(),arguments:Vec::new()},
                        Type{name:"String".into(),arguments:Vec::new()},
                    ]};
                    for u in &mut actor.upgrades{self.defer_body(&mut u.body,Some(&result));}
                }
            }
        }
        for t in &mut program.traits{for m in &mut t.methods{
            self.defer_body(&mut m.function.body,m.function.output.as_ref());
        }}
        for i in &mut program.impls{for m in &mut i.methods{
            self.defer_body(&mut m.body,m.output.as_ref());
        }}
    }

    fn normalize_defer_tail(body:&mut Vec<Statement>,ret_type:Option<&Type>){
        if ret_type.is_some() && body.iter().any(Self::is_defer_marker) {
            if matches!(body.last(), Some(Statement::Match { .. })) {
                if let Some(Statement::Match { scrutinee, arms }) = body.pop() {
                    body.push(Statement::Return(Some(Expr::Case {
                        scrutinee: Box::new(scrutinee),
                        arms,
                    })));
                }
            } else if matches!(body.last(), Some(Statement::Expr(_)))
                && body.last().is_some_and(|s| !Self::is_defer_marker(s))
            {
                if let Some(Statement::Expr(value)) = body.pop() {
                    body.push(Statement::Return(Some(value)));
                }
            }
        }
    }

    pub(super) fn is_defer_marker(stmt:&Statement)->bool{
        matches!(stmt,Statement::Expr(e) if Self::is_defer_expr(e))
    }
    pub(super) fn is_defer_expr(expr:&Expr)->bool{
        matches!(expr,Expr::Call{callee,..} if matches!(callee.as_ref(),Expr::Variable(name) if name==DEFER_MARKER))
    }

    // Nonexhaustive matches are rejected by HIR. All terminal arms
    // therefore imply that a checked match cannot fall through.
    fn terminates(body:&[Statement])->bool{
        body.iter().any(|s|match s{
            Statement::Return(_)|Statement::Break|Statement::Continue=>true,
            Statement::Block(b)=>Self::terminates(b),
            Statement::If{then_body,else_body,..}=>Self::terminates(then_body)&&Self::terminates(else_body),
            Statement::Match{arms,..}|Statement::Expr(Expr::Case{arms,..})=>!arms.is_empty()&&arms.iter().all(|a|Self::terminates(&a.body)),
            _=>false,
        })
    }

    fn extract_defer_body(stmt: &mut Statement) -> Option<Vec<Statement>> {
        if let Statement::Expr(Expr::Call { callee, arguments }) = stmt {
            if matches!(callee.as_ref(), Expr::Variable(name) if name == DEFER_MARKER) {
                if let [Expr::Case { arms, .. }] = arguments.as_mut_slice() {
                    if let [arm] = arms.as_mut_slice() {
                        return Some(std::mem::take(&mut arm.body));
                    }
                }
            }
        }
        None
    }

    fn clone_cleanup(&mut self,body:&[Statement])->Option<Vec<Statement>>{
        let cost=match ast_budget::block_cost(body){
            Ok(n)=>n,
            Err(e)=>{self.diagnostics.push(e);return None;}
        };
        if self.defer_cloned_nodes.saturating_add(cost)>ast_budget::MAX_DEFER_CLONED_NODES{
            if !self.diagnostics.iter().any(|d|d.message=="defer cleanup expansion budget exceeded"){
                self.diagnostics.push(Diagnostic{span:0..0,message:"defer cleanup expansion budget exceeded".into()});
            }
            return None;
        }
        self.defer_cloned_nodes+=cost;
        Some(body.to_vec())
    }

    fn lower_defer_block(
        &mut self,
        stmts: Vec<Statement>,
        scopes: &mut Vec<(bool, Vec<Vec<Statement>>)>,
        is_loop_body: bool,
        preserve_tail_value: bool,
        ret_type: Option<&Type>,
    ) -> Vec<Statement> {
        scopes.push((is_loop_body, Vec::new()));
        let mut out = Vec::with_capacity(stmts.len());
        let len = stmts.len();
        let mut terminated = false;

        for (idx, mut stmt) in stmts.into_iter().enumerate() {
            let is_last = idx + 1 == len;
            if let Some(defer_body) = Self::extract_defer_body(&mut stmt) {
                let lowered_defer = self.lower_defer_block(defer_body, &mut Vec::new(), false, false, ret_type);
                scopes.last_mut().expect("scope pushed").1.push(lowered_defer);
                continue;
            }
            match stmt {
                Statement::Return(val_opt) => {
                    let all_defers: Vec<Vec<Statement>> = scopes
                        .iter()
                        .rev()
                        .flat_map(|(_, list)| list.iter().rev())
                        .filter_map(|body|self.clone_cleanup(body))
                        .collect();
                    if all_defers.is_empty() {
                        out.push(Statement::Return(val_opt.map(|v| self.lower_defer_expr(v, scopes, ret_type))));
                    } else if let Some(val) = val_opt {
                        let val = self.lower_defer_expr(val, scopes, ret_type);
                        let id = self.next_sugar_id();
                        let tmp = format!("{TUPLE_BINDING_PREFIX}dret_{id}");
                        out.push(Statement::Let {
                            name: tmp.clone(),
                            ty: ret_type.cloned(),
                            value: val,
                        });
                        for cleanup in all_defers {
                            out.push(Statement::Block(cleanup));
                        }
                        out.push(Statement::Return(Some(Expr::Variable(tmp))));
                    } else {
                        for cleanup in all_defers {
                            out.push(Statement::Block(cleanup));
                        }
                        out.push(Statement::Return(None));
                    }
                    terminated = true;
                }
                Statement::Break | Statement::Continue => {
                    let mut loop_defers = Vec::new();
                    for (is_loop, list) in scopes.iter().rev() {
                        for cleanup in list.iter().rev() {
                            if let Some(body)=self.clone_cleanup(cleanup){loop_defers.push(body);}
                        }
                        if *is_loop {
                            break;
                        }
                    }
                    for cleanup in loop_defers {
                        out.push(Statement::Block(cleanup));
                    }
                    out.push(stmt);
                    terminated = true;
                }
                Statement::Block(inner) => {
                    let lowered = self.lower_defer_block(inner, scopes, false, is_last && preserve_tail_value, ret_type);
                    terminated|=Self::terminates(&lowered);
                    out.push(Statement::Block(lowered));
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    let condition = self.lower_defer_expr(condition, scopes, ret_type);
                    let then_body = self.lower_defer_block(then_body, scopes, false, is_last && preserve_tail_value, ret_type);
                    let else_body = self.lower_defer_block(else_body, scopes, false, is_last && preserve_tail_value, ret_type);
                    terminated|=Self::terminates(&then_body)&&Self::terminates(&else_body);
                    out.push(Statement::If {
                        condition,
                        then_body,
                        else_body,
                    });
                }
                Statement::While { condition, body } => {
                    let condition = self.lower_defer_expr(condition, scopes, ret_type);
                    let body = self.lower_defer_block(body, scopes, true, false, ret_type);
                    out.push(Statement::While { condition, body });
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    let iterable = self.lower_defer_expr(iterable, scopes, ret_type);
                    let body = self.lower_defer_block(body, scopes, true, false, ret_type);
                    out.push(Statement::For {
                        name,
                        iterable,
                        body,
                    });
                }
                Statement::Match { scrutinee, arms } => {
                    let scrutinee = self.lower_defer_expr(scrutinee, scopes, ret_type);
                    let arms:Vec<MatchArm> = arms
                        .into_iter()
                        .map(|arm| MatchArm {
                            pattern: arm.pattern,
                            body: self.lower_defer_block(arm.body, scopes, false, is_last && preserve_tail_value, ret_type),
                        })
                        .collect();
                    terminated|=!arms.is_empty()&&arms.iter().all(|a:&MatchArm|Self::terminates(&a.body));
                    out.push(Statement::Match { scrutinee, arms });
                }
                Statement::Let { name, ty, value } => {
                    out.push(Statement::Let {
                        name,
                        ty,
                        value: self.lower_defer_expr(value, scopes, ret_type),
                    });
                }
                Statement::Expr(expr) => {
                    let expr = self.lower_defer_expr(expr, scopes, ret_type);
                    if matches!(&expr,Expr::Case{arms,..} if !arms.is_empty()&&arms.iter().all(|a|Self::terminates(&a.body))){
                        terminated=true;
                        out.push(Statement::Expr(expr));
                        continue;
                    }
                    let (_, current_defers) = scopes.last().expect("scope");
                    if is_last && preserve_tail_value && !current_defers.is_empty() {
                        let id = self.next_sugar_id();
                        let tmp = format!("{TUPLE_BINDING_PREFIX}dval_{id}");
                        let cleanups: Vec<Vec<Statement>> =
                            current_defers.iter().rev().filter_map(|body|self.clone_cleanup(body)).collect();
                        out.push(Statement::Let {
                            name: tmp.clone(),
                            ty: None,
                            value: expr,
                        });
                        for cleanup in cleanups {
                            out.push(Statement::Block(cleanup));
                        }
                        out.push(Statement::Expr(Expr::Variable(tmp)));
                        terminated = true;
                    } else {
                        out.push(Statement::Expr(expr));
                    }
                }
            }
        }

        let (_, current_defers) = scopes.pop().expect("scope balanced");
        if !terminated && !current_defers.is_empty() {
            for cleanup in current_defers.into_iter().rev() {
                out.push(Statement::Block(cleanup));
            }
        }
        out
    }

    fn lower_defer_expr(
        &mut self,
        expr: Expr,
        scopes: &mut Vec<(bool, Vec<Vec<Statement>>)>,
        ret_type: Option<&Type>,
    ) -> Expr {
        match expr {
            Expr::Case { scrutinee, arms } => Expr::Case {
                scrutinee: Box::new(self.lower_defer_expr(*scrutinee, scopes, ret_type)),
                arms: arms
                    .into_iter()
                    .map(|arm| MatchArm {
                        pattern: arm.pattern,
                        body: self.lower_defer_block(arm.body, scopes, false, true, ret_type),
                    })
                    .collect(),
            },
            Expr::Call { callee, arguments } => Expr::Call {
                callee: Box::new(self.lower_defer_expr(*callee, scopes, ret_type)),
                arguments: arguments
                    .into_iter()
                    .map(|a| self.lower_defer_expr(a, scopes, ret_type))
                    .collect(),
            },
            Expr::Unary { operator, operand } => {
                let lowered_operand = self.lower_defer_expr(*operand, scopes, ret_type);
                // P1-10: When any `defer` is active in enclosing scopes, expand `?`
                // so early `Err`/`None` propagation executes all active defers LIFO!
                if operator == "try" {
                    let has_active_defers = scopes.iter().any(|(_, list)| !list.is_empty());
                    if has_active_defers {
                        if let Some(family) = Self::return_sum_family(ret_type) {
                            let all_defers: Vec<Vec<Statement>> = scopes
                                .iter()
                                .rev()
                                .flat_map(|(_, list)| list.iter().rev())
                        .filter_map(|body|self.clone_cleanup(body))
                                .collect();
                            let id = self.next_sugar_id();
                            let ok_var = format!("{TUPLE_BINDING_PREFIX}tok_{id}");
                            if family == "Result" {
                                let err_var = format!("{TUPLE_BINDING_PREFIX}terr_{id}");
                                let mut err_body = Vec::new();
                                for cleanup in all_defers {
                                    err_body.push(Statement::Block(cleanup));
                                }
                                err_body.push(Statement::Return(Some(Expr::Call {
                                    callee: Box::new(Expr::Variable("Err".into())),
                                    arguments: vec![Expr::Variable(err_var.clone())],
                                })));
                                return Expr::Case {
                                    scrutinee: Box::new(lowered_operand),
                                    arms: vec![
                                        MatchArm {
                                            pattern: Pattern::Variant {
                                                name: "Ok".into(),
                                                binding: Some(ok_var.clone()),
                                            },
                                            body: vec![Statement::Expr(Expr::Variable(ok_var))],
                                        },
                                        MatchArm {
                                            pattern: Pattern::Variant {
                                                name: "Err".into(),
                                                binding: Some(err_var),
                                            },
                                            body: err_body,
                                        },
                                    ],
                                };
                            } else if family == "Option" {
                                let mut none_body = Vec::new();
                                for cleanup in all_defers {
                                    none_body.push(Statement::Block(cleanup));
                                }
                                none_body.push(Statement::Return(Some(Expr::Call {
                                    callee: Box::new(Expr::Variable("None".into())),
                                    arguments: Vec::new(),
                                })));
                                return Expr::Case {
                                    scrutinee: Box::new(lowered_operand),
                                    arms: vec![
                                        MatchArm {
                                            pattern: Pattern::Variant {
                                                name: "Some".into(),
                                                binding: Some(ok_var.clone()),
                                            },
                                            body: vec![Statement::Expr(Expr::Variable(ok_var))],
                                        },
                                        MatchArm {
                                            pattern: Pattern::Variant {
                                                name: "None".into(),
                                                binding: None,
                                            },
                                            body: none_body,
                                        },
                                    ],
                                };
                            }
                        } else {
                            self.diagnostics.push(Diagnostic {
                                span: 0..0,
                                message: "`?` with active `defer` requires an explicit `Option` or `Result` return type".into(),
                            });
                        }
                    }
                }
                Expr::Unary {
                    operator,
                    operand: Box::new(lowered_operand),
                }
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => Expr::Binary {
                operator,
                left: Box::new(self.lower_defer_expr(*left, scopes, ret_type)),
                right: Box::new(self.lower_defer_expr(*right, scopes, ret_type)),
            },
            Expr::Field { base, name } => Expr::Field {
                base: Box::new(self.lower_defer_expr(*base, scopes, ret_type)),
                name,
            },
            Expr::Record { name, fields } => Expr::Record {
                name,
                fields: fields
                    .into_iter()
                    .map(|(k, v)| (k, self.lower_defer_expr(v, scopes, ret_type)))
                    .collect(),
            },
            Expr::Array(vals) => Expr::Array(
                vals.into_iter()
                    .map(|v| self.lower_defer_expr(v, scopes, ret_type))
                    .collect(),
            ),
            Expr::BinaryLiteral(vals) => Expr::BinaryLiteral(
                vals.into_iter().map(|v|self.lower_defer_expr(v,scopes,ret_type)).collect(),
            ),
            Expr::Group(inner) => {
                Expr::Group(Box::new(self.lower_defer_expr(*inner, scopes, ret_type)))
            }
            Expr::Index { base, index } => Expr::Index {
                base: Box::new(self.lower_defer_expr(*base, scopes, ret_type)),
                index: Box::new(self.lower_defer_expr(*index, scopes, ret_type)),
            },
            Expr::Slice { base, start, end } => Expr::Slice {
                base: Box::new(self.lower_defer_expr(*base, scopes, ret_type)),
                start: start.map(|s| Box::new(self.lower_defer_expr(*s, scopes, ret_type))),
                end: end.map(|e| Box::new(self.lower_defer_expr(*e, scopes, ret_type))),
            },
            Expr::Typed { expression, ty } => Expr::Typed {
                expression: Box::new(self.lower_defer_expr(*expression, scopes, ret_type)),
                ty,
            },
            Expr::MapLiteral(entries) => Expr::MapLiteral(
                entries
                    .into_iter()
                    .map(|(k, v)| (self.lower_defer_expr(k, scopes, ret_type), self.lower_defer_expr(v, scopes, ret_type)))
                    .collect(),
            ),
            Expr::Comprehension { output, qualifiers } => {
                let output = match output {
                    ComprehensionOutput::List(e) => {
                        ComprehensionOutput::List(Box::new(self.lower_defer_expr(*e, scopes, ret_type)))
                    }
                    ComprehensionOutput::Map { key, value } => ComprehensionOutput::Map {
                        key: Box::new(self.lower_defer_expr(*key, scopes, ret_type)),
                        value: Box::new(self.lower_defer_expr(*value, scopes, ret_type)),
                    },
                    ComprehensionOutput::Binary(segs) => ComprehensionOutput::Binary(
                        segs.into_iter().map(|v|self.lower_defer_expr(v,scopes,ret_type)).collect(),
                    ),
                };
                let qualifiers = qualifiers
                    .into_iter()
                    .map(|q| match q {
                        Qualifier::Generate { name, iterable } => Qualifier::Generate {
                            name,
                            iterable: self.lower_defer_expr(iterable, scopes, ret_type),
                        },
                        Qualifier::MapGenerate { key, value, iterable } => Qualifier::MapGenerate {
                            key,
                            value,
                            iterable: self.lower_defer_expr(iterable, scopes, ret_type),
                        },
                        Qualifier::BinaryGenerate { name, iterable } => Qualifier::BinaryGenerate {
                            name,
                            iterable: self.lower_defer_expr(iterable, scopes, ret_type),
                        },
                        Qualifier::Filter(cond) => {
                            Qualifier::Filter(self.lower_defer_expr(cond, scopes, ret_type))
                        }
                    })
                    .collect();
                Expr::Comprehension { output, qualifiers }
            }
            other => other,
        }
    }

    /// A declaration-owned, typed helper is the only source of a default.
    /// Generic helpers retain type variables inferable from the result,
    /// with dependencies required by their bounds.
    pub(super) fn materialize_function_defaults(&mut self,items:&mut Vec<Item>)->Result<(),Vec<Diagnostic>>{
        if self.fn_defaults.is_empty(){return Ok(());}
        let mut helpers=Vec::new();
        let mut defaults=std::mem::take(&mut self.fn_defaults);
        for item in items.iter(){
            let Item::Function(f)=item else{continue;};
            let Some(values)=defaults.remove(&(call_lowering::base_name(&f.name).to_owned(),f.params.len()))else{continue;};
            for (index,value) in values.into_iter().enumerate(){
                let Some(value)=value else{continue;};
                let ty=f.params[index].ty.clone();
                let (type_params,type_bounds,where_clause)=call_lowering::default_generics(f,&ty);
                helpers.push(Item::Function(Function{
                    name:call_lowering::default_helper_name(&f.name,index),
                    type_params,type_bounds,where_clause,is_async:false,public:false,
                    message_id:None,params:Vec::new(),output:Some(ty),
                    body:vec![Statement::Return(Some(value))],
                }));
            }
        }
        items.extend(helpers);
        Ok(())
    }

}

/// Finalize registrations after imported aliases are resolved. Idempotent.
pub(super) fn finalize_defers(program:&mut Program)->Result<(),String>{
    ast_budget::validate_program(program).map_err(|e|e.message)?;
    let mut lower=Parser::new(vec![Token{kind:Kind::Eof,span:0..0}]);
    lower.desugar_program_defers(program);
    if let Some(error)=lower.diagnostics.into_iter().next(){return Err(error.message);}
    ast_budget::validate_program(program).map_err(|e|e.message)
}
#[cfg(test)]
mod cleanup_tests{
    use super::*;
    #[test]
    fn cleanup_cannot_escape_the_enclosing_function_or_loop(){
        for source in [
            "f(): i64 -> defer begin return 1 end, 2.",
            "f(): Option<i64> -> defer Some(1)?, Some(2).",
            "f(): i64 -> defer begin break end, 2.",
        ]{
            let errors=parse(source).expect_err("escaping defer cleanup");
            assert!(errors.iter().any(|e|e.message.contains("defer cleanup cannot")),"{errors:?}");
        }
    }
    #[test]
    fn cleanup_local_loop_can_break(){
        assert!(parse("f(): i64 -> defer begin while true { break } end, 2.").is_ok());
    }
    #[test]
    fn try_with_active_defer_requires_explicit_option_or_result_return(){
        let errors = parse("f(x: Option<i64>) -> defer 1, x?.").expect_err("inferred return with defer + ?");
        assert!(errors.iter().any(|e| e.message.contains("`?` with active `defer`")), "{errors:?}");
        assert!(parse("f(x: Option<i64>): Option<i64> -> defer 1, Some(x?).").is_ok());
    }
}

#[cfg(test)]
mod optional_tests{
    use super::*;
    #[test]
    fn nested_chain_keeps_each_option_boundary(){
        let p=parse("f(x: Outer): i64 -> x.first?.second?.value ?? 9.").unwrap();
        let Item::Function(f)=&p.items[0]else{panic!("expected function")};
        let [Statement::Return(Some(Expr::Group(value)))]=f.body.as_slice()else{panic!("expected grouped value")};
        let Expr::Case{scrutinee,arms}=value.as_ref()else{panic!("outer optional")};
        assert!(matches!(scrutinee.as_ref(),Expr::Field{name,..} if name=="first"));
        let [Statement::Expr(Expr::Case{scrutinee:inner,..})]=arms[0].body.as_slice()else{panic!("inner optional")};
        assert!(matches!(inner.as_ref(),Expr::Field{name,..} if name=="second"));
    }
}
