use super::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const MAX_DEPTH: usize = 1024;
const MAX_EXPANDED_TOKENS: usize = 1_000_000;

#[derive(Clone, Debug, Default)]
pub struct MacroDefinitions(BTreeMap<(String, Option<usize>), Arc<Definition>>);

impl MacroDefinitions {
    pub(super) fn defined_names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(|(name, _)| name.as_str())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.values().map(|definition| definition.label.as_str())
    }

    pub fn source_bytes(&self) -> usize {
        self.0.values().map(|definition| definition.source_bytes).sum()
    }

    pub fn mark_exported(&mut self, name: &str, arity: Option<usize>) -> bool {
        let key = (name.to_owned(), arity);
        let Some(existing) = self.0.get(&key) else { return false; };
        let updated = Arc::new(Definition {
            label: existing.label.clone(),
            parameters: existing.parameters.clone(),
            body: existing.body.clone(),
            source_bytes: existing.source_bytes,
            exported: true,
        });
        self.0.insert(key, updated);
        true
    }

    pub fn mark_all_exported(&mut self) {
        let keys: Vec<_> = self.0.keys().cloned().collect();
        for (name, arity) in keys {
            self.mark_exported(&name, arity);
        }
    }

    pub fn is_exported(&self, name: &str, arity: Option<usize>) -> bool {
        self.0.get(&(name.to_owned(), arity)).is_some_and(|d| d.exported)
    }

    pub fn import_exported(&mut self, module: &str, other: &MacroDefinitions) {
        for ((name, arity), def) in &other.0 {
            if def.exported && !name.contains(':') {
                self.0.insert((format!("{module}:{name}"), *arity), Arc::clone(def));
            }
        }
    }

    pub fn encode_exported_binary(&self, out: &mut Vec<u8>) {
        use crate::ccm_codec::{put_var_u32, put_var_u64, put_zigzag_i64};
        let exported: Vec<_> = self.0.iter().filter(|((n, _), d)| d.exported && !n.contains(':')).collect();
        put_var_u32(out, exported.len() as u32);
        let put_str = |out: &mut Vec<u8>, s: &str| {
            put_var_u32(out, s.len() as u32);
            out.extend_from_slice(s.as_bytes());
        };
        for ((name, arity), def) in exported {
            put_str(out, name);
            match arity {
                Some(a) => { out.push(1); put_var_u32(out, *a as u32); }
                None => out.push(0),
            }
            put_str(out, &def.label);
            put_var_u32(out, def.parameters.len() as u32);
            for p in &def.parameters {
                put_str(out, p);
            }
            put_var_u32(out, def.source_bytes as u32);
            put_var_u32(out, def.body.len() as u32);
            for lex in &def.body {
                let mut flags = 0u8;
                if lex.closes_type { flags |= 1; }
                if lex.opens_return_block { flags |= 2; }
                out.push(flags);
                put_str(out, &lex.spelling);
                match &lex.token.kind {
                    Kind::Ident(s) => { out.push(1); put_str(out, s); }
                    Kind::Keyword(s) => { out.push(2); put_str(out, s); }
                    Kind::Integer(v) => { out.push(3); put_zigzag_i64(out, *v); }
                    Kind::UnsignedInteger(v) => { out.push(4); put_var_u64(out, *v); }
                    Kind::WideInteger(v) => { out.push(5); out.extend_from_slice(&v.to_le_bytes()); }
                    Kind::Float(s) => { out.push(6); put_str(out, s); }
                    Kind::String(s) => { out.push(7); put_str(out, s); }
                    Kind::Atom(s) => { out.push(8); put_str(out, s); }
                    Kind::Char(c) => { out.push(9); put_var_u32(out, *c as u32); }
                    Kind::Symbol(s) => { out.push(10); put_str(out, s); }
                    Kind::Eof => out.push(11),
                    Kind::TypedInteger { value, suffix } => {
                        out.push(12);
                        out.extend_from_slice(&value.to_le_bytes());
                        put_str(out, suffix);
                    }
                }
            }
        }
    }

    pub fn decode_exported_binary(bytes: &[u8], pos: &mut usize) -> Result<Self, String> {
        use crate::ccm_codec::{get_var_u32, get_var_u64, get_zigzag_i64};
        let get_str = |bytes: &[u8], pos: &mut usize| -> Result<String, String> {
            let len = get_var_u32(bytes, pos)? as usize;
            let end = pos.checked_add(len).ok_or("macro string overflow")?;
            let s = std::str::from_utf8(bytes.get(*pos..end).ok_or("EOF in macro string")?)
                .map_err(|_| "invalid UTF-8 in macro")?;
            *pos = end;
            Ok(s.to_owned())
        };
        let count = get_var_u32(bytes, pos)? as usize;
        if count > 65536 { return Err("macro count exceeds limit".into()); }
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let name = get_str(bytes, pos)?;
            let ar_flag = *bytes.get(*pos).ok_or("EOF in macro arity")?;
            *pos += 1;
            let arity = if ar_flag != 0 { Some(get_var_u32(bytes, pos)? as usize) } else { None };
            let label = get_str(bytes, pos)?;
            let pcount = get_var_u32(bytes, pos)? as usize;
            if pcount > 1024 { return Err("macro params exceed limit".into()); }
            let mut parameters = Vec::with_capacity(pcount);
            for _ in 0..pcount { parameters.push(get_str(bytes, pos)?); }
            let source_bytes = get_var_u32(bytes, pos)? as usize;
            let bcount = get_var_u32(bytes, pos)? as usize;
            if bcount > MAX_EXPANDED_TOKENS { return Err("macro body exceeds limit".into()); }
            let mut body = Vec::with_capacity(bcount);
            for _ in 0..bcount {
                let flags = *bytes.get(*pos).ok_or("EOF in lexeme flags")?;
                *pos += 1;
                let spelling: Arc<str> = get_str(bytes, pos)?.into();
                let ktag = *bytes.get(*pos).ok_or("EOF in lexeme kind")?;
                *pos += 1;
                let kind = match ktag {
                    1 => Kind::Ident(get_str(bytes, pos)?),
                    2 => {
                        let kw = get_str(bytes, pos)?;
                        Kind::Keyword(celc_lexer::static_keyword(&kw).ok_or_else(|| format!("unknown macro keyword {kw}"))?)
                    }
                    3 => Kind::Integer(get_zigzag_i64(bytes, pos)?),
                    4 => Kind::UnsignedInteger(get_var_u64(bytes, pos)?),
                    5 => {
                        let end = pos.checked_add(16).ok_or("macro u128 overflow")?;
                        let b = bytes.get(*pos..end).ok_or("EOF in macro u128")?;
                        *pos = end;
                        Kind::WideInteger(u128::from_le_bytes(b.try_into().unwrap()))
                    }
                    6 => Kind::Float(get_str(bytes, pos)?),
                    7 => Kind::String(get_str(bytes, pos)?),
                    8 => Kind::Atom(get_str(bytes, pos)?),
                    9 => Kind::Char(char::from_u32(get_var_u32(bytes, pos)?).ok_or("invalid macro char")?),
                    10 => {
                        let sym = get_str(bytes, pos)?;
                        Kind::Symbol(celc_lexer::static_symbol(&sym).ok_or_else(|| format!("unknown macro symbol {sym}"))?)
                    }
                    11 => Kind::Eof,
                    12 => {
                        let end = pos.checked_add(16).ok_or("macro u128 overflow")?;
                        let b = bytes.get(*pos..end).ok_or("EOF in macro u128")?;
                        *pos = end;
                        let value = u128::from_le_bytes(b.try_into().unwrap());
                        let raw_suf = get_str(bytes, pos)?;
                        let suffix = celc_lexer::static_integer_suffix(&raw_suf)
                            .ok_or_else(|| format!("unknown macro integer suffix {raw_suf}"))?;
                        Kind::TypedInteger { value, suffix }
                    }
                    other => return Err(format!("invalid macro token tag {other}")),
                };
                body.push(Lexeme {
                    token: Token { kind, span: 0..spelling.len() },
                    spelling,
                    closes_type: (flags & 1) != 0,
                    opens_return_block: (flags & 2) != 0,
                });
            }
            map.insert(
                (name, arity),
                Arc::new(Definition { label, parameters, body, source_bytes, exported: true }),
            );
        }
        Ok(MacroDefinitions(map))
    }
}

