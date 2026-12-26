use super::*;

impl Parser<'_> {
    pub(super) fn tuple_type(&mut self, depth: usize) -> Result<Type, Diagnostic> {
        let mut arguments = Vec::new();
        while !self.eat("}") {
            arguments.push(self.ty_bounded(depth + 1)?);
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        if arguments.is_empty() {
            return self.fail("tuple requires at least one field");
        }
        Ok(Type { name: TUPLE_TYPE.into(), arguments })
    }

    pub(super) fn tuple_literal(&mut self) -> Result<Expr, Diagnostic> {
        let mut values = Vec::new();
        while !self.eat("}") {
            values.push(self.expression(0)?);
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        let arity = values.len();
        if arity == 0 {
            return self.fail("tuple requires at least one field");
        }
        Ok(Expr::Record {
            name: TUPLE_TYPE.into(),
            fields: values.into_iter().enumerate().map(|(index, value)| (tuple_field(arity, index), value)).collect(),
        })
    }

    pub(super) fn starts_tuple_statement(&self) -> bool {
        !self.is_brace_statement_block()
    }

    /// Distinguish a comma-separated statement/expression block `{ stmt1, stmt2 }`
    /// from a tuple literal `{ expr1, expr2 }`.
    pub(super) fn is_brace_statement_block(&self) -> bool {
        self.is_brace_statement_block_inner(self.pos, true)
    }

    /// Check whether `{ ... }` at `brace_pos` remains a statement block even
    /// after legacy `;` separators are rewritten to `,`.
    pub(super) fn is_brace_statement_block_without_semis(&self, brace_pos: usize) -> bool {
        self.is_brace_statement_block_inner(brace_pos, false)
    }

    fn is_brace_statement_block_inner(&self, brace_pos: usize, count_semi: bool) -> bool {
        if !matches!(self.tokens.get(brace_pos).map(|t| &t.kind), Some(Kind::Symbol("{"))) {
            return false;
        }
        if matches!(self.tokens.get(brace_pos + 1).map(|t| &t.kind), Some(Kind::Symbol("}"))) {
            return true;
        }
        let after_short_lambda_bar = brace_pos > 0
            && matches!(self.tokens[brace_pos - 1].kind, Kind::Symbol("|"));
        let mut closers: Vec<&'static str> = Vec::new();
        let mut at_item_start = true;
        for index in brace_pos + 1..self.tokens.len() {
            let token = &self.tokens[index];
            if closers.is_empty() {
                match &token.kind {
                    Kind::Symbol("}") | Kind::Eof => return false,
                    Kind::Symbol(";") => {
                        if count_semi {
                            return true;
                        }
                        at_item_start = true;
                        continue;
                    }
                    Kind::Symbol(",") => {
                        at_item_start = true;
                        continue;
                    }
                    Kind::Symbol("=" | "+=" | "-=" | "*=" | "/=" | "%=") => return true,
                    _ => {}
                }
                if at_item_start {
                    at_item_start = false;
                    if self.starts_defer_statement_at(index) {
                        return true;
                    }
                    if self.starts_return_statement_at(index) {
                        let next_is_sep = matches!(
                            self.tokens.get(index + 1).map(|t| &t.kind),
                            Some(Kind::Symbol("," | "}"))
                        );
                        if !next_is_sep || after_short_lambda_bar {
                            return true;
                        }
                    }
                    match &token.kind {
                        Kind::Keyword("while" | "for" | "begin") => return true,
                        Kind::Ident(s) if matches!(s.as_str(), "while" | "for" | "break" | "continue") => {
                            return true;
                        }
                        Kind::Keyword("if") if !self.if_at_has_fallback(index) => return true,
                        _ => {}
                    }
                }
            }
            if syntax_boundaries::advance_word(&self.tokens, index, &mut closers) {
                continue;
            }
            match token.kind {
                Kind::Symbol("{" | "#{") => closers.push("}"),
                Kind::Symbol("(") => closers.push(")"),
                Kind::Symbol("[") => closers.push("]"),
                Kind::Symbol("<<") => closers.push(">>"),
                Kind::Symbol(close @ ("}" | ")" | "]" | ">>")) | Kind::Keyword(close @ "end")
                    if closers
                        .last()
                        .is_some_and(|expected| syntax_boundaries::matches_close(expected, close)) =>
                {
                    closers.pop();
                }
                Kind::Eof => break,
                _ => {}
            }
        }
        false
    }

    fn if_at_has_fallback(&self, if_pos: usize) -> bool {
        let mut closers: Vec<&'static str> = Vec::new();
        for index in if_pos + 1..self.tokens.len() {
            let token = &self.tokens[index];
            if closers.is_empty() {
                if matches!(token.kind, Kind::Keyword("end") | Kind::Eof) {
                    return false;
                }
                let is_underscore = matches!(&token.kind, Kind::Ident(s) if s == "_")
                    || matches!(token.kind, Kind::Symbol("_"));
                let is_true = matches!(&token.kind, Kind::Ident(s) if s == "true")
                    || matches!(token.kind, Kind::Keyword("true"));
                if (is_underscore || is_true)
                    && matches!(self.tokens.get(index + 1).map(|t| &t.kind), Some(Kind::Symbol("->")))
                {
                    return true;
                }
            }
            if syntax_boundaries::advance_word(&self.tokens, index, &mut closers) {
                continue;
            }
            match token.kind {
                Kind::Symbol("{" | "#{") => closers.push("}"),
                Kind::Symbol("(") => closers.push(")"),
                Kind::Symbol("[") => closers.push("]"),
                Kind::Symbol("<<") => closers.push(">>"),
                Kind::Symbol(close @ ("}" | ")" | "]" | ">>")) | Kind::Keyword(close @ "end")
                    if closers
                        .last()
                        .is_some_and(|expected| syntax_boundaries::matches_close(expected, close)) =>
                {
                    closers.pop();
                }
                Kind::Eof => break,
                _ => {}
            }
        }
        false
    }

    pub(super) fn first_brace_separator(&self) -> Option<&'static str> {
        let mut closers = Vec::new();
        for index in self.pos + 1..self.tokens.len() {
            let token = &self.tokens[index];
            if syntax_boundaries::advance_word(&self.tokens, index, &mut closers) {
                continue;
            }
            match token.kind {
                Kind::Symbol("{" | "#{") => closers.push("}"),
                Kind::Symbol("(") => closers.push(")"),
                Kind::Symbol("[") => closers.push("]"),
                Kind::Symbol("<<") => closers.push(">>"),
                Kind::Symbol(close @ ("}" | ")" | "]" | ">>")) | Kind::Keyword(close @ "end")
                    if closers
                        .last()
                        .is_some_and(|expected| syntax_boundaries::matches_close(expected, close)) =>
                {
                    closers.pop();
                }
                Kind::Symbol(separator @ ("," | ";" | "}")) if closers.is_empty() => {
                    return Some(separator);
                }
                Kind::Eof => break,
                _ => {}
            }
        }
        None
    }
}
