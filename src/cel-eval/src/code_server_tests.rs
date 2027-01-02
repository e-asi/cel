use super::*;
use crate::{evaluate_with_runtime, Mode, Options, Runtime};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}
fn atom(s: &str) -> Value {
    Value::atom(s).unwrap()
}
fn term_int(n: i64) -> Value {
    Value::Variant {
        tag: term::TAG_INT,
        payload: Some(Box::new(Value::I64(n))),
    }
}
fn terms(items: Vec<Value>) -> Value {
    Value::Vector {
        capacity: items.len(),
        elements: items.into(),
    }
}
fn library(n: i64) -> String {
    format!("module peer. calc(x:i64):i64 -> return x+{n}. hidden():i64 -> return 99.")
}

#[test]
fn code_path_precedence_reload_and_private_exports() {
    let root = std::env::temp_dir().join(format!("cel-code-path-{}", std::process::id()));
    let a = root.join("a");
    let b = root.join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("peer.cer"), library(1)).unwrap();
    std::fs::write(b.join("peer.cer"), library(9)).unwrap();
    let path = CodePath {
        prepend: vec![a.clone(), b.clone()],
        append: vec![b.clone()],
    };
    let runtime = Runtime {
        code_path: path.clone(),
        ..Default::default()
    };
    let run = evaluate_with_runtime(
        "main():i64 -> return peer:calc(3).",
        Mode::Program,
        Options::default(),
        runtime.clone(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::I64(12)),
        "{:?}",
        run.outcome.error
    );
    let mut shell = crate::shell::Session::new(crate::shell::Config {
        module_root: a.clone(),
        code_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        shell.submit("peer:calc(3)").unwrap().outcome.reply,
        Some(Value::I64(12))
    );
    let lookup = shell.submit(r#"std::code::is_loaded("peer")"#).unwrap();
    assert_eq!(
        lookup.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true)))),
        "{:?}",
        lookup.outcome.error
    );
    let source = r#"import std.term. async main():Result<Term,String> -> args:Vec<Term>=vec_new(),vec_push(args,std_term:int(3)),return std::code::apply('peer','calc',args)."#;
    let run = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(term_int(12)))),
        "{:?}",
        run.outcome.error
    );
    let mut s = Server {
        roots: path.directories(None).unwrap(),
        dirs: path.directories(None).unwrap(),
        package: None,
        package_ccm: None,
        dynamic_sources: Default::default(), dynamic_ccm: Default::default(), dynamic_filenames: Default::default(),
        linked: Default::default(),
        images: Default::default(),
        snapshot: Default::default(),
    };
    let call = |s: &mut Server, f: &str| {
        s.request(
            "std::code::apply",
            &[atom("peer"), atom(f), terms(vec![term_int(3)])],
            Default::default(),
            None,
        )
    };
    assert_eq!(call(&mut s, "calc").unwrap(), term_int(12));
    assert!(call(&mut s, "hidden").is_err());
    std::fs::write(
        b.join("peer.cer"),
        "module peer. calc():i64 -> return false.",
    )
    .unwrap();
    assert!(s
        .request("std::code::load_file", &[text("peer")], Default::default(), None)
        .is_err());
    assert_eq!(call(&mut s, "calc").unwrap(), term_int(12));
    std::fs::write(b.join("peer.cer"), library(15)).unwrap();
    s.request("std::code::load_file", &[text("peer")], Default::default(), None)
        .unwrap();
    assert_eq!(call(&mut s, "calc").unwrap(), term_int(18));
    let nested = b.join("domain");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join("math.cer"),
        "module domain.math. identity(x:i64):i64 -> return x.",
    )
    .unwrap();
    let answer = evaluate_with_runtime(
        "main():i64 -> return domain::math::identity(8).",
        Mode::Program,
        Default::default(),
        Runtime {
            code_path: path.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        answer.outcome.reply,
        Some(Value::I64(8)),
        "{:?}",
        answer.outcome.error
    );
    std::fs::remove_file(nested.join("math.cer")).unwrap();
    std::fs::remove_dir(nested).unwrap();
    assert!(s.location("../peer").is_err());
    s.request(
        "std::code::add_patha",
        &[text(a.to_str().unwrap())],
        Default::default(),
        None,
    )
    .unwrap();
    s.request("std::code::load_file", &[text("peer")], Default::default(), None)
        .unwrap();
    assert_eq!(call(&mut s, "calc").unwrap(), term_int(4));
    assert!(s
        .request("std::code::add_pathz", &[text("..")], Default::default(), None)
        .is_err());
    for dir in [&a, &b] {
        std::fs::remove_file(dir.join("peer.cer")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn code_loads_managed_libraries_without_starting_actors() {
    let modules = BTreeMap::from([
        ("app".into(), r#"module app. async main():Result<String,String> -> return await std::code::load_file("workers")."#.into()),
        ("workers".into(), "module workers. actor Counter{state{n:u64=0}Get():u64 -> return state.n.}".into()),
    ]);
    let run = crate::evaluate_in_memory_project_with_runtime(
        &modules,
        "app",
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(text("workers")))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn mixed_module_keeps_closure_helpers_and_rejects_transitive_driver_calls() {
    let server = Server {
        roots: vec![], dirs: vec![], package: None, package_ccm: None, dynamic_sources: Default::default(), dynamic_ccm: Default::default(), dynamic_filenames: Default::default(),
        linked: Default::default(), images: Default::default(), snapshot: Default::default(),
    };
    let image = server.compile_source("mixed", r#"
        module mixed.
        export [pure/1, via_io/1, via_apply/0].
        import std.term.
        add(offset:i64, value:i64):i64 -> return offset + value .
        pure(value:i64):i64 -> f:Fn<i64,i64>=fn_ref(add,2), return f(value) .
        path(s:String):Result<String,String> -> return std::fs::absname(s) .
        via_io(s:String):Result<String,String> -> return path(s) .
        dispatch():Result<Term,String> -> return std::code::apply('mixed','pure',[3]) .
        via_apply():Result<Term,String> -> return dispatch() .
    "#).unwrap();
    let call = |name, args: &[Value]| apply_image(&image, AtomId::try_intern(name).unwrap(), args, Default::default(), None);
    assert_eq!(call("pure", &[term_int(40)]).unwrap(), term_int(42));
    let string = Value::Variant { tag: term::TAG_STR, payload: Some(Box::new(text("."))) };
    for (name, args) in [("via_io", vec![string]), ("via_apply", vec![])] {
        assert_eq!(call(name, &args).unwrap_err(), "dynamic apply requires a synchronous module");
    }
    assert!(call("add", &[term_int(1), term_int(2)]).is_err());
}

#[test]
fn managed_module_reflection_reports_actor_types_without_starting_them() {
    let modules = BTreeMap::from([
        (
            "app".into(),
            r#"module app. import std.term. main():Result<bool,String> -> t = (std::code::apply('workers','module_info',['actors']))?, first = std_term:at(t, 0)?, matched = case first of Some(v) -> case std_term:as_atom(v) of Some(a) -> a == 'Counter'; None -> false end; None -> false end, return Ok(matched)."#.into(),
        ),
        (
            "workers".into(),
            "module workers. actor Counter{state{n:u64=0}Get():u64 -> return state.n.}".into(),
        ),
    ]);
    let run = crate::evaluate_in_memory_project_with_runtime(
        &modules,
        "app",
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true)))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn reflection_survives_source_free_deployment_and_option_changes() {
    use celc_project::{
        bundle::{compile_with_options, CompileOptions},
        config::ProjectConfig,
    };
    let dir = std::env::temp_dir().join(format!("cel-reflection-{}", std::process::id()));
    let root = dir.join("author");
    let source = root.join("src/domain");
    let deploy = dir.join("deploy");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&deploy).unwrap();
    let file = source.join("math.cer");
    std::fs::write(
        &file,
        "module domain.math.\nexport [twice/1].\ntwice(n:i64=2):i64 -> return n+n.\nhidden():i64 -> return 9.",
    )
    .unwrap();
    let cfg = ProjectConfig::default_for(&root);
    let mut options = CompileOptions {
        deterministic: true,
        debug_info: true,
        force: true,
        ..Default::default()
    };
    assert_eq!(
        compile_with_options(&cfg, &options, |_| Ok(()))
            .unwrap()
            .compiled,
        1
    );
    options.force = false;
    assert_eq!(
        compile_with_options(&cfg, &options, |_| Ok(()))
            .unwrap()
            .cached,
        1
    );
    let artifact = root.join("cbin/domain.math.ccm");
    std::fs::copy(&artifact, deploy.join("domain.math.ccm")).unwrap();
    options.debug_info = false;
    assert_eq!(
        compile_with_options(&cfg, &options, |_| Ok(()))
            .unwrap()
            .compiled,
        1
    );
    std::fs::remove_file(&file).unwrap();
    let runtime = Runtime {
        code_path: CodePath {
            prepend: vec![deploy.clone()],
            append: vec![],
        },
        ..Default::default()
    };
    let check_info = r#"
        import std.term.
        find_kv(list: Term, key: atom): Option<Term> ->
            n = case std_term:size(clone(list)) of Some(sz) -> sz; None -> 0 end,
            i: u64 = 0,
            while i < n {
                entry = case std_term:at(clone(list), i) of Ok(Some(v)) -> v; _ -> std_term:nil() end,
                k = case std_term:at(clone(entry), 0) of Ok(Some(v)) -> std_term:as_atom(v); _ -> None end,
                matched = case k of Some(a) -> a == key; None -> false end,
                if matched ->
                    return case std_term:at(entry, 1) of Ok(v) -> v; Err(_) -> None end
                end,
                i = i + 1
            },
            return None
        .
        main(): Result<bool, String> ->
            info = domain::math::module_info(),
            mod_ok = case find_kv(clone(info), 'module') of
                Some(v) -> case std_term:as_atom(v) of Some(a) -> a == 'domain.math'; None -> false end;
                None -> false
            end,
            compile = case find_kv(clone(info), 'compile') of Some(v) -> v; None -> std_term:nil() end,
            fmt_ok = case find_kv(clone(compile), 'format') of
                Some(v) -> case std_term:as_str(v) of Some(s) -> s == "ccm"; None -> false end;
                None -> false
            end,
            det_ok = case find_kv(clone(compile), 'deterministic') of
                Some(v) -> case std_term:as_bool(v) of Some(b) -> b; None -> false end;
                None -> false
            end,
            no_src = case find_kv(compile, 'source') of None -> true; Some(_) -> false end,
            dbg = case find_kv(info, 'debug_info') of Some(v) -> v; None -> std_term:nil() end,
            twice_dbg = case find_kv(dbg, 'twice/1') of Some(v) -> v; None -> std_term:nil() end,
            line_ok = case find_kv(twice_dbg, 'line') of
                Some(v) -> case std_term:as_int(v) of Some(n) -> n == 3; None -> false end;
                None -> false
            end,
            exports = domain::math::module_info('exports'),
            exp_len = case std_term:size(exports) of Some(n) -> n == 4; None -> false end,
            unknown_nil = std_term:is_nil(domain::math::module_info('does_not_exist')),
            return Ok(mod_ok andalso fmt_ok andalso det_ok andalso no_src andalso line_ok andalso exp_len andalso unknown_nil)
        .
    "#;
    let run = evaluate_with_runtime(check_info, Mode::Program, Options::default(), runtime.clone()).unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true)))),
        "{:?}",
        run.outcome.error
    );
    let source = r#"import std.term. main():Result<Term,String> -> return std::code::apply('domain.math','module_info',['module'])."#;
    let run = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Variant {
            tag: term::TAG_ATOM,
            payload: Some(Box::new(atom("domain.math"))),
        }))),
        "{:?}",
        run.outcome.error
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn code_facade_loads_a_library_from_an_in_memory_package() {
    let modules = BTreeMap::from([
        ("app".into(), r#"module app. import std.code. async main():Result<String,String> -> return await std_code:ensure_loaded("peer")."#.into()),
        ("peer".into(), library(3)),
    ]);
    let run = crate::evaluate_in_memory_project_with_runtime(
        &modules,
        "app",
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(text("peer")))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn load_source_exports_hot_reload_and_soft_purge() {
    let mut s = Server {
        roots: vec![],
        dirs: vec![],
        package: None,
        package_ccm: None,
        dynamic_sources: Default::default(), dynamic_ccm: Default::default(), dynamic_filenames: Default::default(),
        linked: Default::default(),
        images: Default::default(),
        snapshot: Default::default(),
    };
    let v1 = r#"module dyn_calc. export [add/2]. add(x:i64, y:i64):i64 -> print("ok"), return x + y . secret():i64 -> return 7 ."#;
    assert_eq!(
        s.request(
            "std::code::load_source",
            &[text("dyn_calc"), text(v1)],
            Default::default(),
            None,
        )
        .unwrap(),
        text("dyn_calc")
    );
    assert_eq!(
        s.request("std::code::is_loaded", &[text("dyn_calc")], Default::default(), None)
            .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        s.request("std::code::which", &[text("dyn_calc")], Default::default(), None)
            .unwrap(),
        text("dynamic:dyn_calc")
    );
    assert_eq!(
        s.request(
            "std::code::function_exported",
            &[text("dyn_calc"), text("add"), Value::U64(2)],
            Default::default(),
            None,
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        s.request(
            "std::code::function_exported",
            &[text("dyn_calc"), text("add"), Value::U64(1)],
            Default::default(),
            None,
        )
        .unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        s.request(
            "std::code::function_exported",
            &[text("dyn_calc"), text("secret"), Value::U64(0)],
            Default::default(),
            None,
        )
        .unwrap(),
        Value::Bool(false)
    );
    let exports = s
        .request("std::code::exports", &[text("dyn_calc")], Default::default(), None)
        .unwrap();
    let Value::Vector { elements: items, .. } = exports else {
        panic!("expected exports vector, got {exports:?}");
    };
    assert!(items.contains(&text("add/2")), "exports={items:?}");
    assert!(!items.contains(&text("secret/0")), "exports={items:?}");

    let call_add = |s: &mut Server| {
        s.request(
            "std::code::apply",
            &[
                atom("dyn_calc"),
                atom("add"),
                terms(vec![term_int(10), term_int(5)]),
            ],
            Default::default(),
            None,
        )
    };
    assert_eq!(call_add(&mut s).unwrap(), term_int(15));

    assert_eq!(
        s.request("std::code::soft_purge", &[text("dyn_calc")], Default::default(), None)
            .unwrap(),
        Value::Bool(true)
    );

    let broken_v2 = "module dyn_calc. add(x:i64, y:i64):i64 -> return false .";
    assert!(s
        .request(
            "std::code::load_source",
            &[text("dyn_calc"), text(broken_v2)],
            Default::default(),
            None,
        )
        .is_err());
    assert_eq!(call_add(&mut s).unwrap(), term_int(15));

    let v2 = "module dyn_calc. add(x:i64, y:i64):i64 -> return (x + y) * 2 .";
    s.request(
        "std::code::load_source",
        &[text("dyn_calc"), text(v2)],
        Default::default(),
        None,
    )
    .unwrap();
    assert_eq!(call_add(&mut s).unwrap(), term_int(30));

    let pinned = s
        .images
        .get("dyn_calc")
        .and_then(|slot| slot.old.clone())
        .expect("old generation present");
    assert_eq!(
        s.request("std::code::soft_purge", &[text("dyn_calc")], Default::default(), None)
            .unwrap(),
        Value::Bool(false)
    );
    drop(pinned);
    assert_eq!(
        s.request("std::code::soft_purge", &[text("dyn_calc")], Default::default(), None)
            .unwrap(),
        Value::Bool(true)
    );
    assert!(s.images.get("dyn_calc").unwrap().old.is_none());

    let consumer =
        "module dyn_use. import dyn_calc. run(n:i64):i64 -> return dyn_calc:add(n, 1) .";
    s.request(
        "std::code::load_source",
        &[text("dyn_use"), text(consumer)],
        Default::default(),
        None,
    )
    .unwrap();
    assert_eq!(
        s.request(
            "std::code::apply",
            &[atom("dyn_use"), atom("run"), terms(vec![term_int(4)])],
            Default::default(),
            None,
        )
        .unwrap(),
        term_int(10)
    );
}

#[test]
fn eval_runs_sandboxed_expressions_and_enforces_budgets() {
    let source = r#"
        import std.code.
        import std.term.
        async main(): Result<i64, String> ->
            ra = await std_code:eval("1 + 2 * 3"),
            a = ra?,
            rb = await std_code:eval("lists:sum(lists:seq(1, 5))"),
            b = rb?,
            rok = await std_code:load_source("dyn_m", "module dyn_m. dbl(x:i64): i64 -> return x*2."),
            ok = rok?,
            rhas = await std_code:function_exported(ok, "dbl", 1),
            has = rhas?,
            args: Vec<Term> = vec_new(),
            vec_push(args, std_term:int(21)),
            rc = std_code:apply('dyn_m', 'dbl', args),
            c = rc?,
            val = case std_term:as_int(c) of Some(v) -> v; None -> -1 end,
            if has -> return Ok(val) end,
            return Err("missing export")
        .
    "#;
    let run = evaluate_with_runtime(source, Mode::Program, Options::default(), Runtime::default())
        .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::I64(42)))),
        "{:?}",
        run.outcome.error
    );

    let mut s = Server {
        roots: vec![],
        dirs: vec![],
        package: None,
        package_ccm: None,
        dynamic_sources: Default::default(), dynamic_ccm: Default::default(), dynamic_filenames: Default::default(),
        linked: Default::default(),
        images: Default::default(),
        snapshot: Default::default(),
    };
    let huge = "1+".repeat(40_000) + "1";
    assert!(s
        .request("std::code::eval", &[text(&huge)], Default::default(), None)
        .is_err());

    let tight = owned_async::Options {
        max_memory_bytes: 1,
        ..Default::default()
    };
    let loop_expr = "i = 0, while i < 10000 { i = i + 1 }, i";
    assert!(s
        .request("std::code::eval", &[text(loop_expr)], tight, None)
        .is_err());

    let actor_src = "actor A { state { x: i64 = 0 } Get(): i64 -> return state.x . }";
    assert!(s
        .request("std::code::eval", &[text(actor_src)], Default::default(), None)
        .is_err());
}

