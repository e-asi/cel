use cel_eval::{Mode, Options, evaluate};
use celc_mir::sum_layout::Value;

fn run(source: &str) {
    let result = evaluate(
        source,
        Mode::Program,
        Options {
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(result.outcome.error, None, "{:?}", result.outcome);
    assert_eq!(
        result.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}
#[test]
fn table_snapshots_versions_batches_and_owner_exit() {
    run(r#"
    actor Cache {
        Create():Result<u64,String> -> return std_table:new(2,64).
        Update(t:u64):Result<bool,String> ->
            assert(std_table:update_counter(t,<<1>>,3)?==3),
            return std_table:put_if_absent(t,<<2>>,<<>>)
        .
    }
    main():Result<bool,String> ->
        a=spawn(Cache),
        t=call(a,Cache::Create())?,
        assert(std_table:init_counter(t,<<1>>,0)?),
        assert(not std_table:init_counter(t,<<1>>,5)?),
        prior=std_table:get_versioned(t,<<1>>)?,
        assert(call(a,Cache::Update(t))?),
        assert(case std_table:get_counter(t,<<1>>)? of Some(3) -> true; _ -> false end),
        case prior of
            Some(row) -> begin
                {version,bytes}=row,
                assert(bytes[7]==0),
                assert(not std_table:compare_exchange(t,<<1>>,version,<<42>>)?),
                assert(not std_table:remove_if_version(t,<<1>>,version)?)
            end;
            None -> begin assert(false) end
        end,
        keys:Vec<Binary>=vec_new(),vec_push(keys,<<1>>),vec_push(keys,<<2>>),vec_push(keys,<<3>>),
        found=std_table:get_many(t,clone(keys))?,
        assert(case clone(found)[0] of Some(b) -> b[7]==3; _ -> false end),
        assert(case clone(found)[1] of Some(b) -> len(b)==0; _ -> false end),
        assert(case found[2] of None -> true; _ -> false end),
        vals:Vec<Binary>=vec_new(),vec_push(vals,<<11>>),vec_push(vals,<<22>>),vec_push(vals,<<33>>),
        assert(std_table:put_many(t,keys,vals)?==2),
        assert(case std_table:close(t) of Err(_) -> true; _ -> false end),
        stop(a,Cache),
        return Ok(case std_table:get(t,<<1>>) of Err(_) -> true; _ -> false end)
    ."#);
}
#[test]
fn nested_term_can_be_shared_between_actors() {
    run(r#"
    actor Reader {
        Check(t:u64, key:Binary):Result<bool,String> ->
            allowed:Vec<atom>=vec_new(),vec_push(allowed,'route'),
            read=std_table:get_term_with_atoms(t,key,allowed)?,
            case read of
                Some(term) -> begin
                    list=std_term:get(term,'route')?,
                    case list of
                        Some(xs) -> begin
                            item=std_term:at(xs,0)?,
                            return Ok(case item of Some(std_term::Term::Bin(b)) -> len(b)==2 andalso b[1]==255; _ -> false end)
                        end;
                        None -> begin return Ok(false) end
                    end
                end;
                None -> begin return Ok(false) end
            end
        .
    }
    main():Result<bool,String> ->
        tab=std_table:new(8,4096)?,
        route_key=std_term:tuple_push(std_term:empty_tuple(),std_term:u8(42))?,
        key=std_table:key(route_key)?,
        xs=std_term:push(std_term:empty_list(),std_term:bin(<<0,255>>))?,
        config=std_term:put(std_term:empty_map(),'route',xs)?,
        assert(std_table:put_term(tab,clone(key),config)?),
        a=spawn(Reader),
        ok=call(a,Reader::Check(tab,key))?,
        stop(a,Reader),
        assert(std_table:close(tab)?),
        return Ok(ok)
    ."#);
}
