use super::*;
use celc_mir::sum_layout::Value;
fn run(source:&str)->Outcome{evaluate(source,Mode::Program,Options::default()).unwrap().outcome}
#[test]
fn linked_actors_with_the_same_handler_keep_their_own_await_locations() {
    let source = r#"module main;
actor Alpha {
    async Hold(ms: u64) ->
        await std::time::sleep_ms(ms).
}
actor Beta {
    async Hold(ms: u64) ->
            await std::time::sleep_ms(ms).
}
actor Generic<T> {
    async Hold(ms: u64) ->
      await std::time::sleep_ms(ms).
}
main(): i64 -> 0."#;
    let modules = std::collections::BTreeMap::from([("main".to_string(), source.to_string())]);
    let linked = celc_project::load_in_memory_dynamic(&modules, "main").unwrap();
    let name = |actor| celc_project::resident_actor_symbol(&format!("main::{actor}"), &["main".into()]).unwrap();
    let (linked, instance) = celc_mir::monomorphize::nominal::actor_entry(&linked, &format!("{}<u64>", name("Generic"))).unwrap();
    let local = celc_actor::local_actor::prepare(&linked).unwrap();
    for (actor, line) in [(name("Alpha"), 4), (name("Beta"), 8), (instance, 12)] {
        let expected_col = source.lines().nth(line as usize - 1).unwrap().find("sleep_ms").unwrap() as u32 + 1;
        let (_, handlers) = celc_actor::async_actor::lower_programs(local.program(), &actor, 1, &[]).unwrap();
        let wait = handlers[&1].entry().segments().iter().find(|segment| {
            matches!(&segment.exit, celc_async_mir::owned::SegmentExit::Await {callee, ..} if callee == "std::time::sleep_ms")
        }).expect("timer await segment");
        assert_eq!(wait.function.file.as_deref(), Some("main.cer"));
        let actual_loc = wait.await_loc.expect("await_loc present");
        assert_eq!((actual_loc.line, actual_loc.column), (line, expected_col));
        assert!(actual_loc.end > actual_loc.start, "expected non-empty byte span: {actual_loc:?}");
        let expected = actual_loc;
        let (_, managed) = celc_actor::async_actor::lower_managed_programs(local.program(), &actor, 1).unwrap();
        let mut inline = Vec::new();
        for segment in managed[&1].entry().segments() {
            for (block, body) in segment.function.blocks.iter().enumerate() {
                for (op, operation) in body.operations.iter().enumerate() {
                    use celc_mir::nested::Op::{Call, CallUnit};
                    if matches!(operation, Call{name,..}|CallUnit{name,..} if celc_async_mir::owned::inline_packet4_callee(name) == Some("std::time::sleep_ms")) {
                        inline.push((segment.function.file.as_deref(), segment.function.location(block, op)));
                    }
                }
            }
        }
        assert_eq!(inline, [(Some("main.cer"), Some(expected))]);
    }
}
#[test]
fn case_expressions_only_run_the_selected_branch_and_keep_evaluation_order(){
 let result=run(r#"
  probe(label:String,n:i64)->i64 { print(label); std::time::sleep_ms(0); n }
  main()->i64 {
   x=probe("a",1)+case probe("b",21) of
    21 -> case true of true -> probe("c",41); false -> probe("d",0) end;
    _ -> probe("e",0)
   end;
   x
  }
 "#);
 assert_eq!(result.error,None);
 assert_eq!(result.reply,Some(Value::I64(42)));
 assert_eq!(result.output,b"abc");
}

#[test]
fn shell_displays_case_results_and_saves_inferred_bindings(){
 let mut session=shell::Session::new(shell::Config::default()).unwrap();
 session.submit("input:Option<i64>=Some(21);").unwrap();
 let expression="case input of Some(n) -> begin doubled=n*2; doubled end; None -> 0 end";
 let output=session.submit(expression).unwrap().outcome;
 assert_eq!(output.error,None);
 assert_eq!(output.reply,Some(Value::I64(42)));
 session.submit(&format!("x={expression};")).unwrap();
 assert!(session.submit("invalid=case true of true->1; false->\"no\" end;").is_err());
 assert!(session.submit("case true of true->42 end").is_err());
 assert_eq!(session.submit("x").unwrap().outcome.reply,Some(Value::I64(42)));
}
#[test]
fn if_expressions_choose_and_return_one_branch_in_programs_and_shell(){
 let result=run(r#"
  flag()->bool { print("flag"); std::time::sleep_ms(0); false }
  main()->i64 {
   x = if flag() -> print("wrong"), 0; 1 < 2 -> 40; _ -> 1 end;
   x + (if _ -> 2 end)
  }
 "#);
 assert_eq!(result.error,None);
 assert_eq!(result.reply,Some(Value::I64(42)));
 assert_eq!(result.output,b"flag");
 let mut session=shell::Session::new(shell::Config::default()).unwrap();
 session.submit("flag=true;").unwrap();
 let expression="if flag -> 42; _ -> 0 end";
 assert_eq!(session.submit(expression).unwrap().outcome.reply,Some(Value::I64(42)));
 session.submit(&format!("x={expression};")).unwrap();
 assert!(session.submit("invalid=if flag -> 1 end;").is_err());
 assert!(session.submit("invalid=if flag -> 1; _ -> \"no\" end;").is_err());
 assert!(session.submit("if _ -> 1; flag -> 0 end").is_err());
 assert!(session.submit("if flag { 1 } else { 0 }").is_err());
 assert_eq!(session.submit("x").unwrap().outcome.reply,Some(Value::I64(42)));
}
#[test]
fn suspending_expression_result_option_propagation_stops_later_effects(){
 let result=run(r#"fn load(ok:bool,label:String)->Result<String,String>{print(label);std::time::sleep_ms(0);if ok -> begin return Ok("data"); end end return Err("missing");}
 fn main()->Result<String,String>{first:String=load(true,"a")?;second:String=load(false,"b")?;load(true,"c");return Ok(str_concat(first,second));}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Err(Box::new(Value::Text("missing".into())))));assert_eq!(result.output,b"ab");
 let result=run(r#"fn maybe(ok:bool)->Option<u64>{std::time::sleep_ms(0);if ok -> begin return Some(7); end end return None;}
 fn main()->Option<u64>{first:u64=maybe(true)?;next:u64=maybe(false)?;print("unreachable");return Some(first+next);}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::None));assert_eq!(result.output,b"");
}
#[test]
fn suspending_expression_question_before_later_wait_and_receive_twice(){
 let result=run(r#"fn decode()->Result<String,String>{return Err("early");}fn later()->u64{print("late");std::time::sleep_ms(0);return 1;}
 fn main()->Result<u64,String>{text:String=decode()?;return Ok(later());}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Err(Box::new(Value::Text("early".into())))));assert!(result.output.is_empty());
 let result=run(r#"actor Worker{on Read()->Result<String,String>{std::time::sleep_ms(0);return Ok("payload");}}
 fn main()->Result<Option<String>,String>{worker=spawn(Worker);pending=request(worker,Worker::Read());response:Option<Result<String,String>>=receive(pending,Worker::Read,1000)?;
 stop(worker,Worker);case response of Some(value) -> begin return Ok(Some(value?)); end; None -> begin return Ok(None); end end}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Ok(Box::new(Value::Some(Box::new(Value::Text("payload".into())))))));
}
#[test]
fn suspending_expression_aggregates_fields_indices_and_slices_keep_order(){
 let result=run(r#"struct Packet{label:Option<String>,values:Vec<u64>}
 fn number(label:String,n:u64)->u64{print(label);std::time::sleep_ms(0);return n;}
 fn text(label:String)->String{print(label);std::time::sleep_ms(0);return "text";}
 fn packet()->Packet{std::time::sleep_ms(0);n:u64=9;return Packet{label:Some("x"),values:vec_from([n])};}
 fn main()->u64{record:Packet=Packet{label:Some(text("a")),values:vec_from([number("b",1),number("c",2)])};
 array:[u64;2]=[number("d",3),number("e",4)];value:u64=packet().values[number("f",0)];size:u64=len(array[number("g",0)..number("h",2)]);
 fields:Map<String,Json>=#{text("i")=>std::json::unsigned(number("j",5))};bytes:Binary=<<number("k",65),number("l",66)>>;
 return value+size+len(fields)+len(bytes)+len(record.values);}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::U64(16)));assert_eq!(result.output,b"abcdefghijkl");
}
#[test]
fn suspending_expression_actor_early_return_keeps_reply_family_and_candidate_state(){
 let source=r#"fn load(ok:bool)->Result<String,String>{std::time::sleep_ms(0);if ok -> begin return Ok("saved"); end end return Err("missing");}
 actor Store{state{attempts:u64=0 last:String=""}
 on Put(ok:bool)->Result<u64,String>{state.attempts+=1;text:String=load(ok)?;state.last=text;return Ok(state.attempts);}
 on Count()->u64{return state.attempts;}}
 fn main()->Result<u64,String>{store=spawn(Store);pending=request(store,Store::Put(false));response=receive(pending,Store::Put,1000)?;case response of Some(value) -> begin case value of Ok(n) -> begin assert(false); end; Err(error) -> begin assert(str_eq(error,"missing")); end end end; None -> begin assert(false); end end
 count=request(store,Store::Count());case receive(count,Store::Count,1000)? of Some(n) -> begin stop(store,Store);return Ok(n); end; None -> begin return Err("timeout"); end end}"#;
 let result=run(source);assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Ok(Box::new(Value::U64(1)))));
}
#[test]
fn suspending_expression_nested_places_validate_before_rhs_and_write_original_root(){
 let result=run(r#"struct Boxed{values:Vec<u64>,count:u64}
 fn number(label:String,n:u64)->u64{print(label);std::time::sleep_ms(0);return n;}
 fn checked(label:String,n:u64)->Result<u64,String>{return Ok(number(label,n));}
 fn main()->Result<u64,String>{zero:u64=0;record:Boxed=Boxed{values:vec_from([zero]),count:1};
 record.values[number("a",0)]+=checked("b",2)?;vec_push(record.values,checked("c",3)?);record.count=checked("d",4)?;
 return Ok(record.values[0]+record.values[1]+record.count);}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Ok(Box::new(Value::U64(9)))));assert_eq!(result.output,b"abcd");
 let result=run(r#"fn index()->u64{return 99;}fn rhs()->u64{print("rhs");std::time::sleep_ms(0);return 7;}fn main()->u64{n:u64=0;values:Vec<u64>=vec_from([n]);values[index()]=rhs();return 1;}"#);
 assert!(result.error.is_some());assert!(result.output.is_empty());
 let invalid=r#"fn next()->u64{std::time::sleep_ms(0);return 0;}fn main()->Option<u64>{n:u64=0;values:Vec<u64>=vec_from([n]);values[next()]=vec_pop(values)?;return Some(0);}"#;
 assert!(evaluate(invalid,Mode::Program,Options::default()).is_err());
}
#[test]
fn suspending_expression_try_conditions_short_circuit_and_continue_recheck(){
 let result=run(r#"fn flag(label:String,value:bool)->Result<bool,String>{print(label);std::time::sleep_ms(0);return Ok(value);}
 fn bound(n:u64)->Result<bool,String>{std::time::sleep_ms(0);return Ok(n<3);}
 fn main()->Result<u64,String>{n:u64=0;ok:bool=flag("a",false)?andalso flag("b",true)?;if not ok orelse flag("c",true)? -> begin n+=1; end end
 while bound(n)?{n+=1,if n==2 -> begin continue; end end }return Ok(n);}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Ok(Box::new(Value::U64(3)))));assert_eq!(result.output,b"a");
}
#[test]
fn suspending_expression_custom_errors_and_original_ownership_checks_remain(){
 let different=run(r#"fn main()->Option<String>{items:Vec<Json>=vec_new();vec_push(items,std::json::unsigned(7));value:Json=vec_pop(items)?;std::time::sleep_ms(0);return Some(std::json::stringify(value));}"#);
 assert_eq!(different.error,None);assert_eq!(different.reply,Some(Value::Some(Box::new(Value::Text("7".into())))));
 let result=run(r#"enum Failure{Missing(String)}fn load()->Result<u64,Failure>{std::time::sleep_ms(0);return Err(Failure::Missing("missing"));}
 fn main()->Result<u64,Failure>{return Ok(load()?+1);}"#);
 assert_eq!(result.error,None);assert_eq!(result.reply,Some(Value::Err(Box::new(Value::Variant{tag:0,payload:Some(Box::new(Value::Text("missing".into())))}))));
 for source in [
  r#"fn consume(text:String)->Result<u64,String>{std::time::sleep_ms(0);return Ok(len(text));}fn main()->Result<u64,String>{text:String="moved";size:u64=consume(text)?;return Ok(len(text)+size);}"#,
  r#"fn wrong()->Result<u64,bool>{std::time::sleep_ms(0);return Err(false);}fn main()->Result<u64,String>{return Ok(wrong()?);}"#,
  r#"fn maybe()->Option<u64>{std::time::sleep_ms(0);return None;}fn main()->Result<u64,String>{return Ok(maybe()?);}"#,
 ]{assert!(evaluate(source,Mode::Program,Options::default()).is_err());}
}
