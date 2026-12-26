use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> Outcome {
    evaluate(source, Mode::Program, Options::default())
        .unwrap()
        .outcome
}
#[test]
fn callable_programs_keep_managed_types_and_runtime_options() {
    let source = "inc(n: u64): u64 -> n + 1. main(): u64 -> step = fn_ref(inc), step(6).";
    let with_shared = format!("struct Holder {{ cell: Option<u64> }} {source}");
    assert_eq!(run(&with_shared).reply, Some(V::U64(7)));
    let runtime = Runtime {
        io: Some(cel_nested_vm::std_io::Config::default()),
        ..Runtime::default()
    };
    let execution = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(execution.outcome.reply, Some(V::U64(7)));
}
#[test]
fn closure_session_captures_escape_and_reuse_across_suspension() {
    let r = run(
        r#"render(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,std::json::stringify(std::json::unsigned(n))).
 factory(prefix:String):Fn<u64,String> -> return fn_ref(render,prefix).
 main():String -> prefix:String="saved:",callback:Fn<u64,String>=factory(prefix),std::time::sleep_ms(0),first:String=callback(7),second:String=callback(8),return str_concat(first,second)."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::Text("saved:7saved:8".into())));
    let bad = r#"render(prefix:String,n:u64):String -> return prefix. main():u64 -> prefix:String="moved",f=fn_ref(render,prefix),f(1),return len(prefix)."#;
    assert!(evaluate(bad, Mode::Program, Options::default()).is_err());
}
#[test]
fn closure_session_generic_function_values_and_higher_order_functions() {
    let r = run(
        r#"id<T>(value:T):T -> std::time::sleep_ms(0),return value.
 apply<T>(callback:Fn<T,T>,value:T):T -> return callback(value).
 main():u64 -> callback:Fn<u64,u64>=fn_ref(id),return apply(callback,7)+apply(fn_ref(id),8)."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::U64(15)));
    let r = run(
        r#"pick<T>(saved:T,value:T):T -> std::time::sleep_ms(0),return value.
 main():String -> callback:Fn<String,String>=fn_ref(pick,"capture"),a:String=callback("a"),return str_concat(a,callback("b"))."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::Text("ab".into())));
}
#[test]
fn closure_session_shell_retains_owned_captures_without_replaying_creation() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    s.submit(r#"capture():String -> print("created"),std::time::sleep_ms(0),return "saved:". render(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,std::json::stringify(std::json::unsigned(n)))."#).unwrap();
    let created = s
        .submit("callback:Fn<u64,String>=fn_ref(render,capture())")
        .unwrap();
    assert_eq!(created.outcome.error, None);
    assert_eq!(created.outcome.output, b"created");
    for (n, text) in [(7, "saved:7"), (8, "saved:8")] {
        let r = s.submit(&format!("callback({n})")).unwrap();
        assert_eq!(r.outcome.error, None);
        assert!(r.outcome.output.is_empty());
        assert_eq!(r.outcome.reply, Some(V::Text(text.into())));
    }
    s.submit(r#"other(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,"other")."#).unwrap();
    s.submit("second:Fn<u64,String>=fn_ref(other,\"new:\")")
        .unwrap();
    let r = s.submit("callback(9)").unwrap();
    assert_eq!(r.outcome.reply, Some(V::Text("saved:9".into())));
    let r = s.submit("second(0)").unwrap();
    assert_eq!(r.outcome.reply, Some(V::Text("new:other".into())));
}
#[test]
fn closure_session_shell_redefinition_is_checked_and_runtime_failure_is_atomic() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    s.submit("add(base:u64,n:u64):u64 -> std::time::sleep_ms(0),return base+n.")
        .unwrap();
    s.submit("callback:Fn<u64,u64>=fn_ref(add,10)")
        .unwrap();
    let failed = s
        .submit("transient:Fn<u64,u64>=fn_ref(add,99),assert(false)")
        .unwrap();
    assert!(failed.outcome.error.is_some());
    assert_eq!(s.bindings().len(), 1);
    s.submit("add(base:u64,n:u64):u64 -> std::time::sleep_ms(0),return base+n+1.")
        .unwrap();
    assert_eq!(
        s.submit("callback(2)").unwrap().outcome.reply,
        Some(V::U64(13))
    );
    assert!(s
        .submit("add(base:String,n:u64):u64 -> return len(base)+n.")
        .is_err());
    assert_eq!(
        s.submit("callback(3)").unwrap().outcome.reply,
        Some(V::U64(14))
    );
    assert!(s.drop_binding("callback"));
    s.submit("add(base:String,n:u64):u64 -> return len(base)+n.")
        .unwrap();
    s.reset();
    assert!(s.bindings().is_empty());
    assert!(s.definitions().is_empty());
}
#[test]
fn closure_session_shell_generic_values_survive_commands_and_check_only() {
    for check_only in [false, true] {
        let mut s = shell::Session::new(shell::Config {
            check_only,
            ..Default::default()
        })
        .unwrap();
        s.submit("id<T>(value:T):T -> std::time::sleep_ms(0),return value.")
            .unwrap();
        s.submit("callback:Fn<u64,u64>=fn_ref(id)").unwrap();
        let r = s.submit("callback(7)").unwrap();
        assert_eq!(r.outcome.error, None);
        assert_eq!(r.checked_only, check_only);
        if !check_only {
            assert_eq!(r.outcome.reply, Some(V::U64(7)));
        }
        s.submit("id<T>(value:T):T -> print(\"new\"),std::time::sleep_ms(0),return value.")
            .unwrap();
        let r = s.submit("callback(8)").unwrap();
        assert_eq!(r.outcome.error, None);
        if !check_only {
            assert_eq!(r.outcome.output, b"new");
            assert_eq!(r.outcome.reply, Some(V::U64(8)));
        }
    }
}
#[test]
fn closure_session_shell_nested_containers_survive_callable_schema_extension() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    s.submit(r#"struct Route{render:Fn<u64,String>}render(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,std::json::stringify(std::json::unsigned(n))). another(prefix:String,n:u64):String -> return str_concat(prefix,"new")."#).unwrap();
    s.submit(r#"handlers:Vec<Fn<u64,String>>=vec_new()"#)
        .unwrap();
    s.submit(r#"route:Route=Route{render:fn_ref(render,"route:")},vec_push(handlers,fn_ref(render,"list:"))"#).unwrap();
    s.submit(r#"next:Fn<u64,String>=fn_ref(another,"other:")"#)
        .unwrap();
    let r = s
        .submit("str_concat(route.render(1),handlers[0](2))")
        .unwrap();
    assert_eq!(r.outcome.error, None);
    assert_eq!(r.outcome.reply, Some(V::Text("route:1list:2".into())));
}
#[test]
fn closure_session_shell_imported_callbacks_reload_without_replaying_captures() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "cel-closure-module-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(root.join("app")).unwrap();
    let file = root.join("app/callback.cer");
    std::fs::write(&file,r#"module app.callback.render(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,"old")."#).unwrap();
    let mut s = shell::Session::new(shell::Config {
        module_root: root.clone(),
        ..Default::default()
    })
    .unwrap();
    s.load_module("app.callback").unwrap();
    s.submit(r#"callback:Fn<u64,String>=fn_ref(render,"kept:")"#)
        .unwrap();
    assert_eq!(
        s.submit("callback(1)").unwrap().outcome.reply,
        Some(V::Text("kept:old".into()))
    );
    std::fs::write(&file,r#"module app.callback.render(prefix:String,n:u64):String -> std::time::sleep_ms(0),return str_concat(prefix,"new")."#).unwrap();
    s.reload_modules().unwrap();
    assert_eq!(
        s.submit("callback(2)").unwrap().outcome.reply,
        Some(V::Text("kept:new".into()))
    );
    std::fs::write(
        &file,
        "module app.callback.render(prefix:String,n:u64):bool -> return true.",
    )
    .unwrap();
    assert!(s.reload_modules().is_err());
    assert_eq!(
        s.submit("callback(3)").unwrap().outcome.reply,
        Some(V::Text("kept:new".into()))
    );
    std::fs::remove_dir_all(root).unwrap();
}