#[test]
fn apply_atom_term_types_errors_and_fast_path_reload() {
    let source = r#"
        import std.code.
        import std.term.
        async main(): Result<i64, String> ->
            _ = (await std_code:load_source(
                "fast_m",
                "module fast_m.
                 add(a: i64, b: i64): i64 -> return a + b.
                 greet(who: String, tag: atom): String -> return who.
                 sum_list(xs: Vec<i64>): i64 ->
                     total: i64 = 0,
                     for x in xs { total = total + x },
                     return total."
            ))?,

            // Repeated calls hit the in-thread fast path.
            total: i64 = 0,
            i: i64 = 0,
            while i < 50 {
                args: Vec<Term> = vec_new(),
                vec_push(args, std_term:int(i)),
                vec_push(args, std_term:int(1)),
                t = (std_code:apply('fast_m', 'add', args))?,
                v = case std_term:as_int(t) of Some(x) -> x; None -> -100000 end,
                total = total + v,
                i = i + 1
            },

            // String + atom round-trip.
            gargs: Vec<Term> = vec_new(),
            vec_push(gargs, std_term:str("ucell")),
            vec_push(gargs, std_term:atom('ok')),
            gt = (std_code:apply('fast_m', 'greet', gargs))?,
            gs = case std_term:as_str(gt) of Some(s) -> s; None -> "" end,
            if gs != "ucell" -> return Err("bad str") end,

            // List<Heap<Term>> -> Vec<i64> round-trip.
            lst = std_term:empty_list(),
            lst = std_term:push(lst, std_term:int(10))?,
            lst = std_term:push(lst, std_term:int(20))?,
            lst = std_term:push(lst, std_term:int(12))?,
            largs: Vec<Term> = vec_new(),
            vec_push(largs, lst),
            lt = (std_code:apply('fast_m', 'sum_list', largs))?,
            list_sum: i64 = case std_term:as_int(lt) of Some(v) -> v; None -> -100000 end,

            // Type mismatch returns Err cleanly without crashing.
            bad_args: Vec<Term> = vec_new(),
            vec_push(bad_args, std_term:str("oops")),
            vec_push(bad_args, std_term:int(1)),
            bad_res = std_code:apply('fast_m', 'add', bad_args),
            bad_ok: bool = case bad_res of Ok(_) -> true; Err(_) -> false end,
            if bad_ok -> return Err("expected type mismatch") end,

            // Hot-reload updates the fast-path snapshot immediately.
            _ = (await std_code:load_source(
                "fast_m",
                "module fast_m. add(a: i64, b: i64): i64 -> return (a + b) * 10."
            ))?,
            rargs: Vec<Term> = vec_new(),
            vec_push(rargs, std_term:int(3)),
            vec_push(rargs, std_term:int(4)),
            rt = (std_code:apply('fast_m', 'add', rargs))?,
            reloaded: i64 = case std_term:as_int(rt) of Some(v) -> v; None -> -100000 end,

            // sum(1..=50) = 1275, list_sum = 42, reloaded = 70 -> 1387
            return Ok(total + list_sum + reloaded)
        .
    "#;
    let run = evaluate_with_runtime(source, Mode::Program, Options::default(), Runtime::default())
        .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::I64(1387)))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn apply_sync_fn_list_literal_sugar_and_std_alias() {
    let modules = BTreeMap::from([
        (
            "app".into(),
            r#"
                module app.
                import std.code.
                import std.term.
                main(): Result<i64, String> ->
                    r1 = std::code::apply('plusmod', 'add', [20, 22])?,
                    v1 = case std_term:as_int(r1) of Some(n) -> n; None -> -1 end,
                    r2 = std_code:apply('plusmod', 'add', [10, 5])?,
                    v2 = case std_term:as_int(r2) of Some(n) -> n; None -> -1 end,
                    // Short stdlib alias 'filename' and canonical 'std.filename' both resolve directly.
                    b1 = std::code::apply('filename', 'basename', ["/a/b/c.cer"])?,
                    b2 = std::code::apply('std.filename', 'basename', ["/a/b/c.cer"])?,
                    s1 = case std_term:as_str(b1) of Some(s) -> s; None -> "" end,
                    s2 = case std_term:as_str(b2) of Some(s) -> s; None -> "" end,
                    if s1 != "c.cer" -> return Err("basename mismatch 1") end,
                    if s2 != "c.cer" -> return Err("basename mismatch 2") end,
                    return Ok(v1 + v2)
                .
            "#.into(),
        ),
        (
            "plusmod".into(),
            "module plusmod. add(a: i64, b: i64): i64 -> return a + b .".into(),
        ),
    ]);
    let run = crate::evaluate_in_memory_project_with_runtime(
        &modules,
        "app",
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::I64(57)))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn apply_loaded_target_shares_actor_fuel_and_stays_fair_on_single_worker() {
    let source = r#"
        import std.code.
        import std.term.

        actor Spinner {
            state { done: i64 = 0 }
            Run(n: i64): Result<i64, String> ->
                r = std::code::apply('spin_mod', 'spin', [std_term:int(n)])?,
                v = case std_term:as_int(r) of Some(x) -> x; None -> -1 end,
                state.done = v,
                return Ok(v)
            .
        }

        actor TimerActor {
            state { elapsed: u64 = 0 }
            Tick(start_ms: u64): u64 ->
                await std::time::sleep_ms(10),
                state.elapsed = std::time::monotonic_ms() - start_ms,
                return state.elapsed
            .
        }

        async main(): Result<Vec<u64>, String> ->
            _ = (await std_code:load_source(
                "spin_mod",
                "module spin_mod.
                 spin(n: i64): i64 ->
                     i: i64 = 0,
                     acc: i64 = 0,
                     while i < n {
                         acc = acc + (i % 7),
                         i = i + 1
                     },
                     return acc."
            ))?,
            // Warm up spin_mod so it is already loaded in the snapshot.
            _ = std::code::apply('spin_mod', 'spin', [10])?,

            spinner = spawn(Spinner),
            timer = spawn(TimerActor),

            t0 = std::time::monotonic_ms(),
            // Launch heavy ~80-150ms apply on Spinner and 10ms timer on TimerActor concurrently on 1 worker.
            f_spin = request(spinner, Spinner::Run(2500000)),
            f_timer = request(timer, TimerActor::Tick(t0)),

            timer_opt = receive(f_timer, TimerActor::Tick, 5000)?,
            timer_ms = case timer_opt of Some(ms) -> ms; None -> 99999 end,
            spin_opt = receive(f_spin, Spinner::Run, 10000)?,
            spin_ms = std::time::monotonic_ms() - t0,
            spin_ok = case spin_opt of Some(Ok(_)) -> true; _ -> false end,
            if not spin_ok -> return Err("spin failed") end,

            out: Vec<u64> = vec_new(),
            vec_push(out, timer_ms),
            vec_push(out, spin_ms),
            return Ok(out)
        .
    "#;
    let run = evaluate_with_runtime(source, Mode::Program, Options::default(), Runtime::default()).unwrap();
    let Some(Value::Ok(inner)) = run.outcome.reply else {
        panic!("unexpected reply={:?} error={:?}", run.outcome.reply, run.outcome.error);
    };
    let Value::Vector { elements, .. } = *inner else {
        panic!("expected vector, got {inner:?}");
    };
    let (Value::U64(timer_ms), Value::U64(spin_ms)) = (&elements[0], &elements[1]) else {
        panic!("expected u64 pair, got {elements:?}");
    };
    // Timer must fire promptly while the loaded apply target yields on the same Actor's fuel.
    assert!(
        *timer_ms < *spin_ms || *timer_ms <= 50,
        "expected timer ({timer_ms} ms) to fire well before spin finished ({spin_ms} ms)"
    );
}


