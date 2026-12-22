//! Bounded line/block Shell protocol; prompts only on an interactive terminal.
#[path = "shell_cli/input.rs"]
mod input;
use super::*;
use std::io::{BufRead, IsTerminal};
use crate::shell::{Config, Session};
use cel_distributed::{cookie::Cookie, rpc_node};
use celc_lexer::{Kind, Token, tokenize};
use celc_mir::value_wire::{ListReader, ListTail};
use celc_parser::list_patterns::LINKED_LIST;

const HELP: &str = "help()./h()., bindings()., definitions()., drop(\"name\")., reset()., quit()./q().\n\
pwd()., ls()., cd(\"dir\")., memory()., l(\"mod\"). (Erlang-style aliases; auto-loads user_default.cer if present).\n\
load(\"app.math\"). checks and loads a module from --module-root (default: .).\n\
A qualified module call searches -pa directories, the module root, -pz directories and CEL_CODE_PATH (or UCELL_CODE_PATH).\n\
observer:start(). opens the VM Observer on 127.0.0.1:8080. Use observer:start(Port). to select a port. observer:stop(). closes it.\n\
reload(). checks all loaded modules and their dependencies before replacing them together.\n\
modules(). lists explicit imports and all loaded modules, including dependencies.\n\
node(). displays the local name; nodes(). lists connected visible peers.\n\
setcookie(\"secret\"). sets the cookie for new connections on a named Shell.\n\
reset(). clears bindings, definitions, modules, and local Actors.\n\
:eval <expr>, :exports <mod>, :purge <mod> run sandboxed eval, inspect exports, and soft-purge old module code.\n\
:dump [file] writes a healthy runtime snapshot (default: cel_snapshot.dump); inspect with `cel crash-dump <file>`.\n\
End every Shell submission with '.' (use ',' between expressions, ';' between branches).\n\
Use the arrow keys to edit earlier lines or recall a submission. Tab completes names and lists matches.\n\
Use abort() or :abort to discard pending multiline input.\n\
Use user_default::help(). to call a session operation shadowed by a user definition.\n\
Statements and expressions retain root bindings, including across implicit suspension.\n\
Submit function, type, and actor definitions separately from expressions.\n\
Define macros with -define(name, expression). and expand with ?name.\n\
Use -ifdef(NAME). or -ifndef(NAME)., optionally -else., and close with -endif.";

// Session operations are dispatched only for a complete, standalone call.
fn command<'a>(tokens: &'a [Token], session: &Session) -> Option<(&'a str, Option<&'a str>)> {
    let [body @ .., Token { kind: Kind::Eof, .. }] = tokens else { return None };
    let (body, terminated) = match body {
        [body @ .., Token { kind: Kind::Symbol("." | ";"), .. }] => (body, true),
        _ => (body, false),
    };
    let (body, explicit) = match body {
        [Token { kind: Kind::Ident(namespace), .. }, Token { kind: Kind::Symbol("::"), .. }, rest @ ..]
            if namespace == "user_default" => (rest, true),
        _ => (body, false),
    };
    let result = match body {
        [Token { kind: Kind::Ident(name), .. }, Token { kind: Kind::Symbol("("), .. },
            Token { kind: Kind::Symbol(")"), .. }]
            if name == "abort" || (terminated && matches!(name.as_str(), "help" | "h" | "bindings" | "definitions" | "modules" | "reload" | "reset" | "quit" | "q" | "node" | "nodes" | "setcookie" | "set_cookie" | "pwd" | "ls" | "memory")) =>
            Some((name.as_str(), None)),
        [Token { kind: Kind::Ident(name), .. }, Token { kind: Kind::Symbol("("), .. },
            Token { kind: Kind::String(argument), .. }, Token { kind: Kind::Symbol(")"), .. }]
            if terminated && matches!(name.as_str(), "load" | "l" | "drop" | "setcookie" | "set_cookie" | "cd") => Some((name.as_str(), Some(argument.as_str()))),
        _ => None,
    };
    result.filter(|(name, _)| explicit || !session.has_user_name(name))
}

fn needs_more_input(tokens: &[Token]) -> bool {
    use celc_parser::syntax_boundaries::{self as boundary,WordBoundary};
    let mut closers=Vec::new();
    let mut function_type=false;
    for (index,token) in tokens.iter().enumerate(){
        if boundary::starts_lambda(&tokens[index..]){
            closers.push(("lambda",false));continue;
        }
        let top=closers.last().map(|(close,_)|*close);
        if let Some(word)=boundary::word_boundary(tokens,index,top){
            match word{
                WordBoundary::Open(close)=>{
                    if token.kind==Kind::Keyword("begin")&&top==Some("lambda"){closers.pop();}
                    closers.push((close,token.kind==Kind::Keyword("if")));
                }
                WordBoundary::Switch(close)=>{*closers.last_mut().unwrap()=(close,false);}
            }
            continue;
        }
        match token.kind {
            Kind::Symbol(":") if closers.last().is_some_and(|(close, _)| *close == "lambda") =>
                closers.last_mut().unwrap().1 = true,
            Kind::Symbol(":") if closers.is_empty() && index > 0 && tokens[index - 1].kind == Kind::Symbol(")") =>
                function_type = true,
            Kind::Symbol("->") => {
                if let Some(&("lambda", typed)) = closers.last() {
                    closers.pop();
                    if typed || !celc_parser::legacy_arrow_tail(&tokens[index + 1..]) {
                        closers.push(("end", false));
                    }
                } else if let Some((_, expecting_arrow)) = closers.last_mut() {
                    *expecting_arrow = false;
                } else if function_type || !celc_parser::legacy_arrow_tail(&tokens[index + 1..]) {
                    closers.push((".", false));
                }
            }
            Kind::Symbol("{") => {
                if matches!(closers.last(), Some(&("lambda", _))) { closers.pop(); }
                if closers.last() == Some(&("end", true)) {
                    let map = index.checked_sub(1).is_some_and(|previous| tokens[previous].kind == Kind::Symbol("#"));
                    let record = matches!(tokens.get(index + 1).map(|token| &token.kind), Some(Kind::Ident(_))) &&
                        matches!(tokens.get(index + 2).map(|token| &token.kind), Some(Kind::Symbol(":")));
                    if !map && !record { return false; }
                }
                closers.push(("}", false));
            }
            Kind::Symbol(".") if closers.last() == Some(&(".", false)) &&
                !tokens.get(index + 1).is_some_and(|next| matches!(next.kind, Kind::Ident(_)) && token.span.end == next.span.start) =>
                { closers.pop(); }
            Kind::Symbol("(") => closers.push((")", false)),
            Kind::Symbol("[") => closers.push(("]", false)),
            Kind::Symbol("<<") => closers.push((">>", false)),
            Kind::Symbol(">>") if closers.last() == Some(&(">>", false)) => { closers.pop(); }
            Kind::Symbol(close @ ("}" | ")" | "]")) | Kind::Keyword(close @ "end") if !closers.pop().is_some_and(|(expected,_)|boundary::matches_close(expected,close)) => { return false; },
            _ => {}
        }
    }
    let has_terminator = matches!(
        tokens,
        [.., Token { kind: Kind::Symbol("."), .. }, Token { kind: Kind::Eof, .. }]
    );
    let const_terminated = matches!(tokens.first().map(|t| &t.kind), Some(Kind::Keyword("const")))
        && matches!(tokens, [.., Token {kind: Kind::Symbol(";"), ..}, Token {kind: Kind::Eof, ..}]);
    !closers.is_empty() || !(has_terminator || const_terminated)
}
fn write_line(text: &str) -> bool {
    let mut output = io::stdout().lock();
    writeln!(output, "{text}").and_then(|()| output.flush()).is_ok()
}
pub(crate) fn format_shell_banner(schedulers: usize, check_only: bool) -> String {
    let vsn = celc_project::RUNTIME_VERSION;
    let ptr_bits = usize::BITS;
    let target = celc_project::BUILD_TARGET;
    let cpus = crate::default_schedulers().max(1);
    let workers = schedulers.max(1);
    let mode_tag = if check_only { " [check-only]" } else { "" };
    format!(
        "Cel {vsn} [cel-vm] [{ptr_bits}-bit] [{target}] [smp:{workers}:{cpus}] [jit:cranelift]{mode_tag}\n\nCshell V{vsn} (press Ctrl+G to abort, type help(). for help)"
    )
}

