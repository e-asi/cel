//! Safe mechanical source fixer (`cel fix PATH [--style erlang|rust] [--check] [--json]`).
//!
//! Uses `celc_lexer::tokenize` spans so string literals, raw strings, and comments
//! are never modified. Validates the rewritten source with `celc_lexer::tokenize`
//! and `celc_parser::formatter::format_source` before writing.
use std::fs;
use std::path::{Path, PathBuf};

use celc_lexer::{tokenize, Kind};

use super::fmt_cli::{format_source_with_style, Style};

const USAGE: &str = "cel fix [PATH] [--style erlang|rust] [--check] [--json]\n\
Apply safe mechanical formatting and style normalization to `.cer` files.\n\
  --style erlang   normalize `&&`/`||` to `andalso`/`orelse` and format whitespace (default)\n\
  --style rust     normalize `andalso`/`orelse` to `&&`/`||` and format whitespace\n\
  --check          exit 1 if any file would be modified without writing changes\n\
  --json           emit machine-readable JSON summary";

pub(crate) fn fix_source(source: &str, style: Style) -> Result<(String, usize), String> {
    let tokens = tokenize(source).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| format!("{}..{}: {}", e.span.start, e.span.end, e.message))
            .collect::<Vec<_>>()
            .join("\n")
    })?;

    let mut rewritten = String::with_capacity(source.len());
    let mut cursor = 0usize;
    let mut edits = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok.kind == Kind::Eof {
            break;
        }
        rewritten.push_str(&source[cursor..tok.span.start]);
        let raw = &source[tok.span.clone()];
        let next_adj = tokens.get(idx + 1).filter(|n| n.kind != Kind::Eof && n.span.start == tok.span.end);
        let next_raw = next_adj.map(|n| &source[n.span.clone()]);
        if style == Style::Erlang
            && raw == "module"
            && tokens.get(idx + 1).is_some_and(|t| matches!(t.kind, Kind::Ident(_)))
            && tokens
                .get(idx + 2)
                .is_some_and(|t| t.kind != Kind::Eof && &source[t.span.clone()] == ";")
        {
            let ident_tok = &tokens[idx + 1];
            let semi_tok = &tokens[idx + 2];
            rewritten.push_str(&source[tok.span.start..semi_tok.span.start]);
            rewritten.push('.');
            edits += 1;
            cursor = semi_tok.span.end;
            let _ = ident_tok;
            idx += 3;
            continue;
        }
        if style == Style::Erlang
            && raw == "export_all"
            && tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind != Kind::Eof && &source[t.span.clone()] == ";")
        {
            let semi_tok = &tokens[idx + 1];
            rewritten.push_str(&source[tok.span.start..semi_tok.span.start]);
            rewritten.push('.');
            edits += 1;
            cursor = semi_tok.span.end;
            idx += 2;
            continue;
        }
        if style == Style::Erlang && raw == "&" && next_raw == Some("&") {
            rewritten.push_str("andalso");
            edits += 1;
            cursor = next_adj.unwrap().span.end;
            idx += 2;
            continue;
        }
        let is_comp_bar = {
            let mut depth = 0i32;
            let mut found = false;
            let start = if raw == "|" && next_raw == Some("|") { idx + 2 } else { idx + 1 };
            for t in &tokens[start..] {
                let s = &source[t.span.clone()];
                match s {
                    "[" | "{" | "(" | "<<" => depth += 1,
                    "]" | "}" | ")" | ">>" => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    "<-" | "<=" if depth == 0 => {
                        found = true;
                        break;
                    }
                    ";" | "." if depth == 0 => break,
                    _ => {}
                }
            }
            found
        };
        if style == Style::Erlang && raw == "|" && next_raw == Some("|") && !is_comp_bar {
            rewritten.push_str("orelse");
            edits += 1;
            cursor = next_adj.unwrap().span.end;
            idx += 2;
            continue;
        }
        // Deprecated `import set.` / `import set;` -> `import sets.` / `import sets;`
        if raw == "import"
            && tokens
                .get(idx + 1)
                .is_some_and(|t| matches!(t.kind, Kind::Ident(_)) && &source[t.span.clone()] == "set")
            && tokens
                .get(idx + 2)
                .is_some_and(|t| t.kind != Kind::Eof && matches!(&source[t.span.clone()], "." | ";"))
        {
            let mod_tok = &tokens[idx + 1];
            rewritten.push_str(&source[tok.span.start..mod_tok.span.start]);
            rewritten.push_str("sets");
            edits += 1;
            cursor = mod_tok.span.end;
            idx += 2;
            continue;
        }
        // Safe deprecated stdlib module alias migration:
        // 1-to-1: `set:new` -> `sets:new`, `set:size` -> `sets:size`, `set::Set` -> `sets::Set`,
        //         `set:contains` -> `sets:is_element`, `set:insert` -> `sets:add_element`,
        //         `set:remove` -> `sets:del_element` (all collection-first).
        if matches!(tok.kind, Kind::Ident(_)) {
            if let Some(sep_tok) = tokens
                .get(idx + 1)
                .filter(|n| n.kind != Kind::Eof && n.span.start == tok.span.end && matches!(&source[n.span.clone()], ":" | "::"))
            {
                if let Some(member_tok) = tokens
                    .get(idx + 2)
                    .filter(|m| matches!(m.kind, Kind::Ident(_)) && m.span.start == sep_tok.span.end)
                {
                    let member = &source[member_tok.span.clone()];
                    if let Some((canon_mod, canon_mem)) = celc_parser::legacy_lint::safe_alias_call_replacement(raw, member) {
                        rewritten.push_str(canon_mod);
                        rewritten.push_str(&source[sep_tok.span.clone()]);
                        rewritten.push_str(canon_mem);
                        edits += 1;
                        cursor = member_tok.span.end;
                        idx += 3;
                        continue;
                    }
                    if let Some((canon_mod, canon_mem)) = celc_parser::legacy_lint::swapped_alias_call_replacement(raw, member) {
                        if let Some((arg1_span, arg2_span, close_idx)) =
                            find_two_call_args(source, &tokens, idx + 3)
                        {
                            let arg1_raw = source[arg1_span].trim();
                            let arg2_raw = source[arg2_span].trim();
                            let arg1_fixed = fix_source_pass(arg1_raw, style).unwrap_or_else(|_| arg1_raw.to_string());
                            let arg2_fixed = fix_source_pass(arg2_raw, style).unwrap_or_else(|_| arg2_raw.to_string());
                            rewritten.push_str(canon_mod);
                            rewritten.push_str(&source[sep_tok.span.clone()]);
                            rewritten.push_str(canon_mem);
                            rewritten.push('(');
                            rewritten.push_str(arg2_fixed.trim());
                            rewritten.push_str(", ");
                            rewritten.push_str(arg1_fixed.trim());
                            rewritten.push(')');
                            edits += 1;
                            cursor = tokens[close_idx].span.end;
                            idx = close_idx + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let replacement = match (style, raw) {
            (Style::Erlang, "&&") => Some("andalso"),
            (Style::Erlang, "||") if !is_comp_bar => Some("orelse"),
            (Style::Rust, "andalso") => Some("&&"),
            (Style::Rust, "orelse") => Some("||"),
            _ => None,
        };
        if let Some(rep) = replacement {
            rewritten.push_str(rep);
            edits += 1;
        } else {
            rewritten.push_str(raw);
        }
        cursor = tok.span.end;
        idx += 1;
    }
    rewritten.push_str(&source[cursor..]);

    if let Ok(Some(migrated)) = celc_parser::migrate_source_or_snippet_punctuation(&rewritten) {
        rewritten = migrated;
        edits += 1;
    }

    let formatted = format_source_with_style(&rewritten, style)?;
    if formatted != rewritten {
        edits += 1;
    }
    // Verify the result still lexes cleanly.
    tokenize(&formatted).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| format!("post-fix lex error {}..{}: {}", e.span.start, e.span.end, e.message))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    Ok((formatted, edits))
}

fn find_two_call_args(
    source: &str,
    tokens: &[celc_lexer::Token],
    lparen_idx: usize,
) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>, usize)> {
    let lparen = tokens.get(lparen_idx)?;
    if lparen.kind == Kind::Eof || &source[lparen.span.clone()] != "(" {
        return None;
    }
    let mut depth = 0i32;
    let mut comma_span: Option<std::ops::Range<usize>> = None;
    let mut i = lparen_idx + 1;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.kind == Kind::Eof {
            return None;
        }
        let s = &source[t.span.clone()];
        match s {
            "(" | "[" | "{" | "<<" => depth += 1,
            ")" if depth == 0 => {
                let comma = comma_span?;
                return Some((lparen.span.end..comma.start, comma.end..t.span.start, i));
            }
            ")" | "]" | "}" | ">>" => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            "," if depth == 0 => {
                if comma_span.is_some() {
                    return None; // More than 2 arguments
                }
                comma_span = Some(t.span.clone());
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn fix_source_pass(source: &str, style: Style) -> Result<String, String> {
    let (fixed, _) = fix_source(source, style)?;
    Ok(fixed)
}

fn collect_cer_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if !path.is_dir() {
        return Err(format!("path not found: {}", path.display()));
    }
    let entries = fs::read_dir(path)
        .map_err(|e| format!("cannot read directory {}: {e}", path.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.is_dir() {
            if matches!(name, "target" | ".git" | "vendor" | "node_modules" | "cbin" | "ebin") {
                continue;
            }
            collect_cer_files(&p, out)?;
        } else if name.ends_with(".cer") {
            out.push(p);
        }
    }
    Ok(())
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let mut target: Option<PathBuf> = None;
    let mut style = Style::Erlang;
    let mut check = false;
    let mut json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--check" => {
                check = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--style" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("--style requires `erlang` or `rust`\n{USAGE}");
                    return 2;
                };
                match Style::parse(val) {
                    Ok(s) => style = s,
                    Err(e) => {
                        eprintln!("{e}\n{USAGE}");
                        return 2;
                    }
                }
                i += 2;
            }
            flag if flag.starts_with("--style=") => {
                match Style::parse(&flag["--style=".len()..]) {
                    Ok(s) => style = s,
                    Err(e) => {
                        eprintln!("{e}\n{USAGE}");
                        return 2;
                    }
                }
                i += 1;
            }
            flag if flag.starts_with('-') => {
                eprintln!("unknown option: {flag}\n{USAGE}");
                return 2;
            }
            positional => {
                if target.replace(PathBuf::from(positional)).is_some() {
                    eprintln!("unexpected extra argument: {positional}\n{USAGE}");
                    return 2;
                }
                i += 1;
            }
        }
    }
    let root = target.unwrap_or_else(|| PathBuf::from("."));
    let mut files = Vec::new();
    if let Err(err) = collect_cer_files(&root, &mut files) {
        if json {
            println!("{{\"ok\":false,\"command\":\"fix\",\"error\":\"{}\"}}", err.replace('"', "\\\""));
        } else {
            eprintln!("fix error: {err}");
        }
        return 1;
    }
    files.sort();

    let mut changed = Vec::new();
    let mut errors = Vec::new();
    for file in &files {
        let src = match fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{}: {e}", file.display()));
                continue;
            }
        };
        match fix_source(&src, style) {
            Ok((fixed, _)) => {
                if fixed != src {
                    changed.push(file.display().to_string());
                    if !check {
                        if let Err(e) = fs::write(file, fixed.as_bytes()) {
                            errors.push(format!("{}: {e}", file.display()));
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("{}: {e}", file.display())),
        }
    }

    let ok = errors.is_empty() && (!check || changed.is_empty());
    if json {
        let changed_json: Vec<String> = changed
            .iter()
            .map(|p| format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect();
        let errors_json: Vec<String> = errors
            .iter()
            .map(|e| format!("\"{}\"", e.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect();
        println!(
            "{{\"ok\":{},\"command\":\"fix\",\"checked\":{},\"scanned\":{},\"changed\":[{}],\"errors\":[{}]}}",
            ok,
            check,
            files.len(),
            changed_json.join(","),
            errors_json.join(",")
        );
    } else {
        for f in &changed {
            if check {
                eprintln!("would fix: {f}");
            } else {
                println!("fixed: {f}");
            }
        }
        for e in &errors {
            eprintln!("error: {e}");
        }
        if errors.is_empty() && changed.is_empty() {
            println!("checked {} file(s): no fixes needed", files.len());
        }
    }
    if ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_source_rewrites_boolean_ops_without_touching_strings_or_comments() {
        let src = "f(a: bool, b: bool): bool ->  // a && b\n    s = \"a && b\",\n    a && b || false.\n";
        let (erl, edits) = fix_source(src, Style::Erlang).unwrap();
        assert!(edits >= 2);
        assert!(erl.contains("// a && b"));
        assert!(erl.contains("\"a && b\""));
        assert!(erl.contains("a andalso b orelse false."));

        let (rust, _) = fix_source(&erl, Style::Rust).unwrap();
        assert!(rust.contains("a && b || false."));
        assert!(rust.contains("\"a && b\""));
    }

    #[test]
    fn fix_source_migrates_all_deprecated_set_calls_including_swapped_args() {
        let src = "module app.\nimport set.\nf(k: i64): bool ->\n    s: set::Set<i64> = set:insert(set:new(), k),\n    s2 = set:remove(s, 1),\n    set:size(s2) > 0 andalso set:contains(s2, k).\n";
        let (fixed, edits) = fix_source(src, Style::Erlang).unwrap();
        assert!(edits >= 6);
        assert!(fixed.contains("import sets."));
        assert!(fixed.contains("sets::Set<i64>"));
        assert!(fixed.contains("sets:add_element(sets:new(), k)"));
        assert!(fixed.contains("sets:del_element(s, 1)"));
        assert!(fixed.contains("sets:size(s2)"));
        assert!(fixed.contains("sets:is_element(s2, k)"));
        assert!(!fixed.contains("set:"));
    }

    #[test]
    fn fix_source_migrates_loop_defer_and_final_branch_punctuation() {
        let src = "f(): i64 ->\n    defer { _ = 1; },\n    i = 0,\n    while i < 3 {\n        i += 1;\n        if i == 2 -> return i; end\n    },\n    i.\n";
        let (fixed, edits) = fix_source(src, Style::Erlang).unwrap();
        assert!(edits >= 1);
        assert!(fixed.contains("defer { _ = 1 },"));
        assert!(fixed.contains("i += 1,"));
        assert!(fixed.contains("if i == 2 -> return i end"));
        assert!(celc_parser::parse(&fixed).is_ok(), "{fixed}");
    }
}
