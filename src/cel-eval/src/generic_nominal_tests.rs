use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source:&str)->Outcome{let e=evaluate(source,Mode::Program,Options::default()).unwrap_or_else(|e|panic!("{e:?}"));assert_eq!(e.outcome.error,None);e.outcome}
#[test]
fn generic_nominal_records_enums_and_function_inference(){
 let source=r#"
 struct Envelope<T>{value:T,revision:u64}
 enum Reply<T>{Value(Envelope<T>),Missing}
 pack<T>(value:T):Envelope<T> -> return Envelope{value:value,revision:1}.
 unwrap<T>(reply:Reply<T>):Option<T> -> case reply of Reply::Value(item) -> begin return Some(item.value) end; Reply::Missing -> begin return None end end.
 main():String ->
  number:Envelope<u64>=pack(7),assert(number.value==7),
  text:Envelope<String>=Envelope::<String>{value:"kept",revision:2},
  reply:Reply<String>=Reply::Value(text),value:Option<String>=unwrap(reply),
  case value of Some(selected) -> begin return selected end; None -> begin return "missing" end end
 ."#;
 assert_eq!(run(source).reply,Some(V::Text("kept".into())));
}
#[test]
fn generic_nominal_actor_instances_have_distinct_message_and_state_types(){
 let source=r#"
 struct Envelope<T>{value:T}
 actor Store<T>{state{value:Option<T>=None}
  Put(value:T):bool -> state.value=Some(value),return true.
  Get():Option<Envelope<T>> -> case clone(state.value) of Some(value) -> begin return Some(Envelope{value:value}) end; None -> begin return None end end.
 }
 main():Result<String,String> ->
  store:ActorRef<Store<String>>=spawn(Store::<String>),
  saved=request(store,Store::<String>::Put("stored")),
  case receive(saved,Store::<String>::Put,1000)? of Some(done) -> begin assert(done) end; None -> begin return Err("put timeout") end end,
  pending=request(store,Store::<String>::Get()),result=receive(pending,Store::<String>::Get,1000),stop(store,Store::<String>),
  case result? of Some(value) -> begin case value of Some(item) -> begin return Ok(item.value) end; None -> begin return Err("empty") end end end; None -> begin return Err("get timeout") end end
 ."#;
 assert_eq!(run(source).reply,Some(V::Ok(Box::new(V::Text("stored".into())))));
}
#[test]
fn generic_nominal_constraints_arity_unknown_types_moves_and_messages_reject(){
 for source in [
  "struct Bad<T>{value:Unknown}main():u64 -> return 1.",
  "struct Bad<T:Hash>{value:T}main():u64 -> return 1.",
  "struct Only<T:Integer>{value:T}main():u64 -> x:Only<String>=Only{value:\"bad\"},return 1.",
  "struct Box<T>{value:T}main():u64 -> x:Box<u64,bool>=Box{value:1},return 1.",
  "struct Box<T>{value:T}main():u64 -> value:String=\"moved\",x:Box<String>=Box{value:value},return len(value).",
  "actor Box<T>{Put(value:T) -> {}.}main() -> actor=spawn(Box::<String>),request(actor,Box::<u64>::Put(1)).",
  "actor Box<T:Integer>{Get():u64 -> return 1.}main() -> actor=spawn(Box::<String>),stop(actor,Box::<String>).",
  "struct Loop<T>{next:Vec<Loop<T>>}main():u64 -> unused:Option<Loop<String>>=None,return 1.",
  "enum First<T>{Value(T)}enum Second<T>{Value(T)}main():u64 -> x:First<u64>=First::Value(7),case x of Second::Value(value) -> begin return value end end.",
  "struct Box<T>{value:T}unused<T>(x:Shared<Unknown>,y:T):T -> return y. main():u64 -> return 1.",
  "struct Fn<T>{value:T}main():u64 -> return 1.",
  "struct __cel_local_ref_Secret<T>{value:T}main():u64 -> return 1.",
 ]{assert!(evaluate(source,Mode::Program,Options::default()).is_err(),"accepted {source}");}
}
#[test]
fn generic_nominal_actor_private_state_roundtrips_and_stops_cleanly(){
 let source=r#"
 struct Envelope<T>{value:T}
 actor Holder<T>{state{item:Option<Envelope<T>>=None}
  Put(value:T):Result<bool,String> -> state.item=Some(Envelope{value:value}),return Ok(true).
  Read():Result<T,String> -> case clone(state.item) of Some(item) -> begin return Ok(item.value) end; None -> begin return Err("empty") end end.
 }
 actor Root{state{holder:Option<ActorRef<Holder<String>>>=None}
  Init():Result<bool,String> -> holder=spawn(Holder::<String>),pending=request(holder,Holder::<String>::Put("retained")),
   case receive(pending,Holder::<String>::Put,1000)? of Some(result) -> begin result?,state.holder=Some(holder),return Ok(true) end; None -> begin return Err("put timeout") end end
  .
  Read():Result<String,String> -> case state.holder of Some(holder) -> begin pending=request(holder,Holder::<String>::Read()),case receive(pending,Holder::<String>::Read,1000)? of Some(result) -> begin return result end; None -> begin return Err("timeout") end end end; None -> begin return Err("missing") end end.
  Clear() -> case state.holder of Some(holder) -> begin stop(holder,Holder::<String>),state.holder=None end; None -> begin end end.
 }"#;
 let mut session=resident::Plan::compile(source,"Root",Default::default()).unwrap_or_else(|e|panic!("{e:?}")).start().unwrap();
 let init=session.request("Init()").unwrap();assert_eq!(init.outcome.error,None);assert_eq!(init.outcome.reply,Some(V::Ok(Box::new(V::Bool(true)))));
 let value=session.request("Read()").unwrap();assert_eq!(value.outcome.reply,Some(V::Ok(Box::new(V::Text("retained".into())))));
 assert_eq!(session.request("Clear()").unwrap().outcome.error,None);
}
#[test]
fn generic_nominal_enum_explicit_nullary_and_nested_containers(){
 let source=r#"
 struct Pair<A,B>{first:A,second:B}
 enum Choice<T>{Value(T),Empty}
 build<T>(value:T):Choice<Pair<T,Vec<T>>> -> values:Vec<T>=vec_new(),vec_push(values,clone(value)),return Choice::Value(Pair{first:value,second:values}).
 main():Result<String,String> ->
  empty:Choice<String>=Choice::<String>::Empty,
  case empty of Choice::Empty -> begin end; Choice::Value(text) -> begin return Err(text) end end,
  value:Choice<Pair<String,Vec<String>>>=build("nested"),
  case value of Choice::Value(pair) -> begin assert(len(pair.second)==1),return Ok(pair.first) end; Choice::Empty -> begin return Err("empty") end end
 ."#;
 assert_eq!(run(source).reply,Some(V::Ok(Box::new(V::Text("nested".into())))));
}
#[test]
fn generic_nominal_shell_retains_values_closures_and_rejects_live_schema_changes(){
 let mut s=shell::Session::new(shell::Config::default()).unwrap();
 let submit=|s:&mut shell::Session,source:&str|{let r=s.submit(source).unwrap_or_else(|e|panic!("{source}: {e:?}"));assert_eq!(r.outcome.error,None);r};
 submit(&mut s,"struct Envelope<T>{value:T}read<T>(item:Envelope<T>):T -> std::time::sleep_ms(0),return item.value.");
 submit(&mut s,"item:Envelope<String>=Envelope{value:\"saved\"}");
 submit(&mut s,"callback=fn[item:Envelope<String>=clone(item)]():String -> return read(item) end");
 assert_eq!(submit(&mut s,"callback()").outcome.reply,Some(V::Text("saved".into())));
 assert!(s.drop_binding("item"));assert_eq!(submit(&mut s,"callback()").outcome.reply,Some(V::Text("saved".into())));
 assert!(s.submit("struct Envelope<T>{value:T,revision:u64}").is_err());
 assert_eq!(submit(&mut s,"callback()").outcome.reply,Some(V::Text("saved".into())));
 assert!(s.drop_binding("callback"));submit(&mut s,"struct Envelope<T>{value:T,revision:u64}");
}
#[test]
fn generic_nominal_callable_fields_capture_value_and_suspend(){
 let source=r#"
 struct Task<T>{run:Fn<Result<T,String>>}
 task<T>(value:T):Result<Task<T>,String> ->
  return Ok(Task{run:fn[value:T]():Result<T,String> -> std::time::sleep_ms(0),return Ok(value) end})
 .
 main():Result<String,String> -> saved:Task<String>=task("job")?,callback=saved.run,return callback().
 "#;
 assert_eq!(run(source).reply,Some(V::Ok(Box::new(V::Text("job".into())))));
}
#[test]
fn generic_nominal_resident_entry_instantiates_without_a_wrapper(){
 let source="actor Counter<T:Integer>{state{value:Option<T>=None}Put(value:T):bool -> state.value=Some(value),return true. Get():Option<T> -> return state.value.}";
 let mut session=resident::Plan::compile(source,"Counter<u64>",Default::default()).unwrap_or_else(|e|panic!("{e:?}")).start().unwrap();
 assert_eq!(session.actor_name(),"Counter<u64>");
 assert_eq!(session.request("Put(9)").unwrap().outcome.error,None);
 assert_eq!(session.request("Get()").unwrap().outcome.reply,Some(V::Some(Box::new(V::U64(9)))));
 for bad in ["Counter<String>","Counter","Counter<u64,bool>","Counter<u64>; fn injected(){}"]{assert!(resident::Plan::compile(source,bad,Default::default()).is_err(),"{bad}");}
}
#[test]
fn generic_nominal_unused_template_preserves_unrelated_capability_inference(){
 let source=r#"struct Box<T>{value:T}actor Probe{Ping():u64 -> return 1.}
 main():Result<bool,String> -> probe=spawn(Probe),watching=monitor(probe,Probe),stop(probe,Probe),down(watching,Probe),return Ok(true)."#;
 assert_eq!(run(source).reply,Some(V::Ok(Box::new(V::Bool(true)))));
}
#[test]
fn generic_nominal_actor_created_only_inside_generic_factory_and_called_from_generic_helper(){
 let source=r#"
 struct Envelope<T>{value:T}
 enum Reply<T>{Value(Envelope<T>),Missing}
 actor Cache<T>{state{value:Option<T>=None}
  Put(value:T):bool -> state.value=Some(value),return true.
  Get():Reply<T> -> case clone(state.value) of Some(value) -> begin return Reply::Value(Envelope{value:value}) end; None -> begin return Reply::Missing end end.
 }
 start<T>(initial:T):Result<ActorRef<Cache<T>>,String> -> cache=spawn(Cache::<T>),
  pending=request(cache,Cache::<T>::Put(initial)),case receive(pending,Cache::<T>::Put,1000)? of Some(done) -> begin assert(done) end; None -> begin return Err("timeout") end end, return Ok(cache)
 .
 read<T>(cache:ActorRef<Cache<T>>):Result<Reply<T>,String> -> pending=request(cache,Cache::<T>::Get()),case receive(pending,Cache::<T>::Get,1000)? of Some(value) -> begin return Ok(value) end; None -> begin return Err("timeout") end end.
 close<T>(cache:ActorRef<Cache<T>>) -> stop(cache,Cache::<T>).
 main():Result<String,String> ->
  text=start("factory")?,count:ActorRef<Cache<u64>>=start(7)?,
  number:Reply<u64>=read(count)?,case number of Reply::Value(item) -> begin assert(item.value==7) end; Reply::Missing -> begin return Err("missing number") end end,
  value:Reply<String>=read(text)?,close(text),close(count),
  case value of Reply::Value(item) -> begin return Ok(item.value) end; Reply::Missing -> begin return Err("missing text") end end
 ."#;
 assert_eq!(run(source).reply,Some(V::Ok(Box::new(V::Text("factory".into())))));
}