fn event(name: &str, detail: &str, json: bool) -> bool {
    if !json { return write_line(detail); }
    let mut writer = Json::new();
    let result = (|| {
        writer.raw("{\"event\":")?; writer.string(name)?;
        writer.raw(",\"protocol\":\"cer-shell-v1\"")?;
        if name == "ready" {
            writer.raw(",\"version\":")?;
            writer.string(celc_project::RUNTIME_VERSION)?;
        }
        writer.raw(",\"detail\":")?;
        writer.string(detail)?; writer.raw("}")
    })();
    result.is_ok() && write_line(&writer.text)
}
fn response(id: u64, result: std::result::Result<Execution, Vec<Diagnostic>>, json: bool, raw_shape: Option<&ValueShape>) -> bool {
    if !json {
        return plain_response(result, raw_shape).is_ok();
    }
    let fallback = "{\"ok\":false,\"exitCode\":1,\"result\":null,\"stdout\":\"\",\"diagnostics\":[{\"stage\":\"output\",\"code\":\"E_JSON_LIMIT\",\"message\":\"Shell result exceeds report limit\"}],\"checkedOnly\":false,\"resultType\":null,\"stats\":null}";
    let encoded = encode_report(&result).unwrap_or_else(|()| fallback.into());
    let mut writer = Json::new();
    if writer.raw(&format!("{{\"requestId\":\"{id}\",")).and_then(|()| writer.raw(&encoded[1..])).is_err() {
        return write_line(&format!("{{\"requestId\":\"{id}\",{}", &fallback[1..]));
    }
    write_line(&writer.text)
}
// Unlike a one-shot command, semantic failure must not be confused with
// stdout failure. Use fallible writes so a broken pipe closes the Shell.
fn plain_response(result: std::result::Result<Execution, Vec<Diagnostic>>, raw_shape: Option<&ValueShape>) -> io::Result<()> {
    let mut output = io::stdout().lock();
    let mut errors = io::stderr().lock();
    match result {
        Err(diagnostics) => for diagnostic in diagnostics {
            if let Some(location) = diagnostic.location {
                writeln!(errors, "{}:{}: {}: {}", location.line, location.column, diagnostic.code, diagnostic.message)?;
            } else { writeln!(errors, "{}: {}", diagnostic.code, diagnostic.message)?; }
        },
        Ok(execution) if execution.checked_only => {
            writeln!(output, "checked: {}", result_type_name(execution.result_type.as_ref()))?;
        }
        Ok(execution) => {
            output.write_all(&execution.outcome.output)?;
            if let Some(error) = execution.outcome.error { writeln!(errors, "{}: {error}", error.code())?; }
            else if let (Some(shape), Some(value)) = (execution.result_type, execution.outcome.reply) {
                match value {
                    Value::I64(value) => writeln!(output, "{value}")?,
                    Value::U64(value) => writeln!(output, "{value}")?,
                    Value::Bool(value) => writeln!(output, "{value}")?,
                    value => {
                        let mut writer = Json::new();
                        if display_value(&mut writer,&shape,raw_shape.unwrap_or(&shape),&value).is_err() { writeln!(errors, "E_JSON_LIMIT: result exceeds display limit")?; }
                        else { writeln!(output, "{}", writer.text)?; }
                    }
                }
            }
        }
    }
    output.flush()?; errors.flush()
}
pub(super) fn display_value(writer:&mut Json,shape:&ValueShape,raw_shape:&ValueShape,value:&Value)->std::result::Result<(),()>{
    if crate::code_server::term::is_term_shape(raw_shape) || crate::code_server::term::is_term_shape(shape) {
        return display_term(writer, raw_shape, value);
    }
    if let ValueShape::Enum { name, variants } = shape {
        if name.strip_prefix(LINKED_LIST).is_some_and(|suffix| suffix.starts_with('<')) {
            let Some((_, Some(ValueShape::Struct { fields, .. }))) = variants.get(1) else { return Err(()); };
            let Some((_, head_shape)) = fields.first() else { return Err(()); };
            return display_list(writer, head_shape, raw_shape, value);
        }
    }
    if let (ValueShape::Struct{fields,..},ValueShape::Struct{fields:raw_fields,..},Value::Record(values))=(shape,raw_shape,value){
        if shape.is_tuple(){
            writer.raw("{")?;
            for (index,(((_,shape),(_,raw_shape)),value)) in fields.iter().zip(raw_fields).zip(values).enumerate(){
                if index!=0{writer.raw(", ")?;}
                display_value(writer,shape,raw_shape,value)?;
            }
            return writer.raw("}");
        }
    }
    match value{
        Value::I64(value)=>writer.raw(&value.to_string()),
        Value::U64(value)=>writer.raw(&value.to_string()),
        Value::Float(value)=>writer.raw(&value.to_string()),
        Value::Wide(value)=>writer.raw(&value.to_string()),
        Value::Bool(value)=>writer.raw(if *value { "true" } else { "false" }),
        Value::Text(text)=>writer.string(text),
        Value::Atom(name)=>display_quoted(writer, name.chars()),
        Value::Char(character)=>{
            writer.raw("c")?;
            display_quoted(writer, std::iter::once(*character))
        }
        Value::Bytes(bytes)=>display_bytes(writer, bytes.as_slice()),
        Value::Array(items)|Value::Slice(items)=>{
            let elem_shape = match shape {
                ValueShape::Array(inner, _) | ValueShape::Slice(inner) | ValueShape::Vector(inner) => inner.as_ref(),
                _ => shape,
            };
            let raw_elem = match raw_shape {
                ValueShape::Array(inner, _) | ValueShape::Slice(inner) | ValueShape::Vector(inner) => inner.as_ref(),
                _ => raw_shape,
            };
            display_sequence(writer, elem_shape, raw_elem, items)
        }
        Value::Vector { elements, .. }=>{
            let elem_shape = match shape {
                ValueShape::Vector(inner) | ValueShape::Array(inner, _) | ValueShape::Slice(inner) => inner.as_ref(),
                _ => shape,
            };
            let raw_elem = match raw_shape {
                ValueShape::Vector(inner) | ValueShape::Array(inner, _) | ValueShape::Slice(inner) => inner.as_ref(),
                _ => raw_shape,
            };
            display_sequence(writer, elem_shape, raw_elem, elements.as_slice())
        }
        Value::Map(entries)=>{
            let (key_shape, val_shape) = map_entry_shapes(shape).unwrap_or((shape, shape));
            let (raw_key, raw_val) = map_entry_shapes(raw_shape).unwrap_or((raw_shape, raw_shape));
            writer.raw("#{")?;
            for (index, (k, v)) in entries.iter().enumerate() {
                if index != 0 { writer.raw(", ")?; }
                display_value(writer, key_shape, raw_key, k)?;
                writer.raw(" => ")?;
                display_value(writer, val_shape, raw_val, v)?;
            }
            writer.raw("}")
        }
        Value::None=>writer.raw("None"),
        Value::Some(inner)=>{
            let (s, rs) = match (shape, raw_shape) {
                (ValueShape::Option(a), ValueShape::Option(b)) => (a.as_ref(), b.as_ref()),
                _ => (shape, raw_shape),
            };
            writer.raw("Some(")?;
            display_value(writer, s, rs, inner)?;
            writer.raw(")")
        }
        Value::Ok(inner)=>{
            let (s, rs) = match (shape, raw_shape) {
                (ValueShape::Result(a, _), ValueShape::Result(b, _)) => (a.as_ref(), b.as_ref()),
                _ => (shape, raw_shape),
            };
            writer.raw("Ok(")?;
            display_value(writer, s, rs, inner)?;
            writer.raw(")")
        }
        Value::Err(inner)=>{
            let (s, rs) = match (shape, raw_shape) {
                (ValueShape::Result(_, a), ValueShape::Result(_, b)) => (a.as_ref(), b.as_ref()),
                _ => (shape, raw_shape),
            };
            writer.raw("Err(")?;
            display_value(writer, s, rs, inner)?;
            writer.raw(")")
        }
        _=>writer.value(shape,value),
    }
}
fn map_entry_shapes(shape: &ValueShape) -> Option<(&ValueShape, &ValueShape)> {
    let ValueShape::Map(entry) = shape else { return None; };
    let ValueShape::Struct { fields, .. } = entry.as_ref() else { return None; };
    let (_, key_shape) = fields.first()?;
    let (_, val_shape) = fields.get(1)?;
    Some((key_shape, val_shape))
}
fn display_sequence(
    writer: &mut Json, elem_shape: &ValueShape, raw_elem: &ValueShape, items: &[Value],
) -> std::result::Result<(), ()> {
    writer.raw("[")?;
    for (index, item) in items.iter().enumerate() {
        if index != 0 { writer.raw(", ")?; }
        display_value(writer, elem_shape, raw_elem, item)?;
    }
    writer.raw("]")
}
fn display_bytes(writer: &mut Json, bytes: &[u8]) -> std::result::Result<(), ()> {
    writer.raw("<<")?;
    for (index, byte) in bytes.iter().enumerate() {
        if index != 0 { writer.raw(", ")?; }
        writer.raw(&byte.to_string())?;
    }
    writer.raw(">>")
}
fn display_term(writer: &mut Json, raw_shape: &ValueShape, value: &Value) -> std::result::Result<(), ()> {
    use crate::code_server::term as ct;
    let Value::Variant { tag, payload } = value else {
        return writer.value(raw_shape, value);
    };
    match (*tag, payload.as_deref()) {
        (ct::TAG_NIL, None) => writer.raw("nil"),
        (ct::TAG_BOOL, Some(Value::Bool(b))) => writer.raw(if *b { "true" } else { "false" }),
        (ct::TAG_INT | ct::TAG_I8 | ct::TAG_I16 | ct::TAG_I32, Some(Value::I64(n))) => writer.raw(&n.to_string()),
        (ct::TAG_UINT | ct::TAG_U8 | ct::TAG_U16 | ct::TAG_U32, Some(Value::U64(n))) => writer.raw(&n.to_string()),
        (ct::TAG_I128 | ct::TAG_U128, Some(Value::Wide(w))) => writer.raw(&w.to_string()),
        (ct::TAG_FLOAT | ct::TAG_F32, Some(Value::Float(f))) => writer.raw(&f.to_string()),
        (ct::TAG_ATOM, Some(Value::Atom(name))) => display_quoted(writer, name.chars()),
        (ct::TAG_STR, Some(Value::Text(text))) => writer.string(text),
        (ct::TAG_BIN, Some(Value::Bytes(bytes))) => display_bytes(writer, bytes.as_slice()),
        (ct::TAG_CHAR, Some(Value::Char(ch))) => {
            writer.raw("c")?;
            display_quoted(writer, std::iter::once(*ch))
        }
        (ct::TAG_LIST, Some(Value::Vector { elements, .. })) => {
            writer.raw("[")?;
            for (index, cell) in elements.as_slice().iter().enumerate() {
                if index != 0 { writer.raw(", ")?; }
                let unpacked = ct::unpack_heap_term_for_shape(cell, raw_shape).map_err(|_| ())?;
                display_term(writer, raw_shape, &unpacked)?;
            }
            writer.raw("]")
        }
        (ct::TAG_TUPLE, Some(Value::Vector { elements, .. })) => {
            writer.raw("{")?;
            for (index, cell) in elements.as_slice().iter().enumerate() {
                if index != 0 { writer.raw(", ")?; }
                let unpacked = ct::unpack_heap_term_for_shape(cell, raw_shape).map_err(|_| ())?;
                display_term(writer, raw_shape, &unpacked)?;
            }
            writer.raw("}")
        }
        (ct::TAG_MAP, Some(Value::Map(entries))) => {
            writer.raw("#{")?;
            for (index, (k, v)) in entries.iter().enumerate() {
                if index != 0 { writer.raw(", ")?; }
                display_value(writer, &ValueShape::Atom, &ValueShape::Atom, k)?;
                writer.raw(" => ")?;
                let unpacked = ct::unpack_heap_term_for_shape(v, raw_shape).map_err(|_| ())?;
                display_term(writer, raw_shape, &unpacked)?;
            }
            writer.raw("}")
        }
        _ => writer.value(raw_shape, value),
    }
}
fn display_list(
    writer: &mut Json, head_shape: &ValueShape, raw_shape: &ValueShape, value: &Value,
) -> std::result::Result<(), ()> {
    writer.raw("[")?;
    let Some((head, mut tail)) = ListTail::first(value).map_err(|_| ())? else { return writer.raw("]"); };
    let reader = ListReader::new(raw_shape).map_err(|_| ())?;
    display_value(writer, head_shape, reader.head_shape, head)?;
    while let Some((head, next)) = tail.next(&reader).map_err(|_| ())? {
        writer.raw(", ")?;
        display_value(writer, head_shape, reader.head_shape, &head)?;
        tail = next;
    }
    writer.raw("]")
}
fn display_quoted(writer: &mut Json, characters: impl Iterator<Item = char>) -> std::result::Result<(), ()> {
    writer.raw("'")?;
    let mut encoded = [0; 4];
    for character in characters {
        writer.raw(match character {
            '\\' => "\\\\", '\'' => "\\'", '\n' => "\\n",
            '\r' => "\\r", '\t' => "\\t", '\0' => "\\0",
            other => other.encode_utf8(&mut encoded),
        })?;
    }
    writer.raw("'")
}
fn metadata(session: &Session, definitions: bool, json: bool) -> bool {
    if !json {
        let lines = if definitions { session.definitions().into_iter().map(str::to_owned).collect::<Vec<_>>() }
            else { session.bindings().into_iter().map(|(name, shape)| format!("{name}: {}", type_name(&session.display_shape(shape)))).collect() };
        return write_line(&lines.join("\n"));
    }
    let mut writer = Json::new();
    let result = (|| {
        writer.raw(if definitions { "{\"event\":\"definitions\",\"definitions\":[" } else { "{\"event\":\"bindings\",\"bindings\":[" })?;
        if definitions {
            for (index, name) in session.definitions().iter().enumerate() {
                if index != 0 { writer.raw(",")?; } writer.string(name)?;
            }
        } else {
            for (index, (name, shape)) in session.bindings().iter().enumerate() {
                if index != 0 { writer.raw(",")?; }
                writer.raw("{\"name\":")?; writer.string(name)?;
                writer.raw(",\"type\":")?; writer.string(&type_name(&session.display_shape(shape)))?; writer.raw("}")?;
            }
        }
        writer.raw("],\"checkedOnly\":")?;
        writer.raw(if session.check_only() { "true}" } else { "false}" })
    })();
    result.is_ok() && write_line(&writer.text)
}
fn module_metadata(session: &Session, json: bool) -> bool {
    let keys = session.modules();
    let has_local = |short: &str| keys.contains(&short);
    let imports: Vec<_> = session.module_imports().iter()
        .map(|key| celc_project::code_path::display_name(key, has_local)).collect();
    let modules: Vec<_> = keys.iter()
        .map(|key| celc_project::code_path::display_name(key, has_local)).collect();
    if !json {
        return write_line(&format!("imports: {}\nall modules: {}",
            if imports.is_empty() { "(none)".into() } else { imports.join(", ") },
            if modules.is_empty() { "(none)".into() } else { modules.join(", ") }));
    }
    let mut writer = Json::new();
    let result = (|| {
        writer.raw("{\"event\":\"modules\",\"imports\":[")?;
        for (index, name) in imports.iter().enumerate() {
            if index != 0 { writer.raw(",")?; } writer.string(name)?;
        }
        writer.raw("],\"allmodules\":[")?;
        for (index, name) in modules.iter().enumerate() {
            if index != 0 { writer.raw(",")?; } writer.string(name)?;
        }
        writer.raw("],\"checkedOnly\":")?;
        writer.raw(if session.check_only() { "true}" } else { "false}" })
    })();
    result.is_ok() && write_line(&writer.text)
}
fn shell_code_expr(op: &str, arg: &str) -> String {
    let quoted = serde_json::to_string(arg).unwrap_or_else(|_| "\"\"".to_owned());
    format!("std::code::{op}({quoted}).")
}
fn module_name(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut bytes = part.bytes();
        matches!(bytes.next(), Some(byte) if byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}
fn read_line(input: &mut impl BufRead) -> std::result::Result<Option<String>, String> {
    let mut bytes = Vec::new();
    loop {
        let chunk = input.fill_buf().map_err(|error| error.to_string())?;
        if chunk.is_empty() { if bytes.is_empty() { return Ok(None); } break; }
        let count = chunk.iter().position(|byte| *byte == b'\n').map_or(chunk.len(), |index| index + 1);
        if bytes.len().saturating_add(count) > MAX_SOURCE_BYTES { return Err("Shell input line exceeds source size limit".into()); }
        let complete = chunk[count - 1] == b'\n';
        bytes.extend_from_slice(&chunk[..count]); input.consume(count);
        if complete { break; }
    }
    String::from_utf8(bytes).map(Some).map_err(|_| "Shell input must be UTF-8".into())
}
fn shell_value(shape: ValueShape, value: Value, checked: bool) -> Execution {
    let mut outcome = crate::asynchronous::empty_outcome();
    if !checked { outcome.reply = Some(value); }
    Execution { result_type: Some(shape), outcome, checked_only: checked }
}

fn set_cookie(
    config: Option<&rpc_node::Config>, node: &mut Option<rpc_node::Node>,
    argument: Option<&str>, checked: bool,
) -> std::result::Result<Execution, Vec<Diagnostic>> {
    let error = |message| vec![Diagnostic::new("node", "E_SHELL_NODE", message)];
    let secret = argument.ok_or_else(|| error("usage: setcookie(\"secret\")".to_owned()))?;
    let config = config.ok_or_else(|| error("setcookie() requires shell --node NAME".to_owned()))?;
    let cookie = Cookie::new(secret.as_bytes()).map_err(|e| error(e.to_string()))?;
    if !checked {
        if let Some(node) = node {
            node.set_cookie(cookie).map_err(error)?;
        } else {
            *node = Some(config.start_shell(Some(cookie)).map_err(error)?);
        }
    }
    Ok(shell_value(ValueShape::Bool, Value::Bool(true), checked))
}

fn write_prompt(output: &mut impl Write, sequence: u64, name: Option<&str>, continuing: bool) -> io::Result<()> {
    if continuing {
        write!(output, "... ")?;
    } else {
        if let Some(name) = name { write!(output, "({name})")?; }
        write!(output, "{sequence}> ")?;
    }
    output.flush()
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JclTrigger {
    CtrlG,
    #[cfg(any(unix, test))]
    CtrlC,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JclDecision {
    Continue,
    Interrupt,
    Quit,
}

fn run_jcl_prompt(
    trigger: JclTrigger,
    running: &std::sync::atomic::AtomicBool,
    started: std::time::Instant,
    input: &mut impl std::io::BufRead,
    output: &mut impl Write,
) -> JclDecision {
    let banner = match trigger {
        JclTrigger::CtrlG => "User switch command (h for help)",
        #[cfg(any(unix, test))]
        JclTrigger::CtrlC => "BREAK: (i)nterrupt foreground job, (c)ontinue, (j)obs, (q)uit",
    };
    let _ = writeln!(output, "{banner}");
    let _ = output.flush();
    let mut line = String::new();
    loop {
        let _ = write!(output, " --> ");
        let _ = output.flush();
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => return JclDecision::Continue,
            Ok(_) => {}
        }
        match line.trim() {
            "i" | "interrupt" => return JclDecision::Interrupt,
            "c" | "continue" | "" => return JclDecision::Continue,
            "q" | "a" | "quit" | "abort" => return JclDecision::Quit,
            "j" | "jobs" => {
                let state = if running.load(std::sync::atomic::Ordering::Acquire) {
                    format!("running ({} ms)", started.elapsed().as_millis())
                } else {
                    "idle".to_owned()
                };
                let _ = writeln!(output, "   1* [foreground eval] {state}");
                let _ = output.flush();
            }
            "h" | "?" | "help" => {
                let _ = writeln!(output, "  i  - interrupt current foreground evaluation");
                let _ = writeln!(output, "  c  - continue / return to shell");
                let _ = writeln!(output, "  j  - list foreground job status");
                let _ = writeln!(output, "  q  - interrupt and quit shell");
                let _ = output.flush();
            }
            other => {
                let _ = writeln!(output, "unknown JCL command `{other}`; type h for help");
                let _ = output.flush();
            }
        }
    }
}

/// Run a foreground `Session::submit_with_shape` on a scoped worker thread while
/// the caller thread monitors for Ctrl+G (0x07) / Ctrl+C (0x03) without blocking.
/// Returns `(submission_result, quit_requested)`.
#[cfg(test)]
#[allow(clippy::type_complexity)]
fn submit_with_job_control<F, R, W>(
    session: &mut Session,
    source: &str,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut poll_control: F,
    mut jcl_input: R,
    mut jcl_output: W,
) -> (std::result::Result<(Execution, Option<ValueShape>), Vec<Diagnostic>>, bool)
where
    F: FnMut() -> Option<u8>,
    R: std::io::BufRead,
    W: Write,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    cancel.store(false, Ordering::Release);
    let running = AtomicBool::new(true);
    let started = std::time::Instant::now();
    let mut quit_requested = false;

    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let out = session.submit_with_shape(source);
            running.store(false, Ordering::Release);
            out
        });

        while running.load(Ordering::Acquire) {
            let Some(byte) = poll_control() else {
                continue;
            };
            let trigger = match byte {
                0x07 => JclTrigger::CtrlG,
                0x03 => JclTrigger::CtrlC,
                _ => continue,
            };
            match run_jcl_prompt(trigger, &running, started, &mut jcl_input, &mut jcl_output) {
                JclDecision::Continue => {}
                JclDecision::Interrupt => {
                    cancel.store(true, Ordering::Release);
                    break;
                }
                JclDecision::Quit => {
                    cancel.store(true, Ordering::Release);
                    quit_requested = true;
                    break;
                }
            }
        }

        worker.join().unwrap_or_else(|_| {
            Err(vec![Diagnostic::new("shell", "E_PANIC", "foreground evaluation worker panicked")])
        })
    });

    cancel.store(false, Ordering::Release);
    (result, quit_requested)
}