#[test]
fn apply_p1_helper_isolation_fault_boundary_aliases_and_json_compat() {
    let modules = BTreeMap::from([
        (
            "app".into(),
            r#"
                module app.
                import std.code.
                import std.term.

                // Same helper name as target module, intentionally different result (+1000 vs +1).
                bump(n: i64): i64 -> return n + 1000 .

                async main(): Result<i64, String> ->
                    // Warm up caller's own bump so caller HelperJit compiles `bump`.
                    caller_v = bump(4),
                    if caller_v != 1004 -> return Err("caller bump mismatch") end,

                    // P1-1: Auto-load call AND preloaded call must both invoke target's bump (+1 -> 5, NOT 1004).
                    r1 = (std_code:apply('target_mod', 'entry', [4]))?,
                    v1: i64 = case std_term:as_int(r1) of Some(x) -> x; None -> -1 end,
                    r2 = (std_code:apply('target_mod', 'entry', [4]))?,
                    v2: i64 = case std_term:as_int(r2) of Some(x) -> x; None -> -1 end,
                    if v1 != 5 -> return Err("first-load helper wrong") end,
                    if v2 != 5 -> return Err("preloaded helper wrong") end,

                    // P1-2: Arithmetic fault must be catchable as Err on BOTH first load and preloaded call.
                    f1 = std_code:apply('fault_mod', 'quot', [0]),
                    f1_caught: bool = case f1 of Err(_) -> true; Ok(_) -> false end,
                    f2 = std_code:apply('fault_mod', 'quot', [0]),
                    f2_caught: bool = case f2 of Err(_) -> true; Ok(_) -> false end,
                    if not f1_caught -> return Err("first-load fault not caught") end,
                    if not f2_caught -> return Err("preloaded fault not caught") end,

                    // P1-3: User module `math` must NOT be clobbered by loading `std.math` (either order).
                    m1 = (std_code:apply('math', 'marker', []))?,
                    mv1: i64 = case std_term:as_int(m1) of Some(x) -> x; None -> -1 end,
                    _sm = (std_code:apply('std.math', 'abs_f64', [std_term:float(-9.0)]))?,
                    m2 = (std_code:apply('math', 'marker', []))?,
                    mv2: i64 = case std_term:as_int(m2) of Some(x) -> x; None -> -1 end,
                    if mv1 != 37 -> return Err("user math before std.math wrong") end,
                    if mv2 != 37 -> return Err("user math clobbered after std.math") end,

                    // P1-3b: `std_filename` alias must work on fast path.
                    fn_res = (std_code:apply('std_filename', 'basename', [std_term:str("/a/b/c.txt")]))?,
                    fn_s: String = case std_term:as_str(fn_res) of Some(s) -> s; None -> "" end,
                    if fn_s != "c.txt" -> return Err("std_filename alias failed") end,

                    // P2-4: Business function returning Json must decode to native Term::Int(42), not __encoded_json Map.
                    jt = (std_code:apply('json_mod', 'answer', []))?,
                    jv: i64 = case std_term:as_int(jt) of Some(x) -> x; None -> -1 end,
                    if jv != 42 -> return Err("Json return did not decode to Term::Int(42)") end,

                    return Ok(v1 + v2 + mv2 + jv)
                .
            "#
            .into(),
        ),
        (
            "target_mod".into(),
            r#"
                module target_mod.
                bump(n: i64): i64 -> return n + 1 .
                entry(n: i64): i64 -> return bump(n) .
            "#
            .into(),
        ),
        (
            "fault_mod".into(),
            r#"
                module fault_mod.
                quot(d: i64): i64 -> return 10 / d .
            "#
            .into(),
        ),
        (
            "math".into(),
            r#"
                module math.
                marker(): i64 -> return 37 .
            "#
            .into(),
        ),
        (
            "json_mod".into(),
            r#"
                module json_mod.
                import std.json.
                answer(): Json -> return std_json:int(42) .
            "#
            .into(),
        ),
    ]);
    let run = crate::evaluate_in_memory_project_with_runtime(
        &modules,
        "app",
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::I64(5 + 5 + 37 + 42)))),
        "{:?}",
        run.outcome.error
    );
}

