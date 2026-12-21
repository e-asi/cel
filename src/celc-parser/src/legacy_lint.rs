//! Lexer-based non-blocking legacy syntax warnings (`S3-#18`).
//!
//! Uses `celc_lexer::tokenize` so string literals, raw strings, and comments
//! are never flagged. All warnings have a corresponding mechanical fix in `cel fix`.
use celc_lexer::{tokenize, Kind};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyWarning {
    pub code: &'static str,
    pub span: Range<usize>,
    pub message: String,
}

/// Returns the canonical stdlib module name for a deprecated alias module,
/// matching `docs/api/erlang-stdlib-alignment.md`.
pub fn deprecated_module_alias(module: &str) -> Option<&'static str> {
    match module {
        "set" => Some("sets"),
        "table" => Some("ets"),
        _ => None,
    }
}

/// Returns a safe 1-to-1 `(canonical_module, canonical_member)` replacement
/// for alias calls that have identical arity and argument order.
pub fn safe_alias_call_replacement(module: &str, member: &str) -> Option<(&'static str, &'static str)> {
    match (module, member) {
        ("set", "new") => Some(("sets", "new")),
        ("set", "size") => Some(("sets", "size")),
        ("set", "Set") => Some(("sets", "Set")),
        _ => None,
    }
}

/// Returns a 2-argument swapped-order `(canonical_module, canonical_member)` replacement
/// where `alias:f(a, b)` maps safely to `canonical:g(b, a)`.
pub fn swapped_alias_call_replacement(module: &str, member: &str) -> Option<(&'static str, &'static str)> {
    match (module, member) {
        ("set", "contains") => Some(("sets", "is_element")),
        ("set", "insert") => Some(("sets", "add_element")),
        ("set", "remove") => Some(("sets", "del_element")),
        _ => None,
    }
}