fn apply_type_ahead(
    bytes: &[u8],
    draft: &mut String,
    requests: &mut std::collections::VecDeque<String>,
    session: &Session,
) {
    if bytes.is_empty() {
        return;
    }
    let decoded = String::from_utf8_lossy(bytes);
    let mut saw_newline = false;
    for ch in decoded.chars() {
        match ch {
            '\r' | '\n' => {
                draft.push('\n');
                saw_newline = true;
            }
            '\x08' | '\x7f' => {
                draft.pop();
            }
            '\t' => draft.push('\t'),
            c if !c.is_control() => draft.push(c),
            _ => {}
        }
    }
    if saw_newline {
        if input::in_legacy_block(draft) {
            if input::legacy_body(draft).is_some() {
                requests.push_back(std::mem::take(draft));
            }
        } else if input::line_command(draft, session) {
            requests.push_back(std::mem::take(draft));
        } else {
            let parts = input::frames(draft, session);
            for range in parts.requests {
                requests.push_back(draft[range].trim_start().to_owned());
            }
            draft.drain(..parts.tail);
        }
    }
}

#[cfg(unix)]
type InteractiveSubmitOutcome = (
    std::result::Result<(Execution, Option<ValueShape>), Vec<Diagnostic>>,
    bool,
    Vec<u8>,
);

