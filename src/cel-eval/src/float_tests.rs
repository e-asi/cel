use super::{evaluate, Mode, Options};
use crate::shell::{Config, Session};
use celc_mir::sum_layout::{FloatKind, FloatValue, Value, ValueShape};

fn f32_value(value: f32) -> Value { Value::Float(FloatValue::F32(value.to_bits())) }
fn f64_value(value: f64) -> Value { Value::Float(FloatValue::F64(value.to_bits())) }

#[test]
fn literal_precision_follows_annotations_parameters_and_returns() {
    let result = evaluate("3.14", Mode::Snippet, Options::default()).unwrap();
    assert_eq!(result.result_type, Some(ValueShape::Float(FloatKind::F64)));
    let Value::Float(FloatValue::F64(bits)) = result.outcome.reply.unwrap() else { panic!("expected f64") };
    assert_eq!(f64::from_bits(bits).to_string(), "3.14");

    let source = r#"
        const STEP: f32 = -1.25e-1.
        add(value: f32): f32 -> value + STEP .
        main(): {f32, f32, f32} ->
            close: f32 = 1.000000059604644775390625000000000000000000001,
            {close, add(0.5), (1.0 + 2.0) * 0.5}
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        Value::Float(FloatValue::F32(0x3f80_0001)), f32_value(0.375), f32_value(1.5),
    ])));
}

#[test]
fn generic_float_calls_infer_from_tuple_slots_and_other_arguments() {
    let source = r#"
        twice<T: Scalar>(value: T): T -> value + value .
        add<T: Scalar>(left: T, right: T): T -> left + right .
        main(): {f32, f32, f32} ->
            x: f32 = 1.25,
            sum = add(0.5, x),
            {twice(0.25), twice(1.0 + x), sum}
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        f32_value(0.5), f32_value(4.5), f32_value(1.75),
    ])));
}

#[test]
fn arithmetic_and_comparisons_keep_float_width_and_ieee_semantics() {
    let source = r#"
        main(): {f32, f64, bool, bool} ->
            x: f32 = 2.25,
            x += 0.25,
            y = 2.0 + x,
            nan = 0.0 / 0.0,
            {-(y * 2.0 - 1.0) % 3.0, 2.0 / 0.0,
             x != 0.0 andalso x > 1.0 andalso 1.0 <= x andalso x >= 2.5 andalso x < 3.0,
             -0.0 == 0.0 andalso nan != nan andalso not (nan <= 1.0) andalso not (nan == nan)}
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    assert_eq!(result.outcome.reply, Some(Value::Record(vec![
        f32_value(-2.0), f64_value(f64::INFINITY), Value::Bool(true), Value::Bool(true),
    ])));
    for source in [
        "x: f32 = 1.25; y: f64 = 2.5; x + y",
        "x: f32 = 1.25; 2 + x",
        "x: f32 = 1e39; x",
        "1.0e+",
    ] {
        assert!(evaluate(source, Mode::Snippet, Options::default()).is_err(), "{source}");
    }
}

#[test]
fn shell_keeps_typed_float_values_between_submissions() {
    for check_only in [false, true] {
        let mut shell = Session::new(Config { check_only, ..Config::default() }).unwrap();
        shell.submit("x: f32 = 1.25").unwrap();
        shell.submit("x *= 2.0").unwrap();
        let result = shell.submit("1.0 + x").unwrap();
        assert_eq!(result.result_type, Some(ValueShape::Float(FloatKind::F32)));
        let compare = shell.submit("x >= 2.5").unwrap();
        assert_eq!(compare.result_type, Some(ValueShape::Bool));
        if !check_only {
            assert_eq!(result.outcome.reply, Some(f32_value(3.5)));
            assert_eq!(compare.outcome.reply, Some(Value::Bool(true)));
        }
    }
}

#[test]
fn float_actor_reply_round_trips_through_typed_messages() {
    let source = r#"
        actor Measure { Scale(value: f32): {f32, f64} -> {value / 2.0, 1.0e-3} . }
        main(): {f32, f64} ->
            worker = spawn(Measure),
            answer = call(worker, Measure::Scale(2.5)),
            stop(worker, Measure),
            answer
        .
    "#;
    let result = evaluate(source, Mode::Program, Options::default()).unwrap();
    let expected = Value::Record(vec![f32_value(1.25), f64_value(0.001)]);
    assert_eq!(result.outcome.reply, Some(expected.clone()));
    let shape = result.result_type.unwrap();
    let wire = celc_actor::nested_contract::encode_typed(&shape, &expected).unwrap();
    assert_eq!(celc_actor::nested_contract::decode_typed(&shape, &wire).unwrap(), expected);
}
