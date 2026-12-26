//! Minimal self-contained Language Server Protocol (LSP) server for `.cer`
//! (`cel lsp`), speaking JSON-RPC 2.0 over stdin/stdout with `Content-Length`
//! framing. Provides real-time parse diagnostics, local and cross-module/stdlib
//! completion, go-to-definition, and document symbols.
use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

const USAGE: &str = "Usage: cel lsp [--root DIR]\n\nStarts the Cel (.cer) Language Server over stdio (JSON-RPC 2.0).";

fn all_keywords() -> impl Iterator<Item = &'static str> {
    celc_lexer::LEXER_KEYWORDS
        .iter()
        .chain(celc_lexer::CONTEXTUAL_KEYWORDS.iter())
        .copied()
}

#[derive(Clone, Debug)]
struct DeclInfo {
    name: String,
    kind: u64, // LSP SymbolKind: 12=Function, 23=Struct, 10=Enum, 5=Class(Actor), 11=Interface(Trait)
    start_offset: usize,
    end_offset: usize,
}

#[derive(Default)]
struct ServerState {
    roots: Vec<PathBuf>,
    documents: HashMap<String, String>,
    shutdown_requested: bool,
    exit_code: Option<i32>,
}

pub fn run(args: &[String]) -> i32 {
    let mut extra_roots = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return 0;
            }
            "--root" => {
                let Some(dir) = args.get(i + 1) else {
                    eprintln!("cel lsp: missing directory after --root");
                    return 2;
                };
                extra_roots.push(PathBuf::from(dir));
                i += 2;
            }
            other => {
                eprintln!("cel lsp: unknown argument `{other}`\n{USAGE}");
                return 2;
            }
        }
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    serve_io(&mut reader, &mut writer, extra_roots)
}

fn serve_io<R: BufRead, W: Write>(reader: &mut R, writer: &mut W, extra_roots: Vec<PathBuf>) -> i32 {
    let mut state = ServerState::default();
    for root in extra_roots {
        state.add_root(root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        state.add_root(cwd);
    }
    while let Ok(Some(msg)) = read_message(reader) {
        let outgoing = state.handle_message(msg);
        for out in outgoing {
            if write_message(writer, &out).is_err() {
                return 1;
            }
        }
        if let Some(code) = state.exit_code {
            return code;
        }
    }
    if state.shutdown_requested { 0 } else { 1 }
}

fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
    const MAX_HEADER_LINES: usize = 256;
    const MAX_CONTENT_LENGTH: usize = 32 * 1024 * 1024;
    let mut content_length: Option<usize> = None;
    let mut header_lines: usize = 0;
    let mut line = String::new();
    loop {
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP header lines exceed limit"));
        }
        line.clear();
        let bytes = io::Read::take(reader.by_ref(), (MAX_HEADER_LINE_BYTES + 1) as u64)
            .read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        if bytes > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP header line exceeds limit"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                content_length = val.trim().parse::<usize>().ok();
            }
        }
    }
    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    if len > MAX_CONTENT_LENGTH {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP Content-Length exceeds limit"));
    }
    let mut body = Vec::new();
    body.try_reserve_exact(len)
        .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "LSP payload allocation failed"))?;
    body.resize(len, 0);
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

fn write_message<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()
}

impl ServerState {
    fn add_root(&mut self, path: PathBuf) {
        let norm = path.canonicalize().unwrap_or(path);
        if !self.roots.contains(&norm) {
            self.roots.push(norm);
        }
    }