#[derive(Debug)]
struct Definition {
    label: String,
    parameters: Vec<String>,
    body: Vec<Lexeme>,
    source_bytes: usize,
    exported: bool,
}

#[derive(Clone, Debug)]
struct Lexeme {
    token: Token,
    spelling: Arc<str>,
    closes_type: bool,
    opens_return_block: bool,
}

pub struct SourceContext<'a> {
    pub file: &'a str,
    pub synthetic_prefix_bytes: usize,
    pub snippet: bool,
}

pub fn source_file_name(path: &Path) -> &str {
    path.file_name().and_then(|name| name.to_str()).unwrap_or("<source>")
}

#[derive(Default)]
pub(super) struct State<'a> {
    pub definitions: MacroDefinitions,
    pub source: &'a str,
    pub file: &'a str,
    pub source_start: usize,
    pub line_starts: Vec<usize>,
    pub module: Option<String>,
    pub function: Option<(String, usize)>,
    pub expression_depth: usize,
    spellings: Option<Vec<Arc<str>>>,
    depth: usize,
    expanded_tokens: usize,
    temporary: usize,
}

impl State<'_> {
    pub fn expanding(&self) -> bool { self.depth != 0 }
    pub fn has_spellings(&self) -> bool { self.spellings.is_some() }
}