#[test]
fn soft_purge_respects_active_dynamic_module_execution_lease() {
    let mut s = Server {
        roots: vec![],
        dirs: vec![],
        package: None,
        package_ccm: None,
        dynamic_sources: Default::default(), dynamic_ccm: Default::default(), dynamic_filenames: Default::default(),
        linked: Default::default(),
        images: Default::default(),
        snapshot: Default::default(),
    };
    let v1 = "module lease_mod. calc(x: i64): i64 -> return x + 1 .";
    s.request(
        "std::code::load_source",
        &[text("lease_mod"), text(v1)],
        Default::default(),
        None,
    )
    .unwrap();

    // Simulate fast-path DynamicApplyPlan::Call: clone only DynamicModule and drop Arc<Image>.
    let lease_module = s
        .images
        .get("lease_mod")
        .and_then(|slot| slot.current.dynamic.clone())
        .expect("dynamic module compiled");
    assert!(lease_module.is_in_use());

    // Hot-reload v2 so v1 moves to slot.old with Arc::strong_count(old) == 1,
    // while lease_module still represents an in-flight/executing v1 call frame.
    let v2 = "module lease_mod. calc(x: i64): i64 -> return x + 2 .";
    s.request(
        "std::code::load_source",
        &[text("lease_mod"), text(v2)],
        Default::default(),
        None,
    )
    .unwrap();
    let old = s.images.get("lease_mod").unwrap().old.as_ref().unwrap();
    assert_eq!(Arc::strong_count(old), 1);

    let purged_while_active = s
        .request("std::code::soft_purge", &[text("lease_mod")], Default::default(), None)
        .unwrap();
    assert_eq!(
        purged_while_active,
        Value::Bool(false),
        "soft_purge must refuse while an active DynamicModule execution lease exists"
    );
    assert!(s.images.get("lease_mod").unwrap().old.is_some());

    // Once the active dynamic call finishes and releases its lease, soft_purge succeeds.
    drop(lease_module);
    let purged_after_release = s
        .request("std::code::soft_purge", &[text("lease_mod")], Default::default(), None)
        .unwrap();
    assert_eq!(purged_after_release, Value::Bool(true));
    assert!(s.images.get("lease_mod").unwrap().old.is_none());
}

