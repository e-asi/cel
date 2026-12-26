use super::{evaluate, evaluate_project, evaluate_source, Mode, Options};
use crate::shell::{Config, Session};
use celc_mir::sum_layout::Value;

#[test]
fn macro_overloads_group_arguments_and_coexist_with_postfix_propagation() {
    let source = r#"
        -define(a, 10).
        -define(a(), 20).
        -define(a(value), {value}).
        -define(a(left, right), left * right).
        -define(pass(value), value).
        const BASE: i64 = ?a.
        main(): Option<{i64, i64, i64, {i64}}> ->
            value: Option<i64> = Some(42),
            Some({BASE, ?a(), ?a(1 + 2, 3), ?a(?pass(?pass(value))?)})
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Some(Box::new(Value::Record(vec![
        Value::I64(10), Value::I64(20), Value::I64(9), Value::Record(vec![Value::I64(42)]),
    ])))));
}

#[test]
fn macro_stringification_reads_argument_tokens_without_expanding_them() {
    let source = r#"
        -define(spell(value), ??value).
        -define(forward(value), ?spell(value)).
        -define(a, 10).
        main(): {String, String, String} ->
            {?spell(?a), ?forward(1 /* skip */ + 2), ?spell(does_not_exist('ready', "x"))}
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::Text("? a".into()),
        Value::Text("1 + 2".into()),
        Value::Text("does_not_exist ( 'ready' , \"x\" )".into()),
    ])));
}

#[test]
fn coalescing_and_stringification_share_a_token_without_changing_macro_arguments() {
    let source = r#"
        -define(spell(value), ?? value).
        -define(trace(value, fallback), {??fallback, value??fallback}).
        -define(forward(value), ?spell(??value)).
        main(): {String, i64, String, String, bool} ->
            {text, number} = ?trace(None, 40 + 2),
            {text, number, ?spell(None ?? 42), ?forward(1 + 2), Some(false) ?? true}.
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::Text("40 + 2".into()),
        Value::I64(42),
        Value::Text("None ?? 42".into()),
        Value::Text("\"1 + 2\"".into()),
        Value::Bool(false),
    ])));
}

#[test]
fn a_return_statement_can_return_a_stringified_macro_argument() {
    let source = r#"
        -define(factory(value), fn(): String -> return ??value end).
        -define(single(fallback), {return ?? fallback}).
        pick(return: Option<i64>): {i64} -> ?single(42).
        main(): {String, {i64}} ->
            callback: Fn<String> = ?factory(40 + 2),
            {callback(), pick(None)}.
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::Text("40 + 2".into()),
        Value::Record(vec![Value::I64(42)]),
    ])));
}

#[test]
fn coalescing_checks_the_left_type_and_both_branch_types() {
    for (source, code) in [
        ("main(): i64 -> 1 ?? 2.", "CoalescingType"),
        ("main(): i64 -> result: Result<i64, bool> = Ok(1), result ?? 2.", "CoalescingType"),
        ("main(): i64 -> Some(1) ?? false.", "TypeMismatch"),
    ] {
        let Err(errors) = evaluate(source, Mode::Program, Options::default()) else {
            panic!("accepted {source}");
        };
        assert!(errors.iter().any(|error| error.code == code), "{source}: {errors:?}");
    }
}

