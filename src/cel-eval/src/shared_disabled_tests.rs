use super::*;
use celc_mir::sum_layout::Value as V;

#[test]
fn shared_is_disabled_in_program_resident_and_shell_entry_points() {
    let program = "main():Result<u64,String> -> c:Shared<u64>=shared_new(1)?,return shared_get(c).";
    let err = evaluate(program, Mode::Program, Options::default())
        .err()
        .expect("program Shared<T> must be rejected");
    assert!(
        err.iter().any(|d| d.message.contains("Shared<T> is disabled")),
        "expected disabled Shared diagnostic, got: {err:?}"
    );

    let resident_src =
        "actor Root{Make():Result<bool,String> -> c:Shared<u64>=shared_new(1)?,return Ok(true).}";
    let err = resident::Plan::compile(resident_src, "Root", Default::default())
        .err()
        .expect("resident Shared<T> must be rejected");
    assert!(
        err.iter().any(|d| d.message.contains("Shared<T> is disabled")),
        "expected disabled Shared diagnostic, got: {err:?}"
    );

    let mut session = shell::Session::new(shell::Config::default()).unwrap();
    let err = session
        .submit("c:Shared<u64>=shared_new(1)?")
        .err()
        .expect("shell Shared<T> must be rejected");
    assert!(
        err.iter().any(|d| d.message.contains("Shared<T> is disabled")),
        "expected disabled Shared diagnostic in shell, got: {err:?}"
    );
}

#[test]
fn std_table_atomic_and_mutex_replace_shared_cells_cleanly() {
    let source = r#"
    actor Counter {
        state { table:u64=0, atomic:u64=0 }
        Init():Result<bool,String> ->
            t=std::table::new(16, 4096)?,
            assert(std::table::init_counter(t, <<1>>, 10)?),
            a=std::atomic::new_i64(5)?,
            state.table=t,
            state.atomic=a,
            return Ok(true)
        .
        Bump(delta:i64):Result<i64,String> ->
            total=std::table::update_counter(state.table, <<1>>, delta)?,
            _prev=std::atomic::fetch_add_i64(state.atomic, delta)?,
            return Ok(total + std::atomic::load_i64(state.atomic)?)
        .
    }
    "#;
    let mut session = resident::Plan::compile(source, "Counter", Default::default())
        .unwrap()
        .start()
        .unwrap();
    assert_eq!(
        session.request("Init()").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::Bool(true))))
    );
    // table: 10 + 3 = 13, atomic: 5 + 3 = 8 => 21
    assert_eq!(
        session.request("Bump(3)").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::I64(21))))
    );
}