#[cfg(unix)]
fn submit_interactive_unix(
    session: &mut Session,
    source: &str,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> InteractiveSubmitOutcome {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    cancel.store(false, Ordering::Release);
    let running = AtomicBool::new(true);
    let started = std::time::Instant::now();
    let mut quit_requested = false;
    let mut type_ahead = Vec::new();
    let stdin_fd = io::stdin().as_raw_fd();

    struct RunningGuard<'a>(&'a AtomicBool);
    impl Drop for RunningGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let _guard = RunningGuard(&running);
            session.submit_with_shape(source)
        });

        // Defer raw-mode entry briefly; once in raw mode (TCSANOW), buffer any non-control
        // bytes so type-ahead input typed during long tasks is preserved for the next prompt.
        let mut raw_guard: Option<super::shell_line_editor::RawModeGuard> = None;
        while running.load(Ordering::Acquire) && !worker.is_finished() {
            if raw_guard.is_none() && started.elapsed() >= Duration::from_millis(120) {
                raw_guard = super::shell_line_editor::RawModeGuard::enter(stdin_fd).ok();
            }
            let byte = if raw_guard.is_some() {
                super::shell_line_editor::poll_raw_byte(stdin_fd, 15).ok().flatten()
            } else {
                std::thread::sleep(Duration::from_millis(10));
                None
            };
            let Some(byte) = byte else { continue; };
            let trigger = match byte {
                0x07 => JclTrigger::CtrlG,
                0x03 => JclTrigger::CtrlC,
                other => {
                    type_ahead.push(other);
                    continue;
                }
            };
            // Drop raw mode while reading cooked JCL command lines.
            raw_guard = None;
            let mut err = io::stderr().lock();
            let _ = writeln!(err);
            let mut input = io::stdin().lock();
            let decision = run_jcl_prompt(trigger, &running, started, &mut input, &mut err);
            drop(input);
            drop(err);
            match decision {
                JclDecision::Continue => {
                    if running.load(Ordering::Acquire) {
                        raw_guard = super::shell_line_editor::RawModeGuard::enter(stdin_fd).ok();
                    }
                }
                JclDecision::Interrupt => {
                    cancel.store(true, Ordering::Release);
                    break;
                }
                JclDecision::Quit => {
                    cancel.store(true, Ordering::Release);
                    quit_requested = true;
                    break;
                }
            }
        }
        drop(raw_guard);

        worker.join().unwrap_or_else(|_| {
            Err(vec![Diagnostic::new("shell", "E_PANIC", "foreground evaluation worker panicked")])
        })
    });

    cancel.store(false, Ordering::Release);
    (result, quit_requested, type_ahead)
}