    fn push_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
        let norm = dir.canonicalize().unwrap_or(dir);
        if !dirs.contains(&norm) {
            dirs.push(norm);
        }
    }

    fn search_dirs_for(&self, uri: &str) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(path) = uri_to_path(uri) {
            if let Some(parent) = path.parent() {
                Self::push_dir(&mut dirs, parent.to_path_buf());
                if let Some(grand) = parent.parent() {
                    Self::push_dir(&mut dirs, grand.to_path_buf());
                }
            }
        }
        for root in &self.roots {
            Self::push_dir(&mut dirs, root.clone());
            let src_dir = root.join("src");
            if src_dir.is_dir() {
                Self::push_dir(&mut dirs, src_dir);
            }
            let stdlib_dir = root.join("stdlib");
            if stdlib_dir.is_dir() {
                Self::push_dir(&mut dirs, stdlib_dir);
            }
        }
        for sdk_cbin in celc_project::code_path::sdk_cbin_directories() {
            Self::push_dir(&mut dirs, sdk_cbin);
        }
        dirs
    }

    fn handle_message(&mut self, msg: Value) -> Vec<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
                    if let Some(p) = uri_to_path(root_uri) {
                        self.add_root(p);
                    }
                }
                if let Some(root_path) = params.get("rootPath").and_then(Value::as_str) {
                    self.add_root(PathBuf::from(root_path));
                }
                if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
                    for folder in folders {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                            if let Some(p) = uri_to_path(uri) {
                                self.add_root(p);
                            }
                        }
                    }
                }
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": {
                        "capabilities": {
                            "textDocumentSync": {
                                "openClose": true,
                                "change": 1,
                                "save": { "includeText": true }
                            },
                            "completionProvider": {
                                "triggerCharacters": [":", "."]
                            },
                            "definitionProvider": true,
                            "hoverProvider": true,
                            "documentSymbolProvider": true,
                            "documentFormattingProvider": true,
                            "referencesProvider": true,
                            "renameProvider": true,
                            "signatureHelpProvider": {
                                "triggerCharacters": ["(", ","]
                            },
                            "workspaceSymbolProvider": true,
                            "codeActionProvider": {
                                "codeActionKinds": ["quickfix", "source.fixAll.cel"]
                            },
                            "foldingRangeProvider": true,
                            "inlayHintProvider": true,
                            "callHierarchyProvider": true,
                            "semanticTokensProvider": {
                                "legend": {
                                    "tokenTypes": [
                                        "keyword", "type", "function", "variable", "number",
                                        "string", "operator", "comment", "macro", "namespace"
                                    ],
                                    "tokenModifiers": ["declaration"]
                                },
                                "full": true
                            }
                        },
                        "serverInfo": {
                            "name": "cel-lsp",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })]
            }
            "initialized" => Vec::new(),
            "shutdown" => {
                self.shutdown_requested = true;
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": Value::Null
                })]
            }
            "exit" => {
                self.exit_code = Some(if self.shutdown_requested { 0 } else { 1 });
                Vec::new()
            }
            "textDocument/didOpen" => {
                let uri = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .pointer("/textDocument/text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !uri.is_empty() {
                    let diag = self.build_diagnostics_notification(&uri, &text);
                    self.documents.insert(uri, text);
                    vec![diag]
                } else {
                    Vec::new()
                }
            }
            "textDocument/didChange" => {
                let uri = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .pointer("/contentChanges")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|item| item.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let (false, Some(new_text)) = (uri.is_empty(), text) {
                    let diag = self.build_diagnostics_notification(&uri, &new_text);
                    self.documents.insert(uri, new_text);
                    vec![diag]
                } else {
                    Vec::new()
                }
            }
            "textDocument/didClose" => {
                let uri = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !uri.is_empty() {
                    self.documents.remove(&uri);
                    vec![json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": uri,
                            "diagnostics": []
                        }
                    })]
                } else {
                    Vec::new()
                }
            }
            "textDocument/completion" => {
                let items = self.handle_completion(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": items
                })]
            }
            "textDocument/definition" => {
                let loc = self.handle_definition(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": loc
                })]
            }
            "textDocument/hover" => {
                let hover = self.handle_hover(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": hover
                })]
            }
            "textDocument/didSave" => {
                let uri = params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.documents.get(&uri).cloned());
                if let (false, Some(saved_text)) = (uri.is_empty(), text) {
                    let diag = self.build_diagnostics_notification(&uri, &saved_text);
                    self.documents.insert(uri, saved_text);
                    vec![diag]
                } else {
                    Vec::new()
                }
            }
            "textDocument/documentSymbol" => {
                let symbols = self.handle_document_symbols(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": symbols
                })]
            }
            "textDocument/formatting" => {
                let edits = self.handle_formatting(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": edits
                })]
            }
            "textDocument/references" => {
                let refs = self.handle_references(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": refs
                })]
            }
            "textDocument/rename" => {
                let edit = self.handle_rename(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": edit
                })]
            }
            "textDocument/signatureHelp" => {
                let sig = self.handle_signature_help(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": sig
                })]
            }
            "workspace/symbol" => {
                let syms = self.handle_workspace_symbols(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": syms
                })]
            }
            "textDocument/codeAction" => {
                let actions = self.handle_code_action(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": actions
                })]
            }
            "textDocument/foldingRange" => {
                let ranges = self.handle_folding_range(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": ranges
                })]
            }
            "textDocument/semanticTokens/full" => {
                let tokens = self.handle_semantic_tokens_full(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": tokens
                })]
            }
            "textDocument/inlayHint" => {
                let hints = self.handle_inlay_hint(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": hints
                })]
            }
            "textDocument/prepareCallHierarchy" => {
                let items = self.handle_prepare_call_hierarchy(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": items
                })]
            }
            "callHierarchy/incomingCalls" => {
                let calls = self.handle_incoming_calls(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": calls
                })]
            }
            "callHierarchy/outgoingCalls" => {
                let calls = self.handle_outgoing_calls(&params);
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": calls
                })]
            }
            _ => {
                if let Some(req_id) = id {
                    vec![json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {method}")
                        }
                    })]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn handle_completion(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let line = params.pointer("/position/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let character = params.pointer("/position/character").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };

        let offset = position_to_offset(text, line, character);
        let prefix_slice = &text[..offset];
        let line_start = prefix_slice.rfind('\n').map_or(0, |i| i + 1);
        let before_cursor = &prefix_slice[line_start..];
        let token = trailing_qualified_token(before_cursor);
        let imports = extract_imports(text);
        let search_dirs = self.search_dirs_for(uri);

        let mut items = Vec::new();
        let mut seen = BTreeSet::new();

        // Qualified module completion: `math:abs`, `std.math:`, `helper:`
        if let Some((mod_ref, member_prefix)) = split_qualified_completion(token) {
            let candidates = self.resolve_module_names(mod_ref, &imports);
            let mut exports = BTreeSet::new();
            for cand in &candidates {
                for name in celc_project::standard_module_exports(cand) {
                    exports.insert(name);
                }
                if let Some(src) = self.read_module_source(&search_dirs, cand) {
                    for name in exported_symbols_from_source(&src) {
                        exports.insert(name);
                    }
                } else if let Ok(found) = celc_project::shell::module_exports(&search_dirs, cand, 16 * 1024 * 1024) {
                    for name in found {
                        exports.insert(name);
                    }
                }
            }
            for name in exports {
                if name.starts_with(member_prefix) && seen.insert(name.clone()) {
                    items.push(json!({
                        "label": name,
                        "kind": 3,
                        "detail": format!("{mod_ref}:{name}")
                    }));
                }
            }
            return Value::Array(items);
        }

        // Unqualified completion: local declarations, imported/stdlib/workspace modules, keywords
        let ident_prefix = token;
        for decl in scan_declarations(text) {
            if decl.name.starts_with(ident_prefix) && seen.insert(decl.name.clone()) {
                let comp_kind = match decl.kind {
                    12 => 3,  // Function
                    23 => 22, // Struct
                    10 => 13, // Enum
                    5 => 7,   // Class (Actor)
                    11 => 8,  // Interface (Trait)
                    _ => 6,
                };
                items.push(json!({
                    "label": decl.name,
                    "kind": comp_kind,
                    "detail": "local"
                }));
            }
        }
        for imp in &imports {
            let short = imp.rsplit('.').next().unwrap_or(imp);
            if short.starts_with(ident_prefix) && seen.insert(short.to_string()) {
                items.push(json!({
                    "label": short,
                    "kind": 9,
                    "detail": format!("module {imp}")
                }));
            }
        }
        for std_mod in celc_project::standard_module_names() {
            let short = std_mod.strip_prefix("std.").unwrap_or(std_mod);
            for label in [short, *std_mod] {
                if label.starts_with(ident_prefix) && seen.insert(label.to_string()) {
                    items.push(json!({
                        "label": label,
                        "kind": 9,
                        "detail": format!("stdlib {std_mod}")
                    }));
                }
            }
        }
        for ws_mod in celc_project::code_path::module_candidates(&search_dirs, ident_prefix) {
            if seen.insert(ws_mod.clone()) {
                items.push(json!({
                    "label": ws_mod,
                    "kind": 9,
                    "detail": "workspace module"
                }));
            }
        }
        for kw in all_keywords() {
            if kw.starts_with(ident_prefix) && seen.insert((*kw).to_string()) {
                items.push(json!({
                    "label": kw,
                    "kind": 14
                }));
            }
        }
        Value::Array(items)
    }

    fn handle_definition(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let line = params.pointer("/position/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let character = params.pointer("/position/character").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(text) = self.documents.get(uri) else {
            return Value::Null;
        };

        let offset = position_to_offset(text, line, character);
        let Some(expr) = qualified_identifier_at(text, offset) else {
            return Value::Null;
        };
        let imports = extract_imports(text);
        let search_dirs = self.search_dirs_for(uri);

        // Qualified reference: `helper:add` or `app.helper:add` or `helper.add`
        if let Some((mod_ref, symbol)) = split_qualified_reference(&expr) {
            for cand in self.resolve_module_names(mod_ref, &imports) {
                if let Some((target_uri, target_src)) = self.find_module_document(&search_dirs, &cand) {
                    if let Some(decl) = scan_declarations(&target_src).into_iter().find(|d| d.name == symbol) {
                        return location_json(&target_uri, &target_src, decl.start_offset, decl.end_offset);
                    }
                }
            }
            return Value::Null;
        }

        // Local definition first
        if let Some(decl) = scan_declarations(text).into_iter().find(|d| d.name == expr) {
            return location_json(uri, text, decl.start_offset, decl.end_offset);
        }

        // Fallback: search imported workspace modules
        for imp in &imports {
            if let Some((target_uri, target_src)) = self.find_module_document(&search_dirs, imp) {
                if let Some(decl) = scan_declarations(&target_src).into_iter().find(|d| d.name == expr) {
                    return location_json(&target_uri, &target_src, decl.start_offset, decl.end_offset);
                }
            }
        }
        Value::Null
    }

    fn handle_hover(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let line = params.pointer("/position/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let character = params.pointer("/position/character").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(text) = self.documents.get(uri) else {
            return Value::Null;
        };
        let offset = position_to_offset(text, line, character);
        let Some(expr) = qualified_identifier_at(text, offset) else {
            return Value::Null;
        };
        let imports = extract_imports(text);
        let search_dirs = self.search_dirs_for(uri);

        let found = if let Some((mod_ref, symbol)) = split_qualified_reference(&expr) {
            let mut hit = None;
            for cand in self.resolve_module_names(mod_ref, &imports) {
                if let Some((_, target_src)) = self.find_module_document(&search_dirs, &cand) {
                    if let Some(decl) = scan_declarations(&target_src).into_iter().find(|d| d.name == symbol) {
                        hit = Some((target_src, decl));
                        break;
                    }
                }
                if let Some(std_src) = celc_project::standard_module_source(&cand) {
                    if let Some(decl) = scan_declarations(&std_src).into_iter().find(|d| d.name == symbol) {
                        hit = Some((std_src, decl));
                        break;
                    }
                }
            }
            hit
        } else if let Some(decl) = scan_declarations(text).into_iter().find(|d| d.name == expr) {
            Some((text.clone(), decl))
        } else {
            let mut hit = None;
            for imp in &imports {
                if let Some((_, target_src)) = self.find_module_document(&search_dirs, imp) {
                    if let Some(decl) = scan_declarations(&target_src).into_iter().find(|d| d.name == expr) {
                        hit = Some((target_src, decl));
                        break;
                    }
                }
                if let Some(std_src) = celc_project::standard_module_source(imp) {
                    if let Some(decl) = scan_declarations(&std_src).into_iter().find(|d| d.name == expr) {
                        hit = Some((std_src, decl));
                        break;
                    }
                }
            }
            hit
        };

        let Some((target_src, decl)) = found else {
            return Value::Null;
        };
        let sig = extract_signature_line(&target_src, decl.start_offset);
        let docs = extract_doc_comments(&target_src, decl.start_offset);
        let markdown = if docs.is_empty() {
            format!("```cer\n{sig}\n```")
        } else {
            format!("```cer\n{sig}\n```\n\n{docs}")
        };
        json!({
            "contents": {
                "kind": "markdown",
                "value": markdown
            }
        })
    }

    fn handle_document_symbols(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let line_index = LineIndex::new(text);
        let symbols: Vec<Value> = scan_declarations(text)
            .into_iter()
            .map(|decl| {
                let range = line_index.span_to_range(text, decl.start_offset, decl.end_offset);
                json!({
                    "name": decl.name,
                    "kind": decl.kind,
                    "range": range,
                    "selectionRange": range
                })
            })
            .collect();
        Value::Array(symbols)
    }

    fn handle_formatting(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(source) = self.documents.get(uri) else {
            return Value::Null;
        };
        let Ok(formatted) = celc_parser::formatter::format_source(source) else {
            return Value::Null;
        };
        if &formatted == source {
            return json!([]);
        }
        let range = span_to_range(source, 0, source.len());
        json!([{ "range": range, "newText": formatted }])
    }

    fn collect_ident_occurrences(&self, target: &str) -> Vec<(String, usize, usize)> {
        let mut hits = Vec::new();
        let mut uris: Vec<&String> = self.documents.keys().collect();
        uris.sort();
        for uri in uris {
            let src = &self.documents[uri];
            if let Ok(tokens) = celc_lexer::tokenize(src) {
                for tok in tokens {
                    if tok.kind == celc_lexer::Kind::Eof {
                        break;
                    }
                    if &src[tok.span.clone()] == target {
                        hits.push((uri.clone(), tok.span.start, tok.span.end));
                    }
                }
            }
        }
        hits
    }

    fn symbol_at_params(&self, params: &Value) -> Option<String> {
        let uri = params.pointer("/textDocument/uri").and_then(Value::as_str)?;
        let line = params.pointer("/position/line").and_then(Value::as_u64)? as usize;
        let col = params.pointer("/position/character").and_then(Value::as_u64)? as usize;
        let src = self.documents.get(uri)?;
        let offset = position_to_offset(src, line, col);
        let token = qualified_identifier_at(src, offset)?;
        let simple = token
            .rsplit_once(':')
            .or_else(|| token.rsplit_once('.'))
            .map_or(token.as_str(), |(_, rhs)| rhs);
        if simple.is_empty() { None } else { Some(simple.to_string()) }
    }

    fn handle_references(&self, params: &Value) -> Value {
        let Some(sym) = self.symbol_at_params(params) else {
            return json!([]);
        };
        let mut line_indices: HashMap<String, LineIndex> = HashMap::new();
        let locs: Vec<Value> = self
            .collect_ident_occurrences(&sym)
            .into_iter()
            .filter_map(|(uri, start, end)| {
                let src = self.documents.get(&uri)?;
                let idx = line_indices.entry(uri.clone()).or_insert_with(|| LineIndex::new(src));
                Some(json!({
                    "uri": uri,
                    "range": idx.span_to_range(src, start, end)
                }))
            })
            .collect();
        Value::Array(locs)
    }

    fn handle_rename(&self, params: &Value) -> Value {
        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
            return Value::Null;
        };
        if new_name.is_empty()
            || !new_name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            || !new_name.chars().all(is_ident_char)
        {
            return Value::Null;
        }
        let Some(old_name) = self.symbol_at_params(params) else {
            return Value::Null;
        };
        let mut line_indices: HashMap<String, LineIndex> = HashMap::new();
        let mut changes = serde_json::Map::new();
        for (uri, start, end) in self.collect_ident_occurrences(&old_name) {
            let Some(src) = self.documents.get(&uri) else { continue; };
            let idx = line_indices.entry(uri.clone()).or_insert_with(|| LineIndex::new(src));
            let range = idx.span_to_range(src, start, end);
            changes
                .entry(uri)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap()
                .push(json!({ "range": range, "newText": new_name }));
        }
        json!({ "changes": Value::Object(changes) })
    }

    fn handle_signature_help(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(line) = params.pointer("/position/line").and_then(Value::as_u64) else {
            return Value::Null;
        };
        let Some(col) = params.pointer("/position/character").and_then(Value::as_u64) else {
            return Value::Null;
        };
        let Some(src) = self.documents.get(uri) else {
            return Value::Null;
        };
        let offset = position_to_offset(src, line as usize, col as usize);
        let prefix = &src[..offset.min(src.len())];
        let mut depth = 0usize;
        let mut active_param = 0u64;
        let mut open_paren = None;
        for (idx, ch) in prefix.char_indices().rev() {
            match ch {
                ')' => depth += 1,
                '(' => {
                    if depth == 0 {
                        open_paren = Some(idx);
                        break;
                    }
                    depth -= 1;
                }
                ',' if depth == 0 => active_param += 1,
                _ => {}
            }
        }
        let Some(paren_idx) = open_paren else {
            return Value::Null;
        };
        let callee = trailing_qualified_token(prefix[..paren_idx].trim_end());
        if callee.is_empty() {
            return Value::Null;
        }
        let fn_name = callee
            .rsplit_once(':')
            .or_else(|| callee.rsplit_once('.'))
            .map_or(callee, |(_, rhs)| rhs);
        for decl in scan_declarations(src) {
            if decl.name == fn_name {
                let sig = extract_signature_line(src, decl.start_offset);
                return json!({
                    "signatures": [{ "label": sig }],
                    "activeSignature": 0,
                    "activeParameter": active_param
                });
            }
        }
        Value::Null
    }

    fn handle_code_action(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let line_index = LineIndex::new(text);
        let req_start_line = params.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let req_end_line = params.pointer("/range/end/line").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
        let mut actions = Vec::new();

        for w in celc_parser::legacy_lint::lint_legacy_syntax(text) {
            let (s_line, _) = line_index.offset_to_position(text, w.span.start);
            let (e_line, _) = line_index.offset_to_position(text, w.span.end);
            if e_line < req_start_line || s_line > req_end_line {
                continue;
            }
            let raw = &text[w.span.clone()];
            let replacement = match w.code {
                "W_LEGACY_MODULE_SEMI" | "W_LEGACY_EXPORT_SEMI" => {
                    raw.strip_suffix(';').map(|prefix| format!("{prefix}."))
                }
                "W_LEGACY_BOOL_OP" => match raw {
                    "&&" => Some("andalso".to_string()),
                    "||" => Some("orelse".to_string()),
                    _ => None,
                },
                "W_DEPRECATED_MODULE_ALIAS" => {
                    if let Some((m, rest)) = raw.split_once("::") {
                        celc_parser::legacy_lint::safe_alias_call_replacement(m, rest)
                            .map(|(cm, cr)| format!("{cm}::{cr}"))
                    } else if let Some((m, rest)) = raw.split_once(':') {
                        celc_parser::legacy_lint::safe_alias_call_replacement(m, rest)
                            .map(|(cm, cr)| format!("{cm}:{cr}"))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(new_text) = replacement {
                let range = line_index.span_to_range(text, w.span.start, w.span.end);
                actions.push(json!({
                    "title": format!("Replace `{raw}` with `{new_text}`"),
                    "kind": "quickfix",
                    "edit": {
                        "changes": {
                            uri: [{ "range": range, "newText": new_text }]
                        }
                    }
                }));
            }
        }

        if let Ok((fixed, edits)) = super::fix_cli::fix_source(text, super::fmt_cli::Style::Erlang) {
            if edits > 0 && fixed != *text {
                let full_range = line_index.span_to_range(text, 0, text.len());
                actions.push(json!({
                    "title": "Apply all Cel quick fixes (cel fix)",
                    "kind": "source.fixAll.cel",
                    "edit": {
                        "changes": {
                            uri: [{ "range": full_range, "newText": fixed }]
                        }
                    }
                }));
            }
        }
        Value::Array(actions)
    }

    fn handle_folding_range(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let line_index = LineIndex::new(text);
        let mut ranges = Vec::new();
        let mut brace_stack: Vec<usize> = Vec::new();
        let mut kw_stack: Vec<usize> = Vec::new();
        let mut paren_depth: usize = 0;
        let mut decl_arrow_stack: Vec<Option<usize>> = vec![None];

        if let Ok(tokens) = celc_lexer::tokenize(text) {
            let is_decl_terminator_dot = |dot_idx: usize| -> bool {
                let Some(next) = tokens.get(dot_idx + 1) else {
                    return true;
                };
                if next.kind == celc_lexer::Kind::Eof {
                    return true;
                }
                let next_raw = &text[next.span.clone()];
                if matches!(
                    next_raw,
                    "}" | "module" | "import" | "export" | "export_all" | "behaviour"
                        | "const" | "type" | "struct" | "enum" | "trait" | "impl"
                        | "actor" | "async" | "macro"
                ) {
                    return true;
                }
                if matches!(next.kind, celc_lexer::Kind::Ident(_)) {
                    let mut j = dot_idx + 2;
                    if tokens.get(j).is_some_and(|t| &text[t.span.clone()] == "<") {
                        let mut ad = 1usize;
                        j += 1;
                        while let Some(t) = tokens.get(j) {
                            if t.kind == celc_lexer::Kind::Eof {
                                break;
                            }
                            match &text[t.span.clone()] {
                                "<" => ad += 1,
                                ">" => {
                                    ad -= 1;
                                    if ad == 0 {
                                        j += 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                    }
                    if tokens.get(j).is_some_and(|t| &text[t.span.clone()] == "(") {
                        let mut pd = 1usize;
                        j += 1;
                        while let Some(t) = tokens.get(j) {
                            if t.kind == celc_lexer::Kind::Eof {
                                break;
                            }
                            match &text[t.span.clone()] {
                                "(" => pd += 1,
                                ")" => {
                                    pd -= 1;
                                    if pd == 0 {
                                        j += 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                        if let Some(after) = tokens.get(j) {
                            if after.kind != celc_lexer::Kind::Eof
                                && matches!(&text[after.span.clone()], ":" | "->" | "when")
                            {
                                return true;
                            }
                        }
                    }
                }
                false
            };

            for (idx, tok) in tokens.iter().enumerate() {
                if tok.kind == celc_lexer::Kind::Eof {
                    break;
                }
                let raw = &text[tok.span.clone()];
                let (line, _) = line_index.offset_to_position(text, tok.span.start);
                match raw {
                    "(" | "[" => paren_depth += 1,
                    ")" | "]" => paren_depth = paren_depth.saturating_sub(1),
                    "{" => {
                        brace_stack.push(line);
                        decl_arrow_stack.push(None);
                    }
                    "}" => {
                        decl_arrow_stack.pop();
                        if decl_arrow_stack.is_empty() {
                            decl_arrow_stack.push(None);
                        }
                        if let Some(start) = brace_stack.pop() {
                            if line > start {
                                ranges.push(json!({ "startLine": start, "endLine": line, "kind": "region" }));
                            }
                        }
                    }
                    "case" | "if" | "begin" | "receive" | "maybe" | "select" | "fn" => kw_stack.push(line),
                    "end" => {
                        if let Some(start) = kw_stack.pop() {
                            if line > start {
                                ranges.push(json!({ "startLine": start, "endLine": line, "kind": "region" }));
                            }
                        }
                    }
                    "->" if paren_depth == 0 && kw_stack.is_empty() => {
                        if let Some(slot) = decl_arrow_stack.last_mut() {
                            slot.get_or_insert(line);
                        }
                    }
                    "." if paren_depth == 0 && kw_stack.is_empty() && is_decl_terminator_dot(idx) => {
                        if let Some(slot) = decl_arrow_stack.last_mut() {
                            if let Some(start) = slot.take() {
                                if line > start {
                                    ranges.push(json!({ "startLine": start, "endLine": line, "kind": "region" }));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Contiguous `//` comment blocks
        let mut comment_start: Option<usize> = None;
        let mut last_comment: usize = 0;
        for (idx, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                if comment_start.is_none() {
                    comment_start = Some(idx);
                }
                last_comment = idx;
            } else if let Some(start) = comment_start.take() {
                if last_comment > start {
                    ranges.push(json!({ "startLine": start, "endLine": last_comment, "kind": "comment" }));
                }
            }
        }
        if let Some(start) = comment_start {
            if last_comment > start {
                ranges.push(json!({ "startLine": start, "endLine": last_comment, "kind": "comment" }));
            }
        }

        Value::Array(ranges)
    }

    fn handle_semantic_tokens_full(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!({ "data": [] });
        };
        let Some(text) = self.documents.get(uri) else {
            return json!({ "data": [] });
        };
        let Ok(tokens) = celc_lexer::tokenize(text) else {
            return json!({ "data": [] });
        };
        let line_index = LineIndex::new(text);
        let mut data: Vec<u32> = Vec::new();
        let mut prev_line = 0usize;
        let mut prev_col = 0usize;

        for (i, tok) in tokens.iter().enumerate() {
            if tok.kind == celc_lexer::Kind::Eof || tok.span.is_empty() {
                continue;
            }
            let raw = &text[tok.span.clone()];
            let prev_raw = i.checked_sub(1).map(|p| &text[tokens[p].span.clone()]);
            let next_raw = tokens
                .get(i + 1)
                .filter(|n| n.kind != celc_lexer::Kind::Eof)
                .map(|n| &text[n.span.clone()]);

            // Legend indices: 0=keyword, 1=type, 2=function, 3=variable, 4=number,
            // 5=string, 6=operator, 7=comment, 8=macro, 9=namespace
            let (ttype, tmod): (u32, u32) = match &tok.kind {
                celc_lexer::Kind::Keyword(_) => (0, 0),
                celc_lexer::Kind::Integer(_)
                | celc_lexer::Kind::UnsignedInteger(_)
                | celc_lexer::Kind::WideInteger(_)
                | celc_lexer::Kind::TypedInteger { .. }
                | celc_lexer::Kind::Float(_) => (4, 0),
                celc_lexer::Kind::String(_)
                | celc_lexer::Kind::Char(_)
                | celc_lexer::Kind::Atom(_) => (5, 0),
                celc_lexer::Kind::Symbol(s) => {
                    if matches!(*s, "(" | ")" | "{" | "}" | "[" | "]" | "," | ";" | ".") {
                        continue;
                    }
                    (6, 0)
                }
                celc_lexer::Kind::Ident(_) => {
                    if prev_raw == Some("?") {
                        (8, 0)
                    } else if matches!(next_raw, Some(":" | "::")) {
                        (9, 0)
                    } else if all_keywords().any(|k| k == raw) {
                        (0, 0)
                    } else if celc_parser::type_aliases::builtin_type(raw)
                        || raw.chars().next().is_some_and(char::is_uppercase)
                    {
                        (1, 0)
                    } else if next_raw == Some("(") {
                        let is_decl = matches!(prev_raw, Some("fn" | "pub" | "async" | "." | ";"))
                            || prev_raw.is_none();
                        (2, if is_decl { 1 } else { 0 })
                    } else {
                        (3, 0)
                    }
                }
                celc_lexer::Kind::Eof => continue,
            };

            let (line, col) = line_index.offset_to_position(text, tok.span.start);
            let (end_line, end_col) = line_index.offset_to_position(text, tok.span.end);
            if end_line != line || end_col <= col {
                continue;
            }
            let delta_line = line.saturating_sub(prev_line);
            let delta_start = if delta_line == 0 {
                col.saturating_sub(prev_col)
            } else {
                col
            };
            let length = end_col - col;
            data.extend_from_slice(&[delta_line as u32, delta_start as u32, length as u32, ttype, tmod]);
            prev_line = line;
            prev_col = col;
        }
        json!({ "data": data })
    }

    fn handle_inlay_hint(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let start_line = params.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let end_line = params.pointer("/range/end/line").and_then(Value::as_u64).unwrap_or(u64::MAX) as usize;
        let Ok(tokens) = celc_lexer::tokenize(text) else {
            return json!([]);
        };
        let line_index = LineIndex::new(text);
        let mut hints = Vec::new();
        let mut seen_vars: std::collections::HashSet<String> = std::collections::HashSet::new();

        for i in 0..tokens.len().saturating_sub(2) {
            let tok = &tokens[i];
            let eq = &tokens[i + 1];
            let rhs = &tokens[i + 2];
            if !matches!(tok.kind, celc_lexer::Kind::Ident(_))
                || &text[eq.span.clone()] != "="
                || rhs.kind == celc_lexer::Kind::Eof
            {
                continue;
            }
            // Skip if preceded by `.` (field assign) or `:` (already typed)
            if i > 0 && matches!(&text[tokens[i - 1].span.clone()], "." | ":") {
                continue;
            }
            let var_name = &text[tok.span.clone()];
            if var_name == "_" || !seen_vars.insert(var_name.to_string()) {
                continue;
            }
            let (line, col) = line_index.offset_to_position(text, tok.span.end);
            if line < start_line || line > end_line {
                continue;
            }
            let inferred: Option<&str> = match &rhs.kind {
                celc_lexer::Kind::Integer(_) => Some("i64"),
                celc_lexer::Kind::UnsignedInteger(_) => Some("u64"),
                celc_lexer::Kind::WideInteger(_) => Some("u128"),
                celc_lexer::Kind::TypedInteger { suffix, .. } => Some(*suffix),
                celc_lexer::Kind::Float(_) => Some("f64"),
                celc_lexer::Kind::String(_) => Some("String"),
                celc_lexer::Kind::Char(_) => Some("char"),
                celc_lexer::Kind::Atom(_) => Some("atom"),
                celc_lexer::Kind::Keyword("true" | "false") => Some("bool"),
                celc_lexer::Kind::Ident(name) => match name.as_str() {
                    "vec_from" | "vec_new" => Some("Vec<_>"),
                    "map_new" => Some("Map<_, _>"),
                    "binary_new" => Some("Binary"),
                    _ => None,
                },
                _ => None,
            };
            if let Some(ty) = inferred {
                hints.push(json!({
                    "position": { "line": line, "character": col },
                    "label": format!(": {ty}"),
                    "kind": 1
                }));
            }
        }
        Value::Array(hints)
    }

    fn handle_prepare_call_hierarchy(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let line = params.pointer("/position/line").and_then(Value::as_u64).unwrap_or(0) as usize;
        let ch = params.pointer("/position/character").and_then(Value::as_u64).unwrap_or(0) as usize;
        let line_index = LineIndex::new(text);
        let offset = position_to_offset(text, line, ch);
        let Some(sym) = qualified_identifier_at(text, offset) else {
            return json!([]);
        };
        let name = sym.rsplit(':').next().unwrap_or(&sym);
        for decl in scan_declarations(text) {
            if decl.kind == 12 && decl.name == name {
                let range = line_index.span_to_range(text, decl.start_offset, decl.end_offset);
                return json!([{
                    "name": decl.name,
                    "kind": 12,
                    "uri": uri,
                    "range": range,
                    "selectionRange": range
                }]);
            }
        }
        json!([])
    }

    fn handle_incoming_calls(&self, params: &Value) -> Value {
        let Some(target) = params.pointer("/item/name").and_then(Value::as_str) else {
            return json!([]);
        };
        let mut incoming = Vec::new();
        for (doc_uri, text) in &self.documents {
            let line_index = LineIndex::new(text);
            let decls: Vec<DeclInfo> = scan_declarations(text).into_iter().filter(|d| d.kind == 12).collect();
            let Ok(tokens) = celc_lexer::tokenize(text) else { continue };
            for (idx, decl) in decls.iter().enumerate() {
                let body_start = decl.end_offset;
                let body_end = decls.get(idx + 1).map_or(text.len(), |next| next.start_offset);
                let mut from_ranges = Vec::new();
                for i in 0..tokens.len().saturating_sub(1) {
                    let t = &tokens[i];
                    if t.span.start < body_start || t.span.end > body_end {
                        continue;
                    }
                    if matches!(t.kind, celc_lexer::Kind::Ident(_))
                        && &text[t.span.clone()] == target
                        && &text[tokens[i + 1].span.clone()] == "("
                    {
                        from_ranges.push(line_index.span_to_range(text, t.span.start, t.span.end));
                    }
                }
                if !from_ranges.is_empty() {
                    let decl_range = line_index.span_to_range(text, decl.start_offset, decl.end_offset);
                    incoming.push(json!({
                        "from": {
                            "name": decl.name,
                            "kind": 12,
                            "uri": doc_uri,
                            "range": decl_range,
                            "selectionRange": decl_range
                        },
                        "fromRanges": from_ranges
                    }));
                }
            }
        }
        Value::Array(incoming)
    }

    fn handle_outgoing_calls(&self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/item/uri").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(caller) = params.pointer("/item/name").and_then(Value::as_str) else {
            return json!([]);
        };
        let Some(text) = self.documents.get(uri) else {
            return json!([]);
        };
        let line_index = LineIndex::new(text);
        let decls: Vec<DeclInfo> = scan_declarations(text).into_iter().filter(|d| d.kind == 12).collect();
        let Some((idx, decl)) = decls.iter().enumerate().find(|(_, d)| d.name == caller) else {
            return json!([]);
        };
        let body_start = decl.end_offset;
        let body_end = decls.get(idx + 1).map_or(text.len(), |next| next.start_offset);
        let Ok(tokens) = celc_lexer::tokenize(text) else {
            return json!([]);
        };
        let mut by_callee: std::collections::BTreeMap<String, Vec<Value>> = std::collections::BTreeMap::new();
        for i in 0..tokens.len().saturating_sub(1) {
            let t = &tokens[i];
            if t.span.start < body_start || t.span.end > body_end {
                continue;
            }
            if matches!(t.kind, celc_lexer::Kind::Ident(_))
                && &text[tokens[i + 1].span.clone()] == "("
            {
                let callee = text[t.span.clone()].to_string();
                if decls.iter().any(|d| d.name == callee) {
                    by_callee
                        .entry(callee)
                        .or_default()
                        .push(line_index.span_to_range(text, t.span.start, t.span.end));
                }
            }
        }
        let mut outgoing = Vec::new();
        for (callee, from_ranges) in by_callee {
            if let Some(target_decl) = decls.iter().find(|d| d.name == callee) {
                let target_range = line_index.span_to_range(text, target_decl.start_offset, target_decl.end_offset);
                outgoing.push(json!({
                    "to": {
                        "name": target_decl.name,
                        "kind": 12,
                        "uri": uri,
                        "range": target_range,
                        "selectionRange": target_range
                    },
                    "fromRanges": from_ranges
                }));
            }
        }
        Value::Array(outgoing)
    }

    fn handle_workspace_symbols(&self, params: &Value) -> Value {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let mut out = Vec::new();
        let mut uris: Vec<&String> = self.documents.keys().collect();
        uris.sort();
        for uri in uris {
            let src = &self.documents[uri];
            let mut line_index: Option<LineIndex> = None;
            for decl in scan_declarations(src) {
                if query.is_empty() || decl.name.to_lowercase().contains(&query) {
                    let idx = line_index.get_or_insert_with(|| LineIndex::new(src));
                    out.push(json!({
                        "name": decl.name,
                        "kind": decl.kind,
                        "location": json!({
                            "uri": uri,
                            "range": idx.span_to_range(src, decl.start_offset, decl.end_offset)
                        })
                    }));
                }
            }
        }
        Value::Array(out)
    }

    fn resolve_module_names(&self, mod_ref: &str, imports: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for imp in imports {
            if (imp == mod_ref || imp.rsplit('.').next() == Some(mod_ref))
                && !out.contains(imp) {
                    out.push(imp.clone());
                }
        }
        if !out.iter().any(|m| m == mod_ref) {
            out.push(mod_ref.to_string());
        }
        if !mod_ref.contains('.') {
            let std_name = format!("std.{mod_ref}");
            if !out.contains(&std_name) {
                out.push(std_name);
            }
        }
        out
    }

    fn read_module_source(&self, search_dirs: &[PathBuf], module: &str) -> Option<String> {
        self.find_module_document(search_dirs, module).map(|(_, src)| src)
    }

    fn find_module_document(&self, search_dirs: &[PathBuf], module: &str) -> Option<(String, String)> {
        let resolved_path = celc_project::code_path::which(search_dirs, module)
            .ok()
            .flatten()
            .and_then(|p| celc_project::code_path::resolve_companion_source(&p, module))
            .or_else(|| celc_project::standard_module_source_path(module));
        if let Some(path) = resolved_path {
            let uri = path_to_uri(&path);
            if let Some(open_src) = self.documents.get(&uri) {
                return Some((uri, open_src.clone()));
            }
            const MAX_MODULE_BYTES: usize = 16 * 1024 * 1024;
            if let Ok(file) = std::fs::File::open(&path) {
                let mut raw = Vec::new();
                if io::Read::read_to_end(
                    &mut io::Read::take(file, (MAX_MODULE_BYTES + 1) as u64),
                    &mut raw,
                )
                    .is_ok()
                    && raw.len() <= MAX_MODULE_BYTES
                {
                    if let Ok(src) = String::from_utf8(raw) {
                        return Some((uri, src));
                    }
                }
            }
        }
        // Check open in-memory documents whose `module <name>.` matches
        let short = module.rsplit('.').next().unwrap_or(module);
        for (uri, src) in &self.documents {
            if extract_module_name(src).is_some_and(|m| m == module || m == short) {
                return Some((uri.clone(), src.clone()));
            }
        }
        None
    }
    fn build_diagnostics_notification(&self, uri: &str, source: &str) -> Value {
        let path = uri_to_path(uri).unwrap_or_else(|| PathBuf::from("buffer.cer"));
        let line_index = LineIndex::new(source);
        let mut diagnostics: Vec<Value> = match celc_parser::parse_module_file(source, &path) {
            Err(errs) => errs
                .into_iter()
                .map(|d| {
                    let start = d.span.start.min(source.len());
                    let end = d.span.end.max(start).min(source.len());
                    json!({
                        "range": line_index.span_to_range(source, start, end),
                        "severity": 1,
                        "code": "E_PARSE",
                        "source": "cel-lsp",
                        "message": d.message
                    })
                })
                .collect(),
            Ok(ast) => {
                let search_dirs = self.search_dirs_for(uri);
                match celc_project::link_code_image(ast, search_dirs) {
                    Err(err) => vec![json!({
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                        "severity": 1,
                        "code": "E_LINK",
                        "source": "cel-lsp",
                        "message": err.0
                    })],
                    Ok((linked, _)) => match crate::check_linked_program(linked) {
                        Ok(()) => Vec::new(),
                        Err(errs) => errs
                            .into_iter()
                            .map(|d| {
                                let range = match &d.location {
                                    Some(loc) if loc.start < source.len() && loc.end > loc.start => {
                                        line_index.span_to_range(source, loc.start, loc.end.min(source.len()))
                                    }
                                    Some(loc) if loc.line > 0 => {
                                        let l = loc.line.saturating_sub(1);
                                        let c = loc.column.saturating_sub(1);
                                        json!({
                                            "start": { "line": l, "character": c },
                                            "end": { "line": l, "character": c }
                                        })
                                    }
                                    _ => json!({
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 0 }
                                    }),
                                };
                                let severity = match d.severity {
                                    crate::Severity::Error => 1,
                                    crate::Severity::Warning => 2,
                                    crate::Severity::Note => 3,
                                };
                                json!({
                                    "range": range,
                                    "severity": severity,
                                    "code": d.code,
                                    "source": "cel-lsp",
                                    "message": d.message
                                })
                            })
                            .collect(),
                    },
                }
            }
        };
        for w in celc_parser::legacy_lint::lint_legacy_syntax(source) {
            diagnostics.push(json!({
                "range": line_index.span_to_range(source, w.span.start, w.span.end),
                "severity": 2,
                "code": w.code,
                "source": "cel-lint",
                "message": w.message
            }));
        }
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": diagnostics
            }
        })
    }
}

fn extract_signature_line(source: &str, decl_offset: usize) -> String {
    let clamped = decl_offset.min(source.len());
    let line_start = source[..clamped].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[line_start..]
        .find('\n')
        .map_or(source.len(), |i| line_start + i);
    let raw = source[line_start..line_end].trim();
    if let Some((head, _)) = raw.split_once("->") {
        head.trim_end().to_string()
    } else if let Some((head, _)) = raw.split_once('{') {
        head.trim_end().to_string()
    } else {
        raw.to_string()
    }
}

fn extract_doc_comments(source: &str, decl_offset: usize) -> String {
    let clamped = decl_offset.min(source.len());
    let line_start = source[..clamped].rfind('\n').map_or(0, |i| i + 1);
    let prefix = &source[..line_start];
    let mut lines = Vec::new();
    for line in prefix.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("///") {
            lines.push(rest.trim_start().to_string());
        } else {
            break;
        }
    }
    lines.reverse();
    lines.join("\n")
}

fn location_json(uri: &str, source: &str, start: usize, end: usize) -> Value {
    json!({
        "uri": uri,
        "range": span_to_range(source, start, end)
    })
}

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn offset_to_position(&self, source: &str, byte_offset: usize) -> (usize, usize) {
        let clamped = byte_offset.min(source.len());
        let line = self.starts.partition_point(|&start| start <= clamped).saturating_sub(1);
        let line_start = self.starts[line];
        let slice = source.get(line_start..clamped).unwrap_or("");
        let utf16_col: usize = slice.chars().map(char::len_utf16).sum();
        (line, utf16_col)
    }

    fn span_to_range(&self, source: &str, start: usize, end: usize) -> Value {
        let (sl, sc) = self.offset_to_position(source, start);
        let (el, ec) = self.offset_to_position(source, end.max(start));
        json!({
            "start": { "line": sl, "character": sc },
            "end": { "line": el, "character": ec }
        })
    }
}

fn span_to_range(source: &str, start: usize, end: usize) -> Value {
    let (sl, sc) = offset_to_position(source, start);
    let (el, ec) = offset_to_position(source, end.max(start));
    json!({
        "start": { "line": sl, "character": sc },
        "end": { "line": el, "character": ec }
    })
}

fn offset_to_position(source: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(source.len());
    let mut line = 0usize;
    let mut line_start = 0usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let slice = source.get(line_start..clamped).unwrap_or("");
    let utf16_col: usize = slice.chars().map(char::len_utf16).sum();
    (line, utf16_col)
}

fn position_to_offset(source: &str, target_line: usize, target_col_utf16: usize) -> usize {
    let mut current_line = 0usize;
    let mut line_start = 0usize;
    for (idx, ch) in source.char_indices() {
        if current_line == target_line {
            break;
        }
        if ch == '\n' {
            current_line += 1;
            line_start = idx + 1;
        }
    }
    if current_line < target_line {
        return source.len();
    }
    let mut col = 0usize;
    for (rel, ch) in source[line_start..].char_indices() {
        if ch == '\n' || col >= target_col_utf16 {
            return line_start + rel;
        }
        col += ch.len_utf16();
    }
    source.len()
}

fn is_ident_char(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic() || ch.is_numeric()
}

fn is_qualified_char(ch: char) -> bool {
    is_ident_char(ch) || ch == ':' || ch == '.'
}

fn trailing_qualified_token(before_cursor: &str) -> &str {
    let start = before_cursor
        .char_indices()
        .rev()
        .find(|(_, c)| !is_qualified_char(*c))
        .map_or(0, |(idx, c)| idx + c.len_utf8());
    &before_cursor[start..]
}

fn split_qualified_completion(token: &str) -> Option<(&str, &str)> {
    if let Some((lhs, rhs)) = token.rsplit_once(':') {
        if !lhs.is_empty() && !lhs.ends_with(':') {
            return Some((lhs, rhs));
        }
    }
    None
}

fn split_qualified_reference(token: &str) -> Option<(&str, &str)> {
    if let Some((lhs, rhs)) = token.rsplit_once(':') {
        if !lhs.is_empty() && !rhs.is_empty() && !lhs.ends_with(':') {
            return Some((lhs, rhs));
        }
    }
    if let Some((lhs, rhs)) = token.rsplit_once('.') {
        if !lhs.is_empty() && !rhs.is_empty() {
            return Some((lhs, rhs));
        }
    }
    None
}

fn qualified_identifier_at(source: &str, offset: usize) -> Option<String> {
    if source.is_empty() {
        return None;
    }
    let mut idx = offset.min(source.len());
    if idx == source.len() || !source[idx..].chars().next().is_some_and(is_qualified_char) {
        if idx > 0 {
            let prev = source[..idx].chars().next_back()?;
            if is_qualified_char(prev) {
                idx -= prev.len_utf8();
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    let start = source[..idx]
        .char_indices()
        .rev()
        .find(|(_, c)| !is_qualified_char(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let end = source[idx..]
        .char_indices()
        .find(|(_, c)| !is_qualified_char(*c))
        .map_or(source.len(), |(i, _)| idx + i);
    let tok = source[start..end].trim_matches(|c| c == '.' || c == ':');
    if tok.is_empty() { None } else { Some(tok.to_string()) }
}

fn extract_module_name(source: &str) -> Option<String> {
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module ") {
            let name = rest.trim_end_matches(['.', ';', ' ']).trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn extract_imports(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("import ") {
            let name = rest.trim_end_matches([';', '.', ' ']).trim();
            if !name.is_empty() && !out.iter().any(|x| x == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

fn scan_declarations(source: &str) -> Vec<DeclInfo> {
    let mut out = Vec::new();
    let mut line_offset = 0usize;
    for raw_line in source.split_inclusive('\n') {
        let trimmed_start = raw_line.len() - raw_line.trim_start().len();
        let trimmed = raw_line.trim_start();
        let base = line_offset + trimmed_start;

        if trimmed.starts_with("//") || trimmed.is_empty() {
            line_offset += raw_line.len();
            continue;
        }

        let kw_match = [
            ("struct ", 23u64),
            ("enum ", 10u64),
            ("actor ", 5u64),
            ("trait ", 11u64),
            ("fn ", 12u64),
            ("async fn ", 12u64),
            ("pub fn ", 12u64),
            ("pub struct ", 23u64),
            ("pub enum ", 10u64),
            ("pub actor ", 5u64),
        ]
        .into_iter()
        .find_map(|(kw, kind)| trimmed.strip_prefix(kw).map(|rest| (kw.len(), rest, kind)));

        if let Some((kw_len, rest, kind)) = kw_match {
            let name_len = rest.chars().take_while(|c| is_ident_char(*c)).map(char::len_utf8).sum::<usize>();
            if name_len > 0 {
                let start = base + kw_len;
                out.push(DeclInfo {
                    name: rest[..name_len].to_string(),
                    kind,
                    start_offset: start,
                    end_offset: start + name_len,
                });
            }
        } else if trimmed_start == 0 {
            // Erlang-style top-level function: `name(args): Ret -> ...`
            let name_len = trimmed.chars().take_while(|c| is_ident_char(*c)).map(char::len_utf8).sum::<usize>();
            if name_len > 0 {
                let name = &trimmed[..name_len];
                let after = trimmed[name_len..].trim_start();
                if after.starts_with('(') && !all_keywords().any(|k| k == name) {
                    out.push(DeclInfo {
                        name: name.to_string(),
                        kind: 12,
                        start_offset: base,
                        end_offset: base + name_len,
                    });
                }
            }
        }

        line_offset += raw_line.len();
    }
    out
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = if rest.as_bytes().get(..9).is_some_and(|b| b.eq_ignore_ascii_case(b"localhost"))
        && rest.as_bytes().get(9) == Some(&b'/')
    {
        &rest[9..]
    } else {
        rest
    };
    let decoded = percent_decode(rest);
    // Handle Windows file:///C:/...
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        Some(PathBuf::from(&decoded[1..]))
    } else {
        Some(PathBuf::from(decoded))
    }
}

fn exported_symbols_from_source(source: &str) -> Vec<String> {
    let mut explicit = Vec::new();
    let mut has_export_all = false;
    let mut has_export_list = false;
    let mut in_export_brackets = false;
    let mut bracket_buf = String::new();

    for raw in source.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == "export_all." || line == "export_all;" || line.starts_with("export_all ") {
            has_export_all = true;
            continue;
        }
        if !in_export_brackets {
            if let Some(rest) = line.strip_prefix("export") {
                if rest.starts_with(|c: char| c.is_whitespace() || c == '[') {
                    has_export_list = true;
                    if let Some(open_idx) = rest.find('[') {
                        in_export_brackets = true;
                        bracket_buf.clear();
                        bracket_buf.push_str(&rest[open_idx + 1..]);
                        if let Some(close_idx) = bracket_buf.find(']') {
                            let inner = bracket_buf[..close_idx].to_string();
                            parse_export_items(&inner, &mut explicit);
                            in_export_brackets = false;
                            bracket_buf.clear();
                        }
                    }
                }
            }
        } else {
            bracket_buf.push(' ');
            bracket_buf.push_str(line);
            if let Some(close_idx) = bracket_buf.find(']') {
                let inner = bracket_buf[..close_idx].to_string();
                parse_export_items(&inner, &mut explicit);
                in_export_brackets = false;
                bracket_buf.clear();
            }
        }
    }

    if has_export_all || !has_export_list {
        let mut out: Vec<String> = scan_declarations(source).into_iter().map(|d| d.name).collect();
        for item in explicit {
            if !out.contains(&item) {
                out.push(item);
            }
        }
        out
    } else {
        explicit
    }
}

fn parse_export_items(inner: &str, out: &mut Vec<String>) {
    for part in inner.split(',') {
        let tok = part.trim();
        if tok.is_empty() {
            continue;
        }
        let name = tok.split('/').next().unwrap_or(tok).trim();
        if !name.is_empty() && name.chars().all(is_ident_char) && !out.iter().any(|x| x == name) {
            out.push(name.to_string());
        }
    }
}

fn path_to_uri(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    format_path_as_file_uri(&abs.to_string_lossy())
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'-' | b'_' | b'.' | b'~' | b':' | b'@'
                    | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn format_path_as_file_uri(raw: &str) -> String {
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|s| format!("//{s}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| raw.to_string());
    let s = stripped.replace('\\', "/");
    let encoded = percent_encode_uri_path(&s);
    if encoded.starts_with("//") {
        format!("file:{encoded}")
    } else if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(v: &Value) -> Vec<u8> {
        let mut buf = Vec::new();
        write_message(&mut buf, v).unwrap();
        buf
    }

    fn read_all_messages(bytes: &[u8]) -> Vec<Value> {
        let mut cur = Cursor::new(bytes);
        let mut out = Vec::new();
        while let Ok(Some(msg)) = read_message(&mut cur) {
            out.push(msg);
        }
        out
    }

    #[test]
    fn lsp_diagnostics_completion_and_cross_module_definition() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ucell_lsp_test_{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let helper_path = dir.join("helper.cer");
        std::fs::write(
            &helper_path,
            "module helper.\nexport_all.\nadd_one(x: u64): u64 -> x + 1.\n",
        )
        .unwrap();
        let main_path = dir.join("main.cer");
        let main_uri = path_to_uri(&main_path);
        let root_uri = path_to_uri(&dir);

        let broken_src = "module main.\nmain(): u64 -> (1 + .\n";
        let valid_src = "module main.\nimport std.math.\nimport helper.\nlocal_fn(a: u64): u64 -> a.\nmain(): u64 -> helper:add_one(local_fn(1)).\n";
        let comp_src = "module main.\nimport std.math;\nimport helper;\nmain(): u64 -> helper:add\n";

        let mut input = Vec::new();
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": root_uri }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": main_uri, "text": broken_src } }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri },
                "contentChanges": [{ "text": valid_src }]
            }
        })));
        // Definition on `helper:add_one` (line 4, col 24)
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 4, "character": 24 }
            }
        })));
        // Definition on `local_fn` (line 4, col 33)
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 4, "character": 33 }
            }
        })));
        // Switch text to test cross-module completion `helper:add`
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri },
                "contentChanges": [{ "text": comp_src }]
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 3, "character": 25 }
            }
        })));
        // Stdlib completion `math:abs`
        let std_comp_src = "module main.\nimport std.math;\nmain(): f64 -> math:abs\n";
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri },
                "contentChanges": [{ "text": std_comp_src }]
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 5, "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 2, "character": 23 }
            }
        })));
        input.extend(frame(&json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown" })));
        input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        let code = serve_io(&mut reader, &mut output, Vec::new());
        assert_eq!(code, 0);

        let responses = read_all_messages(&output);

        // 1. Initialize response
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["capabilities"]["definitionProvider"], true);

        // 2. Broken file published non-empty diagnostics
        assert_eq!(responses[1]["method"], "textDocument/publishDiagnostics");
        assert!(!responses[1]["params"]["diagnostics"].as_array().unwrap().is_empty());

        // 3. Valid file cleared diagnostics
        assert_eq!(responses[2]["method"], "textDocument/publishDiagnostics");
        assert!(responses[2]["params"]["diagnostics"].as_array().unwrap().is_empty());

        // 4. Cross-module definition jumped to helper.cer line 2 (`add_one`)
        let def_cross = responses.iter().find(|r| r["id"] == 2).unwrap();
        assert!(def_cross["result"]["uri"].as_str().unwrap().ends_with("helper.cer"));
        assert_eq!(def_cross["result"]["range"]["start"]["line"], 2);

        // 5. Local definition jumped to main.cer line 3 (`local_fn`)
        let def_local = responses.iter().find(|r| r["id"] == 3).unwrap();
        assert_eq!(def_local["result"]["uri"], main_uri);
        assert_eq!(def_local["result"]["range"]["start"]["line"], 3);

        // 6. Cross-module completion includes `add_one`
        let comp_cross = responses.iter().find(|r| r["id"] == 4).unwrap();
        let labels: Vec<&str> = comp_cross["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["label"].as_str())
            .collect();
        assert!(labels.contains(&"add_one"), "expected add_one in {labels:?}");

        // 7. Stdlib completion includes `abs_f64`
        let comp_std = responses.iter().find(|r| r["id"] == 5).unwrap();
        let std_labels: Vec<&str> = comp_std["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["label"].as_str())
            .collect();
        assert!(std_labels.contains(&"abs_f64"), "expected abs_f64 in {std_labels:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_respects_exports_unicode_identifiers_and_windows_file_uris() {
        assert_eq!(
            format_path_as_file_uri(r"\\?\C:\ucell\helper.cer"),
            "file:///C:/ucell/helper.cer"
        );
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ucell_lsp_unicode_{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let vis_path = dir.join("vis.cer");
        std::fs::write(
            &vis_path,
            "module vis.\nexport [visible/1].\nvisible(x: u64): u64 -> hidden(x).\nhidden(x: u64): u64 -> x + 1.\n",
        )
        .unwrap();
        let main_path = dir.join("main.cer");
        let main_uri = path_to_uri(&main_path);
        let root_uri = path_to_uri(&dir);

        let src = "module main.\nimport vis.\n值(x: u64): u64 -> vis:visible(x).\nmain(): u64 -> 值(1).\n";
        let comp_src = "module main.\nimport vis.\nmain(): u64 -> vis:\n";

        let mut input = Vec::new();
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": root_uri }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": main_uri, "text": src } }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": main_uri } }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 3, "character": 15 }
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": main_uri },
                "contentChanges": [{ "text": comp_src }]
            }
        })));
        input.extend(frame(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": main_uri },
                "position": { "line": 2, "character": 19 }
            }
        })));
        input.extend(frame(&json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown" })));
        input.extend(frame(&json!({ "jsonrpc": "2.0", "method": "exit" })));

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        assert_eq!(serve_io(&mut reader, &mut output, Vec::new()), 0);
        let responses = read_all_messages(&output);

        // Document symbols include Unicode function `值`
        let syms = responses.iter().find(|r| r["id"] == 2).unwrap();
        let sym_names: Vec<&str> = syms["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert!(sym_names.contains(&"值"), "expected 值 in {sym_names:?}");
        assert!(sym_names.contains(&"main"), "expected main in {sym_names:?}");

        // Go-to-definition on `值(1)` jumps to line 2
        let def_zh = responses.iter().find(|r| r["id"] == 3).unwrap();
        assert_eq!(def_zh["result"]["range"]["start"]["line"], 2);

        // Cross-module completion includes `visible` and excludes private `hidden`
        let comp = responses.iter().find(|r| r["id"] == 4).unwrap();
        let labels: Vec<&str> = comp["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["label"].as_str())
            .collect();
        assert!(labels.contains(&"visible"), "expected visible in {labels:?}");
        assert!(!labels.contains(&"hidden"), "private hidden leaked into {labels:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_path_as_file_uri_percent_encodes_hash_and_special_chars() {
        assert_eq!(
            format_path_as_file_uri("/tmp/proj#1/my file?.cer"),
            "file:///tmp/proj%231/my%20file%3F.cer"
        );
        assert_eq!(
            format_path_as_file_uri(r"\\?\C:\proj#1\helper.cer"),
            "file:///C:/proj%231/helper.cer"
        );
        assert_eq!(
            format_path_as_file_uri(r"\\?\UNC\srv\share#1\a.cer"),
            "file://srv/share%231/a.cer"
        );
        let decoded = uri_to_path("file:///tmp/proj%231/helper.cer").unwrap();
        assert_eq!(decoded, std::path::PathBuf::from("/tmp/proj#1/helper.cer"));
    }

    #[test]
    fn semantic_diagnostics_and_hover_with_docs() {
        let mut server = ServerState::default();
        let init = server.handle_message(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
        }));
        assert_eq!(init[0]["result"]["capabilities"]["hoverProvider"], json!(true));

        // 1. Semantic type error reported on didOpen (parses fine, fails HIR type check)
        let bad_uri = "file:///tmp/bad_type.cer";
        let bad_out = server.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": bad_uri,
                    "text": "broken(x: i64): i64 -> \"not_an_int\".\nmain(): i64 -> broken(1).\n"
                }
            }
        }));
        let bad_diags = bad_out[0]["params"]["diagnostics"].as_array().unwrap();
        assert!(!bad_diags.is_empty(), "expected semantic type error diagnostic");
        assert_eq!(bad_diags[0]["severity"], 1);
        assert_ne!(bad_diags[0]["code"], "E_PARSE");

        // 2. Valid file with /// doc comment + stdlib call produces 0 diagnostics and rich hover
        let ok_uri = "file:///tmp/ok_hover.cer";
        let ok_src = "/// Adds two integers together.\nadd(x: i64, y: i64): i64 -> x + y.\nmain(): u64 ->\n    s = supervisor:permanent_child(\"w\"),\n    v = add(1, 2),\n    s.shutdown_ms.\n";
        let ok_out = server.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": { "uri": ok_uri, "text": ok_src }
            }
        }));
        let ok_diags = ok_out[0]["params"]["diagnostics"].as_array().unwrap();
        assert!(ok_diags.is_empty(), "expected no diagnostics, got: {ok_diags:?}");

        // Hover on local `add` call at line 4, col 9
        let local_hover = server.handle_message(json!({
            "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": ok_uri },
                "position": { "line": 4, "character": 9 }
            }
        }));
        let local_md = local_hover[0]["result"]["contents"]["value"].as_str().unwrap();
        assert!(local_md.contains("add(x: i64, y: i64): i64"), "got: {local_md}");
        assert!(local_md.contains("Adds two integers together."), "got: {local_md}");

        // Hover on stdlib `supervisor:permanent_child` at line 3, col 22
        let std_hover = server.handle_message(json!({
            "jsonrpc": "2.0", "id": 3, "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": ok_uri },
                "position": { "line": 3, "character": 22 }
            }
        }));
        let std_md = std_hover[0]["result"]["contents"]["value"].as_str().unwrap();
        assert!(std_md.contains("permanent_child(id: String): ChildSpec"), "got: {std_md}");
        assert!(std_md.contains("常驻子进程规格"), "got: {std_md}");
    }

    #[test]
    fn lsp_supports_formatting_references_rename_signature_help_and_workspace_symbol() {
        let mut state = ServerState::default();
        let uri = "file:///tmp/demo.cer";
        let src = "add(a: i64, b: i64): i64 ->  a  +  b.\nmain(): i64 -> add(1, 2).\n";

        let _ = state.handle_message(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": src } }
        }));

        // formatting
        let fmt_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 10, "method": "textDocument/formatting",
            "params": { "textDocument": { "uri": uri } }
        }));
        let new_text = fmt_res[0]["result"][0]["newText"].as_str().expect("formatted text");
        assert!(new_text.contains("a + b."));

        // references on `add`
        let ref_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 11, "method": "textDocument/references",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 0, "character": 1 } }
        }));
        assert_eq!(ref_res[0]["result"].as_array().unwrap().len(), 2);

        // rename `add` -> `sum2`
        let ren_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 12, "method": "textDocument/rename",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 0, "character": 1 }, "newName": "sum2" }
        }));
        assert_eq!(ren_res[0]["result"]["changes"][uri].as_array().unwrap().len(), 2);

        // signatureHelp at second arg of `add(1, 2)`
        let sig_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 13, "method": "textDocument/signatureHelp",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 1, "character": 22 } }
        }));
        assert_eq!(sig_res[0]["result"]["activeParameter"], 1);
        assert!(sig_res[0]["result"]["signatures"][0]["label"].as_str().unwrap().contains("add("));

        // workspace/symbol
        let ws_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 14, "method": "workspace/symbol",
            "params": { "query": "add" }
        }));
        assert_eq!(ws_res[0]["result"].as_array().unwrap().len(), 1);

        // didSave
        let save_res = state.handle_message(json!({
            "jsonrpc": "2.0", "method": "textDocument/didSave",
            "params": { "textDocument": { "uri": uri }, "text": new_text }
        }));
        assert_eq!(save_res[0]["method"], "textDocument/publishDiagnostics");

        // semanticTokens/full
        let sem_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 15, "method": "textDocument/semanticTokens/full",
            "params": { "textDocument": { "uri": uri } }
        }));
        assert!(!sem_res[0]["result"]["data"].as_array().unwrap().is_empty());

        // callHierarchy: prepare + incoming + outgoing on `add` / `main`
        let prep_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 16, "method": "textDocument/prepareCallHierarchy",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 0, "character": 1 } }
        }));
        let item = prep_res[0]["result"][0].clone();
        assert_eq!(item["name"], "add");

        let inc_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 17, "method": "callHierarchy/incomingCalls",
            "params": { "item": item }
        }));
        assert_eq!(inc_res[0]["result"][0]["from"]["name"], "main");

        let prep_main = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 18, "method": "textDocument/prepareCallHierarchy",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 1, "character": 1 } }
        }));
        let out_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 19, "method": "callHierarchy/outgoingCalls",
            "params": { "item": prep_main[0]["result"][0] }
        }));
        assert_eq!(out_res[0]["result"][0]["to"]["name"], "add");

        // codeAction + foldingRange + inlayHint on a legacy/multiline document
        let uri2 = "file:///p13_adv.cer";
        let src2 = "// line 1\n// line 2\nmodule demo;\nf(): i64 ->\n    x = 42,\n    return x\n.\n";
        state.handle_message(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri2, "text": src2 } }
        }));
        let ca_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 20, "method": "textDocument/codeAction",
            "params": { "textDocument": { "uri": uri2 }, "range": { "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 12 } } }
        }));
        assert!(!ca_res[0]["result"].as_array().unwrap().is_empty());

        let fold_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 21, "method": "textDocument/foldingRange",
            "params": { "textDocument": { "uri": uri2 } }
        }));
        assert!(fold_res[0]["result"].as_array().unwrap().len() >= 2);

        let hint_res = state.handle_message(json!({
            "jsonrpc": "2.0", "id": 22, "method": "textDocument/inlayHint",
            "params": { "textDocument": { "uri": uri2 }, "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 10, "character": 0 } } }
        }));
        assert_eq!(hint_res[0]["result"][0]["label"], ": i64");
    }
}