#[test]
fn std_compile_and_load_binary_support_in_memory_and_outdir_ccm_with_macros() {
    let dir = std::env::temp_dir().join(format!("cel-compile-stdlib-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let src_dir = dir.join("src");
    let inc_dir = dir.join("inc");
    let out_dir = dir.join("cbin");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&inc_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    std::fs::write(
        inc_dir.join("mac_defs.cer"),
        "module mac_defs.\nexport [?BASE_OFFSET].\n-define(BASE_OFFSET, 100).\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("calc_peer.cer"),
        "module calc_peer.\nexport [compute/1].\ncompute(x: i64): i64 -> return x + ?mac_defs::BASE_OFFSET.\n",
    )
    .unwrap();

    let runtime = Runtime {
        code_root: Some(dir.clone()),
        io: Some(cel_nested_vm::std_io::Config {
            root: dir.clone(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let driver_src = r#"
        import std.compile.
        import std.code.
        import std.filelib.
        import std.term.
        import std.option.
        import std.vec.

        async main(): Result<{i64, i64, String, bool}, String> ->
            // 1. In-memory compile (`OptionItem::Binary` + `OptionItem::IncludeDir`) + `code:load_binary/3`
            art1_res: Result<compile::Artifact, String> = await compile:file(
                "src/calc_peer.cer",
                [compile::OptionItem::Binary, compile::OptionItem::IncludeDir("inc")]
            ),
            art1 = art1_res?,
            if art1.module_name != "calc_peer" -> return Err("unexpected module_name") end,
            if art1.output_path != "" -> return Err("binary compile should not write output_path") end,
            ld1_res: Result<String, String> = await code:load_binary(
                clone(art1.module_name),
                "src/calc_peer.cer",
                art1.ccm_bytes
            ),
            _ = ld1_res?,
            which1_res: Result<String, String> = await code:which("calc_peer"),
            which1 = which1_res?,
            args1: Vec<Term> = vec:from([term:int(23)]),
            call1_res: Result<Term, String> = code:apply('calc_peer', 'compute', args1),
            t1 = call1_res?,
            v1 = option:unwrap_or(term:as_int(t1), -1),

            // 2. `compile:forms/3` writing `.ccm` to `cbin/` + `code:add_patha` + `code:load_file`
            forms_res: Result<compile::Artifact, String> = await compile:forms(
                "calc_peer",
                "module calc_peer. export [compute/1]. compute(x: i64): i64 -> return x * 10.",
                [compile::OptionItem::Outdir("cbin"), compile::OptionItem::Deterministic]
            ),
            art2 = forms_res?,
            has_ccm_res: Result<bool, String> = await filelib:is_regular("cbin/calc_peer.ccm"),
            has_ccm = has_ccm_res?,
            pa_res: Result<bool, String> = await code:add_patha("cbin"),
            _ = pa_res?,
            lf_res: Result<String, String> = await code:load_file("calc_peer"),
            _ = lf_res?,
            args2: Vec<Term> = vec:from([term:int(23)]),
            call2_res: Result<Term, String> = code:apply('calc_peer', 'compute', args2),
            t2 = call2_res?,
            v2 = option:unwrap_or(term:as_int(t2), -1),
            return Ok({v1, v2, which1, art2.output_path == "cbin/calc_peer.ccm" andalso has_ccm}).
    "#;

    let run = evaluate_with_runtime(driver_src, Mode::Program, Options::default(), runtime.clone())
        .unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Record(vec![
            Value::I64(123),
            Value::I64(230),
            Value::Text("src/calc_peer.cer".into()),
            Value::Bool(true),
        ])))),
        "{:?}",
        run.outcome.error
    );

    // 3. Invalid source fails cleanly with compiler diagnostics without corrupting VM state
    let bad_src = r#"
        import std.compile.
        async main(): Result<bool, String> ->
            res: Result<compile::Artifact, String> = await compile:forms(
                "broken_mod",
                "module broken_mod. export [bad/0]. bad(): i64 -> return false."
            ),
            case res of
                Ok(_) -> return Ok(false);
                Err(_) -> return Ok(true)
            end.
    "#;
    let bad_run = evaluate_with_runtime(bad_src, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(
        bad_run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true)))),
        "{:?}",
        bad_run.outcome.error
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn atomic_load_and_compile_files_commit_joint_signature_upgrades_and_rollback_on_error() {
    let dir = std::env::temp_dir().join(format!("cel-atomic-load-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let src_dir = dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    // v1: provider exports val/1 -> i64, consumer calls provider:val(x)
    std::fs::write(
        src_dir.join("at_prov.cer"),
        "module at_prov.\nexport [val/1].\nval(x: i64): i64 -> return x + 1.\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("at_cons.cer"),
        "module at_cons.\nimport at_prov.\nexport [run/1].\nrun(x: i64): i64 -> return at_prov:val(x) * 2.\n",
    )
    .unwrap();

    let runtime = Runtime {
        code_root: Some(dir.clone()),
        io: Some(cel_nested_vm::std_io::Config {
            root: dir.clone(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let driver_src = r#"
        import std.compile.
        import std.code.
        import std.fs.
        import std.option.
        import std.term.
        import std.vec.

        async main(): Result<{i64, i64, i64}, String> ->
            // 1. Batch compile v1 and atomic_load
            arts1_res: Result<Vec<compile::Artifact>, String> = await compile:files(
                ["src/at_prov.cer", "src/at_cons.cer"],
                [compile::OptionItem::Binary]
            ),
            arts1 = arts1_res?,
            batch1: Vec<{String, String, Binary}> = vec:from([
                {clone(arts1[0].module_name), "src/at_prov.cer", clone(arts1[0].ccm_bytes)},
                {clone(arts1[1].module_name), "src/at_cons.cer", clone(arts1[1].ccm_bytes)}
            ]),
            al1_res: Result<Vec<String>, String> = await code:atomic_load(batch1),
            _ = al1_res?,
            args1: Vec<Term> = vec:from([term:int(10)]),
            c1_res: Result<Term, String> = code:apply('at_cons', 'run', args1),
            t1 = c1_res?,
            v1 = option:unwrap_or(term:as_int(t1), -1),

            // 2. Simultaneous cross-module signature change (at_prov removes val/1 and adds val2/2;
            //    sequential one-by-one loading would break compatibility, atomic_load succeeds!)
            w1_res: Result<u64, String> = await fs:write_text(
                "src/at_prov.cer",
                "module at_prov.\nexport [val2/2].\nval2(x: i64, bonus: i64): i64 -> return x + bonus.\n"
            ),
            _ = w1_res?,
            w2_res: Result<u64, String> = await fs:write_text(
                "src/at_cons.cer",
                "module at_cons.\nimport at_prov.\nexport [run/1].\nrun(x: i64): i64 -> return at_prov:val2(x, 90) * 3.\n"
            ),
            _ = w2_res?,
            arts2_res: Result<Vec<compile::Artifact>, String> = await compile:files(
                ["src/at_prov.cer", "src/at_cons.cer"],
                [compile::OptionItem::Binary]
            ),
            arts2 = arts2_res?,
            // Pass in reverse order [at_cons, at_prov] to prove joint overlay staging in atomic_load!
            batch2: Vec<{String, String, Binary}> = vec:from([
                {clone(arts2[1].module_name), "src/at_cons.cer", clone(arts2[1].ccm_bytes)},
                {clone(arts2[0].module_name), "src/at_prov.cer", clone(arts2[0].ccm_bytes)}
            ]),
            al2_res: Result<Vec<String>, String> = await code:atomic_load(batch2),
            _ = al2_res?,
            args2: Vec<Term> = vec:from([term:int(10)]),
            c2_res: Result<Term, String> = code:apply('at_cons', 'run', args2),
            t2 = c2_res?,
            v2 = option:unwrap_or(term:as_int(t2), -1),

            // 3. All-or-nothing rollback: valid new at_prov + corrupted second CCM in batch
            prov3_res: Result<compile::Artifact, String> = await compile:forms(
                "at_prov",
                "module at_prov. export [val2/2]. val2(x: i64, bonus: i64): i64 -> return 999999."
            ),
            prov3 = prov3_res?,
            bad_batch: Vec<{String, String, Binary}> = vec:from([
                {"at_prov", "src/at_prov.cer", prov3.ccm_bytes},
                {"at_cons", "src/at_cons.cer", <<1, 2, 3, 4>>}
            ]),
            al3_res: Result<Vec<String>, String> = await code:atomic_load(bad_batch),
            case al3_res of
                Ok(_) -> return Err("expected atomic_load with corrupt CCM to fail");
                Err(_) -> _ = false
            end,
            // Verify at_prov was NOT partially updated to 999999!
            args3: Vec<Term> = vec:from([term:int(10), term:int(90)]),
            c3_res: Result<Term, String> = code:apply('at_prov', 'val2', args3),
            t3 = c3_res?,
            v3 = option:unwrap_or(term:as_int(t3), -1),
            return Ok({v1, v2, v3}).
    "#;

    let run = evaluate_with_runtime(driver_src, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Record(vec![
            Value::I64(22),
            Value::I64(300),
            Value::I64(100),
        ])))),
        "{:?}",
        run.outcome.error
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reloading_leaf_ccm_in_source_free_prod_automatically_relinks_loaded_dependents_atomically() {
    let dir = std::env::temp_dir().join(format!("cel-ccm-relink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let build_dir = dir.join("build");
    let deploy_cbin = dir.join("deploy/cbin");
    std::fs::create_dir_all(&build_dir).unwrap();
    std::fs::create_dir_all(&deploy_cbin).unwrap();

    std::fs::write(
        build_dir.join("leaf_rate.cer"),
        "module leaf_rate.\nexport [rate/0].\nrate(): i64 -> return 10.\n",
    )
    .unwrap();
    std::fs::write(
        build_dir.join("upper_svc.cer"),
        "module upper_svc.\nimport leaf_rate.\nexport [quote/1].\nquote(x: i64): i64 -> return x * leaf_rate:rate().\n",
    )
    .unwrap();

    let runtime = Runtime {
        code_root: Some(dir.clone()),
        io: Some(cel_nested_vm::std_io::Config {
            root: dir.clone(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let driver_src = r#"
        import std.compile.
        import std.code.
        import std.fs.
        import std.option.
        import std.term.
        import std.vec.

        async main(): Result<{i64, i64, i64}, String> ->
            // 1. Compile initial v1 .ccm files into deploy/cbin, then DELETE all .cer source files!
            arts_res: Result<Vec<compile::Artifact>, String> = await compile:files(
                ["build/leaf_rate.cer", "build/upper_svc.cer"],
                [compile::OptionItem::Outdir("deploy/cbin"), compile::OptionItem::IncludeDir("build")]
            ),
            _ = arts_res?,
            d1_res: Result<bool, String> = await fs:delete("build/leaf_rate.cer"),
            _ = d1_res?,
            d2_res: Result<bool, String> = await fs:delete("build/upper_svc.cer"),
            _ = d2_res?,

            pa_res: Result<bool, String> = await code:add_patha("deploy/cbin"),
            _ = pa_res?,
            lf_res: Result<Vec<String>, String> = await code:atomic_load_files(["leaf_rate", "upper_svc"]),
            _ = lf_res?,

            args1: Vec<Term> = vec:from([term:int(7)]),
            c1_res: Result<Term, String> = code:apply('upper_svc', 'quote', args1),
            t1 = c1_res?,
            v1 = option:unwrap_or(term:as_int(t1), -1),

            // 2. Source-free single-file hotfix: replace ONLY deploy/cbin/leaf_rate.ccm (rate 10 -> 50)
            //    without touching upper_svc.ccm or having any .cer files on disk!
            v2_art_res: Result<compile::Artifact, String> = await compile:forms(
                "leaf_rate",
                "module leaf_rate. export [rate/0]. rate(): i64 -> return 50.",
                [compile::OptionItem::Outdir("deploy/cbin")]
            ),
            _ = v2_art_res?,
            rl_leaf_res: Result<String, String> = await code:load_file("leaf_rate"),
            _ = rl_leaf_res?,

            // upper_svc must automatically see leaf_rate v2 (7 * 50 = 350)!
            args2: Vec<Term> = vec:from([term:int(7)]),
            c2_res: Result<Term, String> = code:apply('upper_svc', 'quote', args2),
            t2 = c2_res?,
            v2 = option:unwrap_or(term:as_int(t2), -1),

            // 3. Incompatible leaf hotfix (removing rate/0 without updating upper_svc) must be
            //    rejected at load time so upper_svc and leaf_rate both remain safely on v2 (350)!
            broken_art_res: Result<compile::Artifact, String> = await compile:forms(
                "leaf_rate",
                "module leaf_rate. export [other/0]. other(): i64 -> return 999."
            ),
            broken_art = broken_art_res?,
            bad_ld_res: Result<String, String> = await code:load_binary(
                "leaf_rate",
                "deploy/cbin/leaf_rate.ccm",
                broken_art.ccm_bytes
            ),
            case bad_ld_res of
                Ok(_) -> return Err("expected incompatible leaf_rate reload to be rejected");
                Err(_) -> _ = false
            end,
            args3: Vec<Term> = vec:from([term:int(7)]),
            c3_res: Result<Term, String> = code:apply('upper_svc', 'quote', args3),
            t3 = c3_res?,
            v3 = option:unwrap_or(term:as_int(t3), -1),
            return Ok({v1, v2, v3}).
    "#;

    let run = evaluate_with_runtime(driver_src, Mode::Program, Options::default(), runtime).unwrap();
    assert_eq!(
        run.outcome.reply,
        Some(Value::Ok(Box::new(Value::Record(vec![
            Value::I64(70),
            Value::I64(350),
            Value::I64(350),
        ])))),
        "{:?}",
        run.outcome.error
    );
    let _ = std::fs::remove_dir_all(&dir);
}