pub fn starts_definition(tokens: &[Token]) -> bool {
    matches!(tokens, [
        Token { kind: Kind::Symbol("-"), .. },
        Token { kind: Kind::Ident(name), .. },
        ..
    ] if name == "define")
}

pub(super) fn definition_name(tokens: &[Token]) -> Option<&str> {
    if !starts_definition(tokens) { return None; }
    match tokens.get(2..) {
        Some([ Token { kind: Kind::Symbol("("), .. }, Token { kind: Kind::Ident(name), .. }, .. ]) => Some(name),
        _ => None,
    }
}

pub(super) fn builtin(name: &str) -> bool {
    matches!(name, "LINE" | "FUNC_NAME" | "FUNC_ARITY" | "MODULE" | "MODULE_STRING" | "FILE" | "CASE" | "IF")
}

fn symbol(kind: &Kind, expected: &str) -> bool {
    matches!(kind, Kind::Symbol(value) if *value == expected)
}

fn span_error(span: Range<usize>, message: impl Into<String>) -> Diagnostic {
    Diagnostic { span, message: message.into() }
}

fn stringifies(body: &[Lexeme], index: usize, parameters: &[String]) -> bool {
    if !symbol(&body[index].token.kind, "??") { return false; }
    let Some(previous) = index.checked_sub(1).and_then(|i| body.get(i)) else { return true; };
    // A token that completes the left operand makes this the infix
    // operator. In particular, a formal on the right of it is substituted
    // normally, even when there is no whitespace around the operator.
    match &previous.token.kind {
        Kind::Ident(name) if !parameters.contains(name) => {
            let before = index.checked_sub(2).and_then(|i| body.get(i));
            let before_kind = before.map(|t| &t.token.kind);
            if matches!(before_kind, Some(Kind::Symbol("." | "::" | "?"))) { return false; }
            match name.as_str() {
                "await" | "in" => true,
                // Commas in macro expression bodies can introduce another
                // operand. A braced return statement requires a semicolon.
                "return" => matches!(before_kind, Some(Kind::Keyword("begin" | "else") | Kind::Symbol(";" | "->"))) ||
                    before.is_some_and(|token| token.opens_return_block),
                "after" => body[..index - 1].iter().any(|token|
                    matches!(&token.token.kind, Kind::Ident(keyword) if keyword == "receive")),
                _ => false,
            }
        }
        Kind::Ident(_) | Kind::Integer(_) | Kind::UnsignedInteger(_) | Kind::WideInteger(_) | Kind::TypedInteger { .. } |
        Kind::Float(_) | Kind::String(_) | Kind::Atom(_) | Kind::Char(_) |
        Kind::Keyword("end") | Kind::Symbol(")" | "]" | "}" | ">>" | "?") => false,
        Kind::Symbol(">") => !previous.closes_type,
        _ => true,
    }
}

