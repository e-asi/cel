use super::{evaluate, Mode, Options};
use crate::shell::{Config, Session};
use celc_mir::sum_layout::Value;

#[test]
fn conditional_macros_use_definition_presence_and_skip_inactive_forms() {
    let source = r#"
-define(DEBUG, false).
-define(FLAG(value), value).
-ifdef(DEBUG).
    -ifndef(MISSING).
        -ifdef(FLAG).
            -define(RESULT, 42).
        -endif.
    -endif.
-else.
    -define(SKIPPED, 0).
    fn broken( {
    -ifdef(LINE).
        -define(RESULT, ?UNKNOWN).
    -endif.
-endif.
-ifdef(SKIPPED).
    fn main() -> i64 { ?UNKNOWN }
-endif.
-ifdef(LINE).
    main(): i64 -> ?RESULT .
-endif.
"#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
}

#[test]
fn conditional_imports_and_source_lines_follow_the_selected_branch() {
    let program = celc_parser::parse(r#"
module app.main.
-define(IMPORTS, true).
-ifdef(IMPORTS).
import app.math.
-else.
import missing;
-endif.
main(): i64 -> 42 .
"#).unwrap();
    assert_eq!(program.imports, ["app.math"]);

    let source = "-ifdef(MISSING).\n?UNKNOWN\n-else.\n?LINE\n-endif.";
    let result = evaluate(source, Mode::Snippet, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(4)));
}

#[test]
fn shell_conditional_definitions_commit_only_after_success() {
    for check_only in [false, true] {
        let mut session = Session::new(Config { check_only, ..Config::default() }).unwrap();
        session.submit("-define(DEBUG, false).").unwrap();
        session.submit(r#"
-ifdef(DEBUG).
-define(RESULT, 42).
answer(): i64 -> ?RESULT .
-else.
-define(RESULT, 0).
answer(): i64 -> ?UNKNOWN .
-endif.
"#).unwrap();
        assert_eq!(session.definitions(), ["fn answer", "macro DEBUG", "macro RESULT"]);

        let result = session.submit("-ifndef(MISSING).\n{answer(), ?LINE}\n-else.\n?UNKNOWN\n-endif.").unwrap();
        if !check_only {
            assert_eq!(result.outcome.reply, Some(Value::Record(vec![Value::I64(42), Value::I64(2)])));
        }
        assert!(session.submit("-ifdef(DEBUG).\n-define(ROLLBACK, 1).\nbad(): bool -> 42 .\n-endif.").is_err());
        assert!(session.submit("?ROLLBACK").is_err());
        session.reset();
        let result = session.submit("-ifdef(DEBUG).\n?UNKNOWN\n-endif.").unwrap();
        assert!(result.result_type.is_none());
    }
}

#[test]
fn shell_module_load_and_reload_select_using_module_macros() {
    let module_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/native-checks");
    let mut session = Session::new(Config { module_root, ..Config::default() }).unwrap();
    session.load_module("conditional").unwrap();
    session.reload_modules().unwrap();
    let result = session.submit("conditional.main()").unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(42)));
    assert!(session.submit("?DEBUG").is_err());
}

#[test]
fn malformed_conditionals_are_diagnosed_at_the_directive() {
    for (source, line, message) in [
        ("-else.\nfn main(){}", 1, "without an open conditional"),
        ("\n-endif.", 2, "without an open conditional"),
        ("-ifdef(X).\n-else.\n-else.\n-endif.", 3, "duplicate -else."),
        ("\n-ifndef(X).\nfn main(){}", 2, "missing -endif."),
        ("-ifdef(X)\nfn main(){}", 2, "expected ."),
        ("-ifdef(42).\n-endif.", 1, "expected macro name"),
        ("main() -> {\n-ifdef(X).\n-endif.\n}.", 2, "must be at the top level"),
    ] {
        let Err(errors) = evaluate(source, Mode::Program, Options::default()) else { panic!("expected error: {source}") };
        assert!(errors[0].message.contains(message), "{source}: {errors:?}");
        assert_eq!(errors[0].location.as_ref().map(|location| location.line), Some(line));
    }
    let source = "ifdef(value: i64): i64 -> value . main(): i64 -> -ifdef(42) .";
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::I64(-42)));
}