#[test]
fn coalescing_only_suspends_in_the_selected_fallback_branch() {
    let result = evaluate(r#"
        async fallback(): u64 ->
            await std::time::sleep_ms(0),
            print("f"),
            return 42
        .
        async main(): u64 ->
            present: Option<u64> = Some(42),
            first = present ?? await fallback(),
            second: u64 = None ?? await fallback(),
            assert(first == second),
            return second
        .
    "#, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::U64(42)));
    assert_eq!(result.outcome.output, b"f");
}

#[test]
fn predefined_macros_follow_expansion_sites_in_files_and_actor_handlers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/macros");
    let result = evaluate_project(&path, "main", Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::I64(10),
        Value::Record(vec![Value::I64(42)]),
        Value::Record(vec![Value::Text("20 + 22".into()), Value::I64(42)]),
        Value::Record(vec![
            Value::Atom("main".into()), Value::Atom("main".into()),
            Value::I64(9), Value::Text("main.cer".into()),
        ]),
    ])));
    let source = "-define(here, {?MODULE_STRING, ?FUNC_NAME, ?FUNC_ARITY, ?LINE, ?FILE}).\nactor Worker { Report(value: i64): {String, atom, i64, i64, String} -> ?here . }\nmain(): {String, atom, i64, i64, String} ->\nworker = spawn(Worker), call(worker, Worker::Report(1))\n.";
    let result = evaluate_source(source, "worker.cer", Mode::Program, Options::default(), Default::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::Text("worker".into()), Value::Atom("Report".into()), Value::I64(1),
        Value::I64(2), Value::Text("worker.cer".into()),
    ])));
}

#[test]
fn shell_macros_are_retained_and_failed_declarations_are_atomic() {
    for check_only in [false, true] {
        let mut session = Session::new(Config { check_only, ..Config::default() }).unwrap();
        session.submit("-define(a, 10).").unwrap();
        session.submit("-define(a(value), {value}).").unwrap();
        session.submit("-define(spell(value), ??value).").unwrap();
        assert!(session.submit("-define(a, 0).").is_err());
        assert!(session.submit("-define(rollback, 1). bad(): bool -> 42 .").is_err());
        assert!(session.submit("?rollback").is_err());
        assert!(session.submit("?FUNC_NAME").is_err());
        assert!(session.submit("??a").is_err());
        session.submit("site(n: i64): {atom, i64, i64} ->\n{?FUNC_NAME, ?FUNC_ARITY, ?LINE}\n.").unwrap();
        assert_eq!(session.definitions(), ["fn site", "macro a", "macro a/1", "macro spell/1"]);
        let result = session.submit("{?a, ?a(42), ?spell(1+2), site(0),\n?LINE, ?MODULE, ?FILE}").unwrap();
        if !check_only {
            assert_eq!(result.outcome.reply, Some(Value::Record(vec![
                Value::I64(10),
                Value::Record(vec![Value::I64(42)]),
                Value::Text("1 + 2".into()),
                Value::Record(vec![Value::Atom("site".into()), Value::I64(1), Value::I64(2)]),
                Value::I64(2), Value::Atom("shell".into()), Value::Text("<shell>".into()),
            ])));
        }
        session.reset();
        assert!(session.definitions().is_empty());
        assert!(session.submit("?a").is_err());
    }
}

#[test]
fn macro_errors_report_the_call_site_and_bound_recursion() {
    for (source, message) in [
        ("main():i64 -> ?missing .", "undefined macro ?missing"),
        ("-define(a(x),x). main():i64 -> ?a(1,2) .", "undefined macro ?a/2"),
        ("-define(a(x,x),x). main() -> {}.", "duplicate macro parameter"),
        ("-define(a(x),??missing). main() -> {}.", "?? requires a parameter"),
        ("-define(LINE,1). main() -> {}.", "is reserved"),
        ("-define(a,1) main() -> {}.", "expected ."),
        ("-define(a,?a). main():i64 -> ?a .", "nesting exceeds"),
        ("main():i64 -> ?a . -define(a,1).", "undefined macro ?a"),
    ] {
        let Err(error) = evaluate(source, Mode::Program, Options::default()) else { panic!("expected error: {source}") };
        assert!(error.iter().any(|diag| diag.message.contains(message)), "{source}: {error:?}");
    }
    let Err(error) = evaluate("\n?missing", Mode::Snippet, Options::default()) else { panic!("expected undefined macro") };
    assert_eq!(error[0].location.as_ref().map(|location| location.line), Some(2));
}