/// Scan `source` for deprecated / legacy syntax patterns and return structured warnings.
pub fn lint_legacy_syntax(source: &str) -> Vec<LegacyWarning> {
    let Ok(tokens) = tokenize(source) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let has_erlang_module = tokens.windows(3).any(|w| {
        &source[w[0].span.clone()] == "module"
            && matches!(w[1].kind, Kind::Ident(_))
            && &source[w[2].span.clone()] == "."
    });

    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == Kind::Eof {
            break;
        }
        let raw = &source[tok.span.clone()];

        // 1. `module name;` -> recommend `module name.`
        if raw == "module"
            && tokens.get(i + 1).is_some_and(|t| matches!(t.kind, Kind::Ident(_)))
            && tokens
                .get(i + 2)
                .is_some_and(|t| t.kind != Kind::Eof && &source[t.span.clone()] == ";")
        {
            let semi = &tokens[i + 2];
            warnings.push(LegacyWarning {
                code: "W_LEGACY_MODULE_SEMI",
                span: tok.span.start..semi.span.end,
                message: "legacy `module name;` terminator; use `module name.` (auto-fixable with `cel fix`)".into(),
            });
            i += 3;
            continue;
        }

        // 2. `export_all;` -> recommend `export_all.`
        if raw == "export_all"
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind != Kind::Eof && &source[t.span.clone()] == ";")
        {
            let semi = &tokens[i + 1];
            warnings.push(LegacyWarning {
                code: "W_LEGACY_EXPORT_SEMI",
                span: tok.span.start..semi.span.end,
                message: "legacy `export_all;` terminator; use `export_all.` (auto-fixable with `cel fix`)".into(),
            });
            i += 2;
            continue;
        }

        // 3. `&&` / `||` in Erlang-style `.cer` modules -> recommend `andalso` / `orelse`
        if has_erlang_module {
            let next_adj = tokens
                .get(i + 1)
                .filter(|n| n.kind != Kind::Eof && n.span.start == tok.span.end);
            let next_raw = next_adj.map(|n| &source[n.span.clone()]);
            if raw == "&&" {
                warnings.push(LegacyWarning {
                    code: "W_LEGACY_BOOL_OP",
                    span: tok.span.clone(),
                    message: "use `andalso` instead of `&&` in Erlang-style modules (auto-fixable with `cel fix --style erlang`)".into(),
                });
                i += 1;
                continue;
            }
            if raw == "||" {
                warnings.push(LegacyWarning {
                    code: "W_LEGACY_BOOL_OP",
                    span: tok.span.clone(),
                    message: "use `orelse` instead of `||` in Erlang-style modules (auto-fixable with `cel fix --style erlang`)".into(),
                });
                i += 1;
                continue;
            }
            if raw == "&" && next_raw == Some("&") {
                warnings.push(LegacyWarning {
                    code: "W_LEGACY_BOOL_OP",
                    span: tok.span.start..next_adj.unwrap().span.end,
                    message: "use `andalso` instead of `&&` in Erlang-style modules (auto-fixable with `cel fix --style erlang`)".into(),
                });
                i += 2;
                continue;
            }
            if raw == "|" && next_raw == Some("|") {
                warnings.push(LegacyWarning {
                    code: "W_LEGACY_BOOL_OP",
                    span: tok.span.start..next_adj.unwrap().span.end,
                    message: "use `orelse` instead of `||` in Erlang-style modules (auto-fixable with `cel fix --style erlang`)".into(),
                });
                i += 2;
                continue;
            }
        }

        // 4. Deprecated stdlib module aliases (`set:*` -> `sets`, `table:*` -> `ets`)
        if matches!(tok.kind, Kind::Ident(_)) {
            if let Some(canonical) = deprecated_module_alias(raw) {
                let prev_is_module_kw = i > 0 && &source[tokens[i - 1].span.clone()] == "module";
                let prev_is_import_kw = i > 0 && &source[tokens[i - 1].span.clone()] == "import";
                let next_sep = tokens
                    .get(i + 1)
                    .filter(|n| n.kind != Kind::Eof && n.span.start == tok.span.end)
                    .map(|n| &source[n.span.clone()]);
                if prev_is_import_kw && !prev_is_module_kw {
                    let fix_hint = if raw == "set" {
                        " (auto-fixable with `cel fix`)"
                    } else {
                        ""
                    };
                    warnings.push(LegacyWarning {
                        code: "W_DEPRECATED_MODULE_ALIAS",
                        span: tok.span.clone(),
                        message: format!(
                            "module `{raw}` is a compatibility alias; prefer canonical `{canonical}`{fix_hint} (see docs/api/erlang-stdlib-alignment.md)"
                        ),
                    });
                    i += 1;
                    continue;
                }
                if !prev_is_module_kw && matches!(next_sep, Some(":" | "::")) {
                    if let Some(member_tok) = tokens
                        .get(i + 2)
                        .filter(|m| matches!(m.kind, Kind::Ident(_)) && m.span.start == tokens[i + 1].span.end)
                    {
                        let member = &source[member_tok.span.clone()];
                        let fix_hint = if safe_alias_call_replacement(raw, member).is_some()
                            || swapped_alias_call_replacement(raw, member).is_some()
                        {
                            " (auto-fixable with `cel fix`)"
                        } else {
                            ""
                        };
                        warnings.push(LegacyWarning {
                            code: "W_DEPRECATED_MODULE_ALIAS",
                            span: tok.span.start..member_tok.span.end,
                            message: format!(
                                "deprecated module alias `{raw}{}{member}`; prefer canonical module `{canonical}`{fix_hint}",
                                next_sep.unwrap()
                            ),
                        });
                        i += 3;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_legacy_module_semi_export_semi_and_bool_ops_outside_strings() {
        let src = "module demo;\nexport_all;\nf(a: bool, b: bool): bool -> a && b.\n";
        let warns = lint_legacy_syntax(src);
        let codes: Vec<&str> = warns.iter().map(|w| w.code).collect();
        assert_eq!(codes, vec!["W_LEGACY_MODULE_SEMI", "W_LEGACY_EXPORT_SEMI"]);

        let erl_src = "module demo.\nexport_all.\nf(a: bool, b: bool): bool -> // a && b\n  s = \"a || b\",\n  a && b || false.\n";
        let warns2 = lint_legacy_syntax(erl_src);
        assert_eq!(warns2.len(), 2);
        assert!(warns2.iter().all(|w| w.code == "W_LEGACY_BOOL_OP"));

        let alias_src = "module app.\nimport set.\nf(): u64 -> s = set:new(), set:size(s).\n";
        let warns3 = lint_legacy_syntax(alias_src);
        let alias_codes: Vec<&str> = warns3.iter().map(|w| w.code).collect();
        assert_eq!(
            alias_codes,
            vec!["W_DEPRECATED_MODULE_ALIAS", "W_DEPRECATED_MODULE_ALIAS", "W_DEPRECATED_MODULE_ALIAS"]
        );
    }
}