pub(super) fn run(parsed: Arguments) -> i32 {
    crate::crash_dump::install_panic_dump_hook(Some(crate::crash_dump::DEFAULT_CRASH_DUMP_PATH));
    let config = Config { options: parsed.options, check_only: parsed.runtime.check_only,
        request_timeout: Duration::from_millis(parsed.timeout_ms.unwrap_or(30_000)),
        code_path: parsed.runtime.code_path.clone(), module_root: parsed.module_root.unwrap_or_else(|| ".".into()), schedulers: parsed.runtime.schedulers, max_actors: parsed.runtime.max_actors, io: parsed.runtime.io, allow_node: parsed.runtime.node.is_some() };
    let eval_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut session = match Session::new(config) { Ok(session) => session, Err(errors) => return render(Err(errors), parsed.json) };
    session.set_cancel_flag(Some(std::sync::Arc::clone(&eval_cancel)));
    let node_config = parsed.runtime.node;
    let node_name = node_config.as_ref().map(|config| config.name.as_str());
    let mut node = None;
    if let Some(config) = &node_config {
        if !session.check_only() && (config.local_dev || config.cookie_env.is_some()) {
            match config.start_shell(None) {
                Ok(started) => node = Some(started),
                Err(error) => return render(Err(vec![Diagnostic::new("node", "E_SHELL_NODE", error)]), parsed.json),
            }
        }
    }
    let stdin = io::stdin();
    let interactive = stdin.is_terminal() && !parsed.json;
    let editing = interactive && super::shell_line_editor::LineEditor::supports_editing();
    let mut editor = super::shell_line_editor::LineEditor::new();
    let banner_workers = parsed.runtime.schedulers;
    if interactive {
        if !write_line(&format_shell_banner(banner_workers, session.check_only())) {
            return 1;
        }
    } else if parsed.json
        && !event(
            "ready",
            if session.check_only() {
                "Shell static check session"
            } else {
                "cel Shell; help() for commands"
            },
            true,
        )
    {
        return 1;
    }
    let mut draft = String::new();
    let mut requests = std::collections::VecDeque::new();
    let mut next = 1u64;
    let mut sequence = 1u64;
    let mut failed = false;
    loop {
        let Some(line) = requests.pop_front() else {
            if editing {
                let mut prompt_buf = Vec::new();
                if write_prompt(&mut prompt_buf, sequence, node_name, false).is_err() { return 1; }
                let prompt = String::from_utf8_lossy(&prompt_buf);
                match editor.read_line(&prompt, &draft, |prefix| session.completion_candidates(prefix),
                    |source| input::ready(source, &session)) {
                    Ok(super::shell_line_editor::ReadOutcome::Line(text)) => draft = text,
                    Ok(super::shell_line_editor::ReadOutcome::Interrupted) => { draft.clear(); continue; }
                    Ok(super::shell_line_editor::ReadOutcome::Jcl(text)) => {
                        let idle = std::sync::atomic::AtomicBool::new(false);
                        match run_jcl_prompt(JclTrigger::CtrlG, &idle, std::time::Instant::now(),
                            &mut stdin.lock(), &mut io::stderr().lock()) {
                            JclDecision::Continue => draft = text,
                            JclDecision::Interrupt => draft.clear(),
                            JclDecision::Quit => return 0,
                        }
                        continue;
                    }
                    Ok(super::shell_line_editor::ReadOutcome::Eof) => {
                        if draft.is_empty() {
                            return if !failed || !session.check_only() { 0 } else { 1 };
                        }
                        response(next, Err(vec![Diagnostic::new("protocol", "E_SHELL_BLOCK", "EOF before multiline submission was complete")]), parsed.json, None);
                        return 1;
                    }
                    Err(error) => { response(next, Err(vec![Diagnostic::new("input", "E_INPUT", error.to_string())]), parsed.json, None); return 1; }
                }
            } else {
                if interactive && write_prompt(&mut io::stdout().lock(), sequence, node_name, !draft.is_empty()).is_err() { return 1; }
                match read_line(&mut stdin.lock()) {
                    Ok(Some(text)) => draft.push_str(&text),
                    Ok(None) if draft.is_empty() => {
                        return if (!parsed.json || event("closed", "eof", true)) && !(session.check_only() && failed) { 0 } else { 1 };
                    }
                    Ok(None) => {
                        response(next, Err(vec![Diagnostic::new("protocol", "E_SHELL_BLOCK", "EOF before multiline submission was complete")]), parsed.json, None);
                        return 1;
                    }
                    Err(error) => { response(next, Err(vec![Diagnostic::new("input", "E_INPUT", error)]), parsed.json, None); return 1; }
                }
            }
            if draft.len() > MAX_SOURCE_BYTES {
                response(next, Err(vec![Diagnostic::new("input", "E_SOURCE_LIMIT", "Shell multiline submission exceeds source size limit")]), parsed.json, None);
                return 1;
            }
            if input::aborts_draft(&draft, &session) {
                draft.clear();
                if !event("aborted", "multiline submission discarded", parsed.json) { return 1; }
                continue;
            }
            if input::in_legacy_block(&draft) {
                if input::legacy_body(&draft).is_none() { continue; }
                requests.push_back(std::mem::take(&mut draft));
            } else if input::line_command(&draft, &session) {
                requests.push_back(std::mem::take(&mut draft));
            } else {
                let parts = input::frames(&draft, &session);
                for range in parts.requests {
                    requests.push_back(draft[range].trim_start().to_owned());
                }
                draft.drain(..parts.tail);
            }
            continue;
        };
        if editing { editor.push_history(line.trim_end()); }
        let trimmed = line.trim();
        let line_tokens = tokenize(&line);
        let call = line_tokens.as_deref().ok().and_then(|tokens| command(tokens, &session));
        let legacy = {
            match trimmed {
                ":help" | ":bindings" | ":definitions" | ":modules" | ":reset" | ":quit" | ":reload" | ":dump" =>
                    Some((&trimmed[1..], None)),
                _ => match trimmed.split_whitespace().next() {
                    Some(":load") => Some(("load", Some(trimmed[5..].trim()))),
                    Some(":drop") if trimmed.starts_with(":drop ") => Some(("drop", Some(trimmed[5..].trim()))),
                    Some(":eval") => Some(("eval", Some(trimmed[5..].trim()))),
                    Some(":exports") => Some(("exports", Some(trimmed[8..].trim()))),
                    Some(":purge") => Some(("purge", Some(trimmed[6..].trim()))),
                    Some(":dump") => Some(("dump", Some(trimmed[5..].trim()))),
                    _ => None,
                },
            }
        };
        let operation = call.or(legacy);
        if operation.is_some() { sequence = sequence.saturating_add(1); }
        match operation {
            Some(("abort", _)) => { if !event("aborted", "multiline submission discarded", parsed.json) { return 1; } continue; }
            Some(("quit" | "q", _)) => return if (!parsed.json || event("closed", "quit", true)) && !(session.check_only() && failed) { 0 } else { 1 },
            Some(("help" | "h", _)) => { if !event("help", HELP, parsed.json) { return 1; } continue; }
            Some(("bindings" | "definitions", _)) => { if !metadata(&session, operation == Some(("definitions", None)), parsed.json) { return 1; } continue; }
            Some(("modules", _)) => { if !module_metadata(&session, parsed.json) { return 1; } continue; }
            Some(("reset", _)) => {
                session.reset();
                if !event("reset", "bindings, definitions, modules, and session resources cleared", parsed.json) { return 1; }
                continue;
            }
            Some(("drop", Some(name))) => {
                let removed = session.drop_binding(name);
                if !event(if removed { "dropped" } else { "missing" }, name, parsed.json) { return 1; }
                continue;
            }
            Some(("pwd", _)) => {
                match std::env::current_dir() {
                    Ok(dir) => { if !event("pwd", &dir.display().to_string(), parsed.json) { return 1; } }
                    Err(err) => { if !response(next, Err(vec![Diagnostic::new("shell", "E_PWD", err.to_string())]), parsed.json, None) { return 1; } }
                }
                continue;
            }
            Some(("ls", _)) => {
                match std::fs::read_dir(".") {
                    Ok(rd) => {
                        let mut entries: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| {
                            let mut name = e.file_name().to_string_lossy().into_owned();
                            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { name.push('/'); }
                            name
                        }).collect();
                        entries.sort();
                        if !event("ls", &entries.join("\n"), parsed.json) { return 1; }
                    }
                    Err(err) => { if !response(next, Err(vec![Diagnostic::new("shell", "E_LS", err.to_string())]), parsed.json, None) { return 1; } }
                }
                continue;
            }
            Some(("cd", Some(dir))) => {
                match std::env::set_current_dir(dir).and_then(|_| std::env::current_dir()) {
                    Ok(cur) => { if !event("cd", &cur.display().to_string(), parsed.json) { return 1; } }
                    Err(err) => { if !response(next, Err(vec![Diagnostic::new("shell", "E_CD", err.to_string())]), parsed.json, None) { return 1; } }
                }
                continue;
            }
            Some(("memory", _)) => {
                let rss = std::fs::read_to_string("/proc/self/status").ok()
                    .and_then(|txt| txt.lines().find(|l| l.starts_with("VmRSS:")).map(|l| l.trim().to_owned()))
                    .unwrap_or_else(|| "VmRSS: unavailable".to_owned());
                if !event("memory", &rss, parsed.json) { return 1; }
                continue;
            }
            Some(("dump", target)) => {
                let path_str = target.filter(|s| !s.is_empty()).unwrap_or(crate::crash_dump::DEFAULT_SNAPSHOT_PATH);
                let handle = session.observer_handle();
                match crate::crash_dump::write_healthy_snapshot(std::path::Path::new(path_str), handle.as_ref(), "shell :dump") {
                    Ok(_) => {
                        if !event("dump", &format!("runtime snapshot written to {path_str}"), parsed.json) { return 1; }
                    }
                    Err(err) => {
                        if !response(next, Err(vec![Diagnostic::new("dump", "E_DUMP", err)]), parsed.json, None) { return 1; }
                    }
                }
                continue;
            }
            _ => {}
        }
        let source = input::legacy_body(&line).unwrap_or_else(|| input::group_body(&line));
        let Some(after) = next.checked_add(1) else { return 1; };
        if operation.is_none() { sequence = sequence.saturating_add(1); }
        let id = next; next = after;
        let mut raw_shape = None;
        let result = match operation {
            Some(("load" | "l", Some(name))) if module_name(name) => session.load_module(name),
            Some(("load" | "l", _)) => Err(vec![Diagnostic::new("protocol", "E_PROTOCOL", "usage: load(\"app.math\") with one dotted module name")]),
            Some(("reload", _)) => session.reload_modules(),
            Some(("node", _)) => Ok(shell_value(ValueShape::HeapText,
                Value::Text(node_name.unwrap_or("nonode@nohost").to_owned()), session.check_only())),
            Some(("nodes", _)) => {
                let elements: Vec<_> = node.as_ref().into_iter().flat_map(|node| node.endpoint.handle().visible_nodes())
                    .map(|name| Value::Text(name.to_string())).collect();
                Ok(shell_value(ValueShape::Vector(Box::new(ValueShape::HeapText)),
                    Value::Vector { capacity: elements.len(), elements: elements.into() }, session.check_only()))
            }
            Some(("setcookie" | "set_cookie", argument)) =>
                set_cookie(node_config.as_ref(), &mut node, argument, session.check_only()),
            Some(("eval", Some(expr))) if !expr.is_empty() => {
                let call = shell_code_expr("eval", expr);
                session.submit_with_shape(&call).map(|(execution, shape)| {
                    raw_shape = shape;
                    execution
                })
            }
            Some(("eval", _)) => Err(vec![Diagnostic::new("protocol", "E_PROTOCOL", "usage: :eval <expression>")]),
            Some(("exports", Some(name))) if module_name(name) => {
                let call = shell_code_expr("exports", name);
                session.submit_with_shape(&call).map(|(execution, shape)| {
                    raw_shape = shape;
                    execution
                })
            }
            Some(("exports", _)) => Err(vec![Diagnostic::new("protocol", "E_PROTOCOL", "usage: :exports <module>")]),
            Some(("purge", Some(name))) if module_name(name) => {
                let call = shell_code_expr("soft_purge", name);
                session.submit_with_shape(&call).map(|(execution, shape)| {
                    raw_shape = shape;
                    execution
                })
            }
            Some(("purge", _)) => Err(vec![Diagnostic::new("protocol", "E_PROTOCOL", "usage: :purge <module>")]),
            _ if source.trim_start().starts_with(':') => Err(vec![Diagnostic::new("protocol", "E_PROTOCOL", "unknown Shell command; use help()")]),
            _ => {
                #[cfg(unix)]
                let (sub_res, quit_after, type_ahead) = if interactive {
                    submit_interactive_unix(&mut session, source, &eval_cancel)
                } else {
                    (session.submit_with_shape(source), false, Vec::new())
                };
                #[cfg(not(unix))]
                let (sub_res, quit_after, type_ahead) = (session.submit_with_shape(source), false, Vec::new());
                if quit_after {
                    return 0;
                }
                if !type_ahead.is_empty() {
                    apply_type_ahead(&type_ahead, &mut draft, &mut requests, &session);
                }
                sub_res.map(|(execution, shape)| {
                    raw_shape = shape;
                    execution
                })
            }
        };
        failed |= !matches!(&result, Ok(execution) if execution.outcome.error.is_none());
        if !response(id, result, parsed.json, raw_shape.as_ref()) { return 1; }
    }
}