impl Parser<'_> {
    fn lexeme(&self) -> Lexeme {
        let token = self.current().clone();
        let spelling = self.macros.spellings.as_ref().map_or_else(
            || self.macros.source.get(token.span.clone()).unwrap_or("").into(),
            |spellings| Arc::clone(&spellings[self.pos]),
        );
        Lexeme { token, spelling, closes_type: false, opens_return_block: false }
    }

    // Capture complete token trees before parsing expressions. The original
    // spellings are needed even when an argument is only stringified.
    fn macro_tokens(&mut self, stop_at_comma: bool) -> Result<Vec<Lexeme>, Diagnostic> {
        let mut closers = Vec::new();
        let mut tokens = Vec::new();
        while !self.eof() {
            let kind = &self.current().kind;
            if closers.is_empty() && (symbol(kind, ")") || stop_at_comma && symbol(kind, ",")) {
                break;
            }
            let previous = self.pos.checked_sub(1).map(|index| &self.tokens[index].kind);
            let closes_type = symbol(kind, ">") && closers.last() == Some(&">");
            if !syntax_boundaries::advance_word(&self.tokens,self.pos,&mut closers){match kind {
                Kind::Symbol("(") => closers.push(")"),
                Kind::Symbol("[") => closers.push("]"),
                Kind::Symbol("{") => closers.push("}"),
                Kind::Symbol("<<") => closers.push(">>"),
                Kind::Symbol("<") if closers.last() == Some(&">") ||
                    previous.is_some_and(|kind| symbol(kind, "::")) => closers.push(">"),
                Kind::Symbol(">>") if closers.last() == Some(&">") => {
                    closers.pop();
                    if closers.last() == Some(&">") { closers.pop(); }
                }
                Kind::Symbol(">" | ">=") if closers.last() == Some(&">") => { closers.pop(); }
                Kind::Symbol(">>") if closers.last() == Some(&">>") => { closers.pop(); }
                Kind::Symbol(close @ (")" | "]" | "}")) | Kind::Keyword(close @ "end")
                    if !closers.pop().is_some_and(|expected|syntax_boundaries::matches_close(expected,close)) =>
                {
                    return self.fail("unbalanced delimiters in macro");
                }
                _ => {}
            }}
            let mut lexeme = self.lexeme();
            lexeme.closes_type = closes_type;
            if symbol(kind, "{") && matches!(&self.tokens[self.pos + 1..], [
                Token { kind: Kind::Ident(name), .. },
                Token { kind: Kind::Symbol("??"), .. },
                ..
            ] if name == "return") {
                lexeme.opens_return_block = self.first_brace_separator() == Some(";");
            }
            tokens.push(lexeme);
            self.advance();
        }
        if !closers.is_empty() { return self.fail("unclosed delimiter in macro"); }
        if tokens.is_empty() { return self.fail("expected macro expression"); }
        Ok(tokens)
    }

    pub(super) fn macro_definition(&mut self) -> Result<(), Diagnostic> {
        let start = self.current().span.start;
        self.expect("-")?;
        self.expect("define")?;
        self.expect("(")?;
        let name = self.name()?;
        if builtin(&name) { return self.fail(format!("system macro ?{name} is reserved")); }
        let mut parameters = Vec::new();
        let arity = if self.eat("(") {
            if !self.at(")") {
                loop {
                    let parameter = self.name()?;
                    if parameters.contains(&parameter) {
                        return self.fail(format!("duplicate macro parameter {parameter}"));
                    }
                    parameters.push(parameter);
                    if !self.eat(",") { break; }
                }
            }
            self.expect(")")?;
            Some(parameters.len())
        } else { None };
        self.expect(",")?;
        let body = self.macro_tokens(false)?;
        self.expect(")")?;
        let end = self.current().span.end;
        self.expect(".")?;
        for (index, lexeme) in body.iter().enumerate() {
            if stringifies(&body, index, &parameters) &&
                !matches!(body.get(index + 1).map(|next| &next.token.kind),
                    Some(Kind::Ident(parameter)) if parameters.contains(parameter))
            {
                return Err(span_error(lexeme.token.span.clone(), "?? requires a parameter of this macro"));
            }
        }
        let label = match arity {
            Some(count) => format!("macro {name}/{count}"),
            None => format!("macro {name}"),
        };
        let key = (name, arity);
        if self.macros.definitions.0.contains_key(&key) {
            return Err(span_error(start..end, format!("duplicate {label}")));
        }
        self.macros.definitions.0.insert(key, Arc::new(Definition {
            label, parameters, body, source_bytes: end - start, exported: false,
        }));
        Ok(())
    }

    fn system_macro(&self, name: &str, call: &Range<usize>) -> Result<Expr, Diagnostic> {
        let file = self.macros.file;
        let module = || self.macros.module.as_deref().unwrap_or_else(||
            file.strip_prefix('<').and_then(|value| value.strip_suffix('>'))
                .or_else(|| Path::new(file).file_stem().and_then(|stem| stem.to_str()))
                .unwrap_or("source"));
        let function = || self.macros.function.as_ref()
            .ok_or_else(|| span_error(call.clone(), format!("?{name} requires an enclosing named function or Actor handler")));
        let atom = |value: &str| {
            if value.len() > MAX_ATOM_BYTES {
                return Err(span_error(call.clone(), format!("?{name} exceeds the {MAX_ATOM_BYTES}-byte atom limit")));
            }
            Ok(Expr::Atom(value.to_owned()))
        };
        match name {
            "LINE" => Ok(Expr::Integer(self.macros.line_starts.partition_point(|start| *start <= call.start) as i64)),
            "FILE" => Ok(Expr::String(file.to_owned())),
            "MODULE" => atom(module()),
            "MODULE_STRING" => Ok(Expr::String(module().to_owned())),
            "FUNC_NAME" => atom(&function()?.0),
            "FUNC_ARITY" => Ok(Expr::Integer(function()?.1 as i64)),
            _ => unreachable!("system macro name checked before expansion"),
        }
    }

    /// Parse an embedded source expression on the same parser. This shares
    /// macro budgets, generated identifiers, lifted functions, generic scope,
    /// constants, and source locations with the enclosing function.
    pub(super) fn parse_interpolation_tokens(&mut self, tokens: Vec<Token>) -> Result<Expr, Diagnostic> {
        validate_source_tokens(&tokens).map_err(|mut errors| errors.remove(0))?;
        let previous_tokens = std::mem::replace(&mut self.tokens, tokens);
        let previous_pos = std::mem::replace(&mut self.pos, 0);
        let previous_spellings = self.macros.spellings.take();
        let previous_lookahead = self.type_lookahead.take();
        let result = self.expression(0).and_then(|value| {
            if self.eof() { Ok(value) } else { self.fail("unexpected trailing tokens in string interpolation") }
        });
        self.type_lookahead = previous_lookahead;
        self.macros.spellings = previous_spellings;
        self.pos = previous_pos;
        self.tokens = previous_tokens;
        result
    }

    fn expand_tokens(&mut self, call: Range<usize>, mut expanded: Vec<Lexeme>) -> Result<Expr, Diagnostic> {
        expanded.push(Lexeme {
            token: Token { kind: Kind::Eof, span: call }, spelling: "".into(), closes_type: false, opens_return_block: false,
        });
        let (tokens, spellings) = expanded.into_iter().map(|lexeme| (lexeme.token, lexeme.spelling)).unzip();
        let previous_tokens = std::mem::replace(&mut self.tokens, tokens);
        let previous_pos = std::mem::replace(&mut self.pos, 0);
        let previous_spellings = self.macros.spellings.replace(spellings);
        self.macros.depth += 1;
        let result = self.expression(0).and_then(|value| {
            if self.eof() { Ok(value) } else { self.fail("macro body must expand to one expression") }
        });
        self.macros.depth -= 1;
        self.macros.spellings = previous_spellings;
        self.pos = previous_pos;
        self.tokens = previous_tokens;
        result
    }

    fn builtin_call_macro(
        &mut self,
        name: &str,
        arity: Option<usize>,
        arguments: &[Vec<Lexeme>],
        call: Range<usize>,
    ) -> Result<Expr, Diagnostic> {
        if self.macros.depth == MAX_DEPTH {
            return Err(span_error(call, format!("macro expansion of ?{name} exceeds {MAX_DEPTH} nested calls")));
        }
        let generated = |kind, spelling: &str| Lexeme {
            token: Token { kind, span: call.clone() },
            spelling: spelling.into(),
            closes_type: false,
            opens_return_block: false,
        };
        let push_expr = |out: &mut Vec<Lexeme>, arg: &[Lexeme]| {
            out.push(generated(Kind::Symbol("("), ""));
            out.extend(arg.iter().cloned());
            out.push(generated(Kind::Symbol(")"), ""));
        };
        let mut expanded = Vec::new();
        match (name, arity) {
            ("CASE", Some(3)) => {
                // case (Cond) of true -> (Then); _ -> (That) end
                expanded.push(generated(Kind::Keyword("case"), "case"));
                push_expr(&mut expanded, &arguments[0]);
                expanded.push(generated(Kind::Keyword("of"), "of"));
                expanded.push(generated(Kind::Ident("true".into()), "true"));
                expanded.push(generated(Kind::Symbol("->"), "->"));
                push_expr(&mut expanded, &arguments[1]);
                expanded.push(generated(Kind::Symbol(";"), ";"));
                expanded.push(generated(Kind::Ident("_".into()), "_"));
                expanded.push(generated(Kind::Symbol("->"), "->"));
                push_expr(&mut expanded, &arguments[2]);
                expanded.push(generated(Kind::Keyword("end"), "end"));
            }
            ("CASE", Some(5)) => {
                // case (Expr) of Expect -> (Then); ExprRet -> (That) end
                expanded.push(generated(Kind::Keyword("case"), "case"));
                push_expr(&mut expanded, &arguments[0]);
                expanded.push(generated(Kind::Keyword("of"), "of"));
                expanded.extend(arguments[1].iter().cloned());
                expanded.push(generated(Kind::Symbol("->"), "->"));
                push_expr(&mut expanded, &arguments[2]);
                expanded.push(generated(Kind::Symbol(";"), ";"));
                expanded.extend(arguments[3].iter().cloned());
                expanded.push(generated(Kind::Symbol("->"), "->"));
                push_expr(&mut expanded, &arguments[4]);
                expanded.push(generated(Kind::Keyword("end"), "end"));
            }
            ("CASE", _) => {
                return Err(span_error(call, "system macro ?CASE requires 3 or 5 arguments"));
            }
            ("IF", Some(2)) => {
                // (IfTrue) andalso (DoThat)
                push_expr(&mut expanded, &arguments[0]);
                expanded.push(generated(Kind::Keyword("andalso"), "andalso"));
                push_expr(&mut expanded, &arguments[1]);
            }
            ("IF", _) => {
                return Err(span_error(call, "system macro ?IF requires 2 arguments"));
            }
            _ => unreachable!("handled by system_macro"),
        }
        self.expand_tokens(call, expanded)
    }

    pub(super) fn macro_expression(&mut self) -> Result<Expr, Diagnostic> {
        let call = self.current().span.clone();
        if self.eat("??") {
            return Err(span_error(call, "?? requires a macro parameter inside its definition"));
        }
        self.expect("?")?;
        let mut name = self.name()?;
        let qualified_remote = if self.eat("::") {
            let member = self.name()?;
            name = format!("{name}:{member}");
            true
        } else if self.eat(":") {
            return Err(span_error(
                call,
                "qualified macro calls use `::` (e.g. ?mod::MACRO), not `:`",
            ));
        } else {
            false
        };
        let mut arguments = Vec::new();
        let arity = if self.eat("(") {
            if !self.at(")") {
                loop {
                    arguments.push(self.macro_tokens(true)?);
                    if !self.eat(",") { break; }
                }
            }
            self.expect(")")?;
            Some(arguments.len())
        } else { None };
        if !qualified_remote && builtin(&name) {
            if matches!(name.as_str(), "CASE" | "IF") {
                return self.builtin_call_macro(&name, arity, &arguments, call);
            }
            if arity.is_some() { return Err(span_error(call, format!("system macro ?{name} takes no parentheses"))); }
            return self.system_macro(&name, &call);
        }
        let Some(definition) = self.macros.definitions.0.get(&(name.clone(), arity)).cloned() else {
            if qualified_remote && super::Parser::is_migrating() {
                return Ok(super::Expr::Integer(0));
            }
            let suffix = arity.map_or_else(String::new, |count| format!("/{count}"));
            return Err(span_error(call, format!("undefined macro ?{name}{suffix}")));
        };
        if self.macros.depth == MAX_DEPTH {
            return Err(span_error(call, format!("macro expansion of ?{name} exceeds {MAX_DEPTH} nested calls")));
        }
        let mut expanded = Vec::new();
        let mut body = definition.body.iter().enumerate().peekable();
        while let Some((index, lexeme)) = body.next() {
            let parameter = |kind: &Kind| match kind {
                Kind::Ident(name) => definition.parameters.iter().position(|parameter| parameter == name),
                _ => None,
            };
            let generated = |kind, spelling| Lexeme {
                token: Token { kind, span: call.clone() }, spelling, closes_type: false, opens_return_block: false,
            };
            if stringifies(&definition.body, index, &definition.parameters) {
                let (_, formal) = body.next().expect("validated stringification");
                let index = parameter(&formal.token.kind).expect("validated macro parameter");
                let parts = arguments[index].iter().filter_map(|token|
                    (!token.spelling.is_empty()).then_some(token.spelling.as_ref())).collect::<Vec<_>>();
                let text = parts.join(" ");
                let spelling = format!("{text:?}").into();
                expanded.push(generated(Kind::String(text), spelling));
            } else if symbol(&lexeme.token.kind, "?") &&
                body.peek().is_some_and(|(_, next)| matches!(next.token.kind, Kind::Ident(_)))
            {
                // A macro selector is distinct from an expression parameter.
                expanded.push(generated(lexeme.token.kind.clone(), Arc::clone(&lexeme.spelling)));
                let (_, selector) = body.next().expect("peeked macro selector");
                expanded.push(generated(selector.token.kind.clone(), Arc::clone(&selector.spelling)));
            } else if let Some(index) = parameter(&lexeme.token.kind) {
                let added = arguments[index].len().saturating_add(2);
                self.macros.expanded_tokens = self.macros.expanded_tokens.saturating_add(added);
                if self.macros.expanded_tokens > MAX_EXPANDED_TOKENS {
                    return Err(span_error(call, format!("macro expansion of ?{name} exceeds {MAX_EXPANDED_TOKENS} expanded tokens")));
                }
                expanded.push(generated(Kind::Symbol("("), "".into()));
                expanded.extend(arguments[index].iter().cloned());
                expanded.push(generated(Kind::Symbol(")"), "".into()));
            } else {
                self.macros.expanded_tokens = self.macros.expanded_tokens.saturating_add(1);
                if self.macros.expanded_tokens > MAX_EXPANDED_TOKENS {
                    return Err(span_error(call, format!("macro expansion of ?{name} exceeds {MAX_EXPANDED_TOKENS} expanded tokens")));
                }
                expanded.push(generated(lexeme.token.kind.clone(), Arc::clone(&lexeme.spelling)));
            }
        }
        self.expand_tokens(call, expanded)
    }

    pub(super) fn synthetic_macro_group(&self) -> bool {
        self.macros.spellings.as_ref().is_some_and(|spellings| spellings[self.pos].is_empty())
    }

    pub(super) fn binding_id(&mut self) -> String {
        let offset = self.current().span.start;
        if self.macros.depth == 0 { return offset.to_string(); }
        self.macros.temporary += 1;
        format!("{offset}_macro_{}", self.macros.temporary)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{parse_source, MacroDefinitions, SourceContext};

    fn parse_snippet(source: &str) -> Result<super::super::Program, Vec<super::super::Diagnostic>> {
        let context = SourceContext { file: "test.cer", synthetic_prefix_bytes: 0, snippet: false };
        parse_source(source, context, &[], &MacroDefinitions::default()).map(|(p, _)| p)
    }

    #[test]
    fn builtin_case_and_if_macros_expand_and_validate_arity() {
        let source = r#"
-ifdef(CASE).
-ifdef(IF).
main(flag: bool, opt: Option<i64>): i64 ->
    a = ?CASE(flag, 10, 20),
    b = ?CASE(opt, Some(v), v + 1, _, 0),
    ok = ?IF(flag, a > 0),
    ?CASE(ok, a + b, b).
-endif.
-endif.
"#;
        let program = parse_snippet(source).expect("builtin ?CASE and ?IF macros should parse");
        assert_eq!(program.items.len(), 1);

        let bad_case = "main(): i64 -> ?CASE(true, 1).";
        let err = parse_snippet(bad_case).expect_err("?CASE/2 must fail");
        assert!(err.iter().any(|d| d.message.contains("?CASE requires 3 or 5 arguments")));

        let bad_if = "main(): bool -> ?IF(true).";
        let err = parse_snippet(bad_if).expect_err("?IF/1 must fail");
        assert!(err.iter().any(|d| d.message.contains("?IF requires 2 arguments")));
    }
}
