//! Exercise the real resident Actor group, including catalog-driven Shared GC.
use cel_eval::resident::{Plan, Session};
use celc_mir::sum_layout::Value;

const ROWS: u64 = 2048;
const ACTORS: &str = r#"
actor Owner {
    Reserve(): Result<u64, String> ->
        table = std::table::new(10000000, 160000000)?,
        std::table::new(10000000, 160000000)?,
        std::table::new(10000000, 160000000)?,
        std::table::new(10000000, 160000000)?,
        return Ok(table).
}
actor Root {
    state { owner: Option<ActorRef<Owner>> = None, table: u64 = 0 }
    Start(): Result<u64, String> ->
        owner = spawn(Owner),
        case call(owner, Owner::Reserve()) of
            Ok(table) -> begin state.owner = Some(owner), state.table = table, return Ok(table) end;
            Err(reason) -> begin stop(owner, Owner), return Err(reason) end
        end.
    Another(): Result<u64, String> -> return std::table::new(1, 1).
    Fill(count: u64): Result<u64, String> ->
        i: u64 = 0,
        while i < count {
            key = <<i / 256, i % 256>>,
            assert(std::table::put_if_absent(state.table, key, <<i % 256, i / 256>>)?),
            i += 1
        },
        return Ok(i).
    Verify(count: u64): Result<u64, String> ->
        i: u64 = 0,
        while i < count {
            case std::table::get(state.table, <<i / 256, i % 256>>)? of
                Some(value) -> begin assert(len(value) == 2), assert(value[0] == i % 256), assert(value[1] == i / 256) end;
                None -> begin return Err("missing row") end
            end,
            i += 1
        },
        return Ok(i).
    StopOwner(): bool ->
        case state.owner of
            Some(owner) -> begin stop(owner, Owner) end;
            None -> begin return false end
        end,
        state.owner = None,
        return true.
    Stale(): Result<Option<Binary>, String> -> return std::table::get(state.table, <<0, 0>>).
    SHARED_HANDLER
}
"#;

fn request(session: &mut Session, input: &str) -> Value {
    let outcome = session
        .request(input)
        .unwrap_or_else(|e| panic!("{input}: {e:?}"))
        .outcome;
    assert_eq!(outcome.error, None, "{input}");
    outcome.reply.expect("expected a business reply")
}

#[test]
fn table_rows_survive_and_owner_exit_releases_domain_quotas() {
    let source = ACTORS.replace("SHARED_HANDLER", "");
    let mut session = Plan::compile(&source, "Root", Default::default())
        .unwrap()
        .start()
        .unwrap();
    let ok_rows = Value::Ok(Box::new(Value::U64(ROWS)));
    let first = request(&mut session, "Start()");
    assert!(matches!(first, Value::Ok(_)));
    assert!(matches!(request(&mut session, "Another()"), Value::Ok(_)));
    assert_eq!(request(&mut session, &format!("Fill({ROWS})")), ok_rows);
    assert_eq!(request(&mut session, &format!("Verify({ROWS})")), ok_rows);
    assert_eq!(request(&mut session, "StopOwner()"), Value::Bool(true));
    assert!(matches!(request(&mut session, "Stale()"), Value::Err(_)));
    let second = request(&mut session, "Start()");
    assert!(matches!(second, Value::Ok(_)));
    assert_ne!(first, second);
    assert!(matches!(request(&mut session, "Another()"), Value::Ok(_)));
}