#[cfg(test)]
mod tests {
    use super::{needs_more_input, tokenize, write_prompt};

    #[test]
    fn shell_dynamic_code_shortcuts_work_end_to_end() {
        let mut session = crate::shell::Session::new(crate::shell::Config::default()).unwrap();
        let eval_call = super::shell_code_expr("eval", "20 + 22");
        let eval_res = session.submit(&eval_call).unwrap();
        assert_eq!(eval_res.outcome.reply, Some(celc_mir::sum_layout::Value::Ok(Box::new(celc_mir::sum_layout::Value::Text("\"42\"".into())))));

        let load_res = session.submit(r#"std::code::load_source("sh_mod", "module sh_mod; export [inc/1]; fn inc(x:i64)->i64{return x+1;}")"#).unwrap();
        assert_eq!(load_res.outcome.reply, Some(celc_mir::sum_layout::Value::Ok(Box::new(celc_mir::sum_layout::Value::Text("sh_mod".into())))));

        let exports_call = super::shell_code_expr("exports", "sh_mod");
        let exports_res = session.submit(&exports_call).unwrap();
        assert_eq!(exports_res.outcome.error, None);

        let purge_call = super::shell_code_expr("soft_purge", "sh_mod");
        let purge_res = session.submit(&purge_call).unwrap();
        assert_eq!(purge_res.outcome.reply, Some(celc_mir::sum_layout::Value::Ok(Box::new(celc_mir::sum_layout::Value::Bool(true)))));

        // Dynamic Mod:Fun(Args), Mod:FunVar(Args), apply(M, F, [...]), and eval(S).
        let term_int = |n: i64| {
            celc_mir::sum_layout::Value::Ok(Box::new(celc_mir::sum_layout::Value::Variant {
                tag: 2,
                payload: Some(Box::new(celc_mir::sum_layout::Value::I64(n))),
            }))
        };
        session.submit("m = 'sh_mod'.").unwrap();
        let dyn_call = session.submit("m:inc(41).").unwrap();
        assert_eq!(
            dyn_call.outcome.reply,
            Some(term_int(42)),
            "{:?}",
            dyn_call.outcome.error
        );
        session.submit("f = 'inc'.").unwrap();
        let dyn_var_call = session.submit("m:f(9).").unwrap();
        assert_eq!(
            dyn_var_call.outcome.reply,
            Some(term_int(10)),
            "{:?}",
            dyn_var_call.outcome.error
        );
        let apply_call = session.submit("apply(m, f, [99]).").unwrap();
        assert_eq!(
            apply_call.outcome.reply,
            Some(term_int(100)),
            "{:?}",
            apply_call.outcome.error
        );
        let eval_short = session.submit(r#"eval("6 * 7")."#).unwrap();
        assert_eq!(
            eval_short.outcome.reply,
            Some(celc_mir::sum_layout::Value::Ok(Box::new(celc_mir::sum_layout::Value::Text("\"42\"".into())))),
            "{:?}",
            eval_short.outcome.error
        );
        session.submit("x = 41.").unwrap();
        let dyn_var_arg = session.submit("m:inc(x).").unwrap();
        assert_eq!(
            dyn_var_arg.outcome.reply,
            Some(term_int(42)),
            "{:?}",
            dyn_var_arg.outcome.error
        );
        session.submit(r#"s = "sh_mod"."#).unwrap();
        let str_len = session.submit("string:len(s).").unwrap();
        assert_eq!(str_len.outcome.reply, Some(celc_mir::sum_layout::Value::U64(6)));
        // User-defined `eval` shadows the built-in shell shortcut.
        session.submit("fn eval(x: i64) -> i64 { return x + 100; }").unwrap();
        let shadowed = session.submit("eval(5).").unwrap();
        assert_eq!(shadowed.outcome.reply, Some(celc_mir::sum_layout::Value::I64(105)));
    }

    #[test]
    fn prompt_shows_the_sequence_and_optional_node() {
        let mut output = Vec::new();
        write_prompt(&mut output, 1, None, false).unwrap();
        write_prompt(&mut output, 2, Some("shell@localhost"), false).unwrap();
        write_prompt(&mut output, 2, Some("shell@localhost"), true).unwrap();
        assert_eq!(output, b"1> (shell@localhost)2> ... ");
    }

    #[test]
    fn conditional_submission_waits_for_end_and_period_and_rejects_old_braces_immediately() {
        assert!(needs_more_input(&tokenize("if flag -> 42;\n").unwrap()));
        assert!(needs_more_input(&tokenize("if flag -> 42; _ -> 0 end\n").unwrap()));
        assert!(!needs_more_input(&tokenize("if flag -> 42; _ -> 0 end.").unwrap()));
        assert!(!needs_more_input(&tokenize("if flag { 42 } else { 0 }").unwrap()));
    }

    #[test]
    fn assignment_and_expressions_wait_for_trailing_period() {
        assert!(needs_more_input(&tokenize("n: u64 =\n").unwrap()));
        assert!(needs_more_input(&tokenize("n: u64 = 0\n").unwrap()));
        assert!(needs_more_input(&tokenize("x = 1,\ny = x + 2,\ny\n").unwrap()));
        assert!(needs_more_input(&tokenize("Some({a, b}) =\n").unwrap()));
        assert!(needs_more_input(&tokenize("bnot 0\n").unwrap()));
        assert!(!needs_more_input(&tokenize("bnot 0.").unwrap()));
        assert!(!needs_more_input(&tokenize("n: u64 = 0.").unwrap()));
        assert!(!needs_more_input(&tokenize("x = 1,\ny = x + 2,\ny.").unwrap()));
    }

    #[test]
    fn arrow_functions_and_pipes_wait_for_their_own_terminators() {
        for source in ["add(n: i64): i64 ->\n", "add(n: i64): i64 -> n + 1\n",
            "1 |>\n", "1 |> add()\n", "1 |>>\n", "1 |>> add()\n", "fn (x) -> x * 2 end\n", "actor Counter version 2 {}\n"] {
            assert!(needs_more_input(&tokenize(source).unwrap()), "{source}");
        }
        for source in ["add(n: i64): i64 -> n + 1.", "add(41).",
            "1 |> add().", "1 |>> add().", "fn (x) -> x * 2 end.", "actor Counter version 2 {}."] {
            assert!(!needs_more_input(&tokenize(source).unwrap()), "{source}");
        }
    }

    #[test]
    fn a_record_returned_by_an_arrow_function_keeps_its_period() {
        let mut session = crate::shell::Session::new(Default::default()).unwrap();
        session.submit("struct Point { x: i64 }.").unwrap();
        session.submit("make(): Point -> Point { x: 42 }.").unwrap();
        let answer = session.submit("make().x.").unwrap();
        assert_eq!(answer.outcome.reply, Some(celc_mir::sum_layout::Value::I64(42)));
    }

    #[test]
    fn binary_patterns_and_values_can_continue_across_lines() {
        assert!(needs_more_input(&tokenize("<<head,\n").unwrap()));
        assert!(needs_more_input(&tokenize("<<head, rest/binary>> = <<1,\n").unwrap()));
        assert!(needs_more_input(&tokenize("<<head, rest/binary>> = <<1, 2>>\n").unwrap()));
        assert!(!needs_more_input(&tokenize("<<head, rest/binary>> = <<1, 2>>.").unwrap()));
        assert!(!needs_more_input(&tokenize("value: Option<Vec<i64>> = None.").unwrap()));
    }

    #[test]
    fn shell_loads_io_and_node_libraries_without_executing_their_operations() {
        use crate::shell::{Config, Session};
        use celc_mir::sum_layout::Value;
        let mut session = Session::new(Config { schedulers: 1, io: None, ..Config::default() }).unwrap();
        session.load_module("math").unwrap();
        session.submit("f = fn_ref(abs_f64).").unwrap();
        for module in ["distributed", "dns", "fs", "http1", "http2", "http3", "node_message", "tcp", "tls", "ws"] {
            session.load_module(module).unwrap_or_else(|e| panic!("load {module}: {e:?}"));
        }
        session.submit("packet = tcp::Packet::Packet4.").unwrap();
        session.reload_modules().unwrap();
        let reply = session.submit("case packet of tcp::Packet::Packet4 -> 42; _ -> 0 end.").unwrap();
        assert_eq!(reply.outcome.reply, Some(Value::I64(42)));
        for (expression, code) in [
            ("fs:size(\"unused\").", "E_IO_DISABLED"),
            ("distributed:self_node().", "E_NODE_DISABLED"),
        ] {
            let errors = session.submit(expression).err().expect("operation requires a host service");
            assert!(errors.iter().any(|e| e.code == code), "{errors:?}");
        }
        assert_eq!(session.submit("f(-4.0) == 4.0.").unwrap().outcome.reply, Some(Value::Bool(true)));
    }

    #[test]
    fn session_accepts_period_terminated_blocks_and_std_debug_module() {
        use crate::shell::{Config, Session};
        use celc_mir::sum_layout::Value;
        let mut session = Session::new(Config::default()).expect("session");
        let exec = session.submit("x = 1,\ny = x + 2,\ny.").expect("comma sequence ending with .");
        assert_eq!(exec.outcome.reply, Some(Value::I64(3)));
        let exec = session.submit("if x > 0 -> y * 10; _ -> 0 end.").expect("branch ending with .");
        assert_eq!(exec.outcome.reply, Some(Value::I64(30)));
        session.load_module("std.debug").expect("load std.debug module");
        let trace = session.submit("std.debug.stacktrace().").expect("call std.debug.stacktrace()");
        let Some(Value::Text(text)) = trace.outcome.reply else {
            panic!("expected stacktrace text, got reply={:?} error={:?}", trace.outcome.reply, trace.outcome.error);
        };
        assert!(text.contains("__cel_shell_entry"), "got: {text}");
        let printed = session.submit("std.debug.print_stacktrace().").expect("call std.debug.print_stacktrace()");
        let out = String::from_utf8_lossy(&printed.outcome.output);
        assert!(out.contains("__cel_shell_entry"), "got stdout: {out:?}");
    }

    #[test]
    fn native_shell_display_atom_arrays_heterogeneous_containers_and_completions() {
        use crate::shell::{Config, Session};
        let mut session = Session::new(Config::default()).expect("session");
        let render_expr = |session: &mut Session, expr: &str| -> String {
            let (exec, raw_shape) = session.submit_with_shape(expr).unwrap_or_else(|e| panic!("{expr} failed: {e:?}"));
            assert!(exec.outcome.error.is_none(), "{expr} runtime error: {:?}", exec.outcome.error);
            let shape = exec.result_type.expect("result shape");
            let value = exec.outcome.reply.expect("result value");
            let mut writer = super::Json::new();
            super::display_value(&mut writer, &shape, raw_shape.as_ref().unwrap_or(&shape), &value).expect("display");
            writer.text
        };

        // 1. Native formatting for homogeneous arrays & maps
        assert_eq!(render_expr(&mut session, "[1, 1, 2, 3]."), "[1, 1, 2, 3]");
        assert_eq!(render_expr(&mut session, "#{1 => 1, 2 => 3, 3 => 1}."), "#{1 => 1, 2 => 3, 3 => 1}");

        // 2. Atom arrays
        assert_eq!(render_expr(&mut session, "['df']."), "['df']");
        assert_eq!(render_expr(&mut session, "['ok', 'err']."), "['ok', 'err']");

        // 3. Homogeneous arrays remain native Array (not Vec<Term>), zero overhead
        let (hom_exec, _) = session.submit_with_shape("[1, 2, 3].").unwrap();
        assert!(matches!(hom_exec.result_type, Some(celc_mir::sum_layout::ValueShape::Array(_, 3))));
        let (hom_map, _) = session.submit_with_shape("#{1 => 10, 2 => 20}.").unwrap();
        assert!(matches!(hom_map.result_type, Some(celc_mir::sum_layout::ValueShape::Map(_))));
        assert!(matches!(hom_map.outcome.reply, Some(celc_mir::sum_layout::Value::Map(ref m)) if matches!(m.iter().next(), Some((_, celc_mir::sum_layout::Value::I64(10))))));

        // 4. Heterogeneous arrays & maps auto-promote to Term and render natively
        assert_eq!(render_expr(&mut session, r#"[1, 1, 2, "3"]."#), r#"[1, 1, 2, "3"]"#);
        assert_eq!(render_expr(&mut session, r#"[1, 'ok', true, "hi"]."#), r#"[1, 'ok', true, "hi"]"#);
        assert_eq!(render_expr(&mut session, r#"#{1 => 1, 2 => "432", 3 => {1, 1}}."#), r#"#{1 => 1, 2 => "432", 3 => {1, 1}}"#);

        // 5. Tab completion candidates for modules, module functions, commands, bindings
        session.submit("my_val = 42.").unwrap();
        let top = session.completion_candidates("my_");
        assert!(top.contains(&"my_val".to_owned()), "got: {top:?}");
        let std_mods = session.completion_candidates("std.ma");
        assert!(std_mods.contains(&"std.math".to_owned()), "got: {std_mods:?}");
        assert!(std_mods.contains(&"std.maps".to_owned()), "got: {std_mods:?}");
        let list_fns = session.completion_candidates("std.lists.");
        assert!(list_fns.iter().any(|c| c.starts_with("std.lists.")), "got: {list_fns:?}");
        let legacy_cmds = session.completion_candidates(":he");
        assert_eq!(legacy_cmds, vec![":help".to_owned()]);
    }
}

#[cfg(test)]
mod maybe_boundary_tests{
 use super::*;
 #[test]
 fn shell_waits_for_maybe_end_but_not_an_extra_else_end(){
  for source in ["maybe Some(n) ?= x,","maybe Some(n) ?= x, n else None -> 0"]{
   assert!(needs_more_input(&tokenize(source).unwrap()));
  }
  assert!(!needs_more_input(&tokenize("maybe Some(n) ?= x, n else None -> 0 end.").unwrap()));
  assert!(!needs_more_input(&tokenize("maybe Some(n) ?= x, n end.").unwrap()));
 }

    #[test]
    fn ctrl_g_interrupts_long_foreground_eval_while_background_actor_keeps_responding() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg = crate::shell::Config {
            request_timeout: std::time::Duration::from_secs(30),
            ..Default::default()
        };
        let mut session = crate::shell::Session::new(cfg).unwrap();
        session.set_cancel_flag(Some(Arc::clone(&cancel)));

        // Define and spawn a persistent background Actor in the Shell session.
        session.submit("actor Counter { state { n: u64 = 0 } on Inc() -> u64 { state.n += 1; return state.n; } on Get() -> u64 { return state.n; } }").unwrap();
        let spawn_res = session.submit("c = spawn(Counter).").unwrap();
        assert_eq!(spawn_res.outcome.error, None, "{:?}", spawn_res.outcome);
        let first = session.submit("call(c, Counter::Inc()).").unwrap();
        assert_eq!(first.outcome.error, None, "{:?}", first.outcome);
        assert_eq!(first.outcome.reply, Some(celc_mir::sum_layout::Value::U64(1)));

        // Launch a 20-second foreground evaluation, then feed Ctrl+G + 'j' + 'i'
        // after 60ms so JCL immediately interrupts the foreground job.
        let started = std::time::Instant::now();
        let sent_ctrl_g = AtomicBool::new(false);
        let mut jcl_out = Vec::new();
        let (res, quit) = super::submit_with_job_control(
            &mut session,
            "std::time::sleep_ms(20000).",
            &cancel,
            || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                if started.elapsed() >= std::time::Duration::from_millis(60)
                    && !sent_ctrl_g.swap(true, Ordering::AcqRel)
                {
                    Some(0x07) // Ctrl+G
                } else {
                    None
                }
            },
            std::io::Cursor::new(b"j\ni\n".as_slice()),
            &mut jcl_out,
        );
        let elapsed = started.elapsed();
        assert!(!quit);
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "Ctrl+G + i must interrupt long eval promptly, took {elapsed:?}"
        );
        let jcl_text = String::from_utf8_lossy(&jcl_out);
        assert!(jcl_text.contains("User switch command"), "missing JCL banner: {jcl_text}");
        assert!(jcl_text.contains("[foreground eval] running"), "missing running job info: {jcl_text}");

        let (exec, _) = res.expect("interrupted eval should return Execution with Cancelled error");
        assert!(
            matches!(exec.outcome.error, Some(cel_nested_vm::eval::Error::Cancelled)),
            "expected Error::Cancelled, got {:?}",
            exec.outcome.error
        );

        // Background Actor must still be alive and responsive after foreground interrupt.
        let after = session.submit("call(c, Counter::Inc()).").unwrap();
        assert_eq!(after.outcome.error, None, "{:?}", after.outcome);
        assert_eq!(after.outcome.reply, Some(celc_mir::sum_layout::Value::U64(2)));

        // Also verify Ctrl+C BREAK interrupts a CPU-bound infinite loop promptly.
        session.submit("fn spin_forever() -> u64 { i: u64 = 0; while true { i += 1 } return i; }").unwrap();
        let started_loop = std::time::Instant::now();
        let sent_ctrl_c = AtomicBool::new(false);
        let mut break_out = Vec::new();
        let (loop_res, loop_quit) = super::submit_with_job_control(
            &mut session,
            "spin_forever().",
            &cancel,
            || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                if started_loop.elapsed() >= std::time::Duration::from_millis(60)
                    && !sent_ctrl_c.swap(true, Ordering::AcqRel)
                {
                    Some(0x03) // Ctrl+C
                } else {
                    None
                }
            },
            std::io::Cursor::new(b"i\n".as_slice()),
            &mut break_out,
        );
        assert!(!loop_quit);
        assert!(
            started_loop.elapsed() < std::time::Duration::from_secs(3),
            "Ctrl+C + i must interrupt tight loop promptly, took {:?}",
            started_loop.elapsed()
        );
        let (loop_exec, _) = loop_res.expect("interrupted loop returns Execution");
        assert!(matches!(loop_exec.outcome.error, Some(cel_nested_vm::eval::Error::Cancelled)));

        // Background Actor still alive and increments to 3!
        let after_loop = session.submit("call(c, Counter::Inc()).").unwrap();
        assert_eq!(after_loop.outcome.error, None, "{:?}", after_loop.outcome);
        assert_eq!(after_loop.outcome.reply, Some(celc_mir::sum_layout::Value::U64(3)));
    }

    #[test]
    fn apply_type_ahead_preserves_partial_and_complete_commands() {
        let session = crate::shell::Session::new(crate::shell::Config::default()).unwrap();
        let mut draft = String::new();
        let mut requests = std::collections::VecDeque::new();

        // Partial input stays in draft for the next line editor prompt.
        super::apply_type_ahead(b"20 + ", &mut draft, &mut requests, &session);
        assert_eq!(draft, "20 + ");
        assert!(requests.is_empty());

        // Backspace edits the draft, and Enter enqueues a complete request.
        super::apply_type_ahead(b"23\x7f2.\r", &mut draft, &mut requests, &session);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].trim(), "20 + 22.");
        assert!(draft.is_empty());
    }
}

#[cfg(test)]
mod banner_tests {
    use super::format_shell_banner;

    #[test]
    fn erlang_style_shell_banner_displays_version_arch_smp_and_cshell_line() {
        let normal = format_shell_banner(8, false);
        let vsn = celc_project::RUNTIME_VERSION;
        assert!(normal.starts_with(&format!("Cel {vsn} [cel-vm] [")), "got: {normal}");
        assert!(normal.contains("[smp:8:"), "got: {normal}");
        assert!(normal.contains("[jit:cranelift]"), "got: {normal}");
        assert!(!normal.contains("[check-only]"), "got: {normal}");
        assert!(
            normal.contains(&format!(
                "\n\nCshell V{vsn} (press Ctrl+G to abort, type help(). for help)"
            )),
            "got: {normal}"
        );

        let check = format_shell_banner(4, true);
        assert!(check.contains("[jit:cranelift] [check-only]\n\nCshell V"), "got: {check}");
    }
}
