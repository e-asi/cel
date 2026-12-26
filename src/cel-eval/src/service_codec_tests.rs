use super::*;
use celc_mir::sum_layout::Value;
fn actor_project_files(files:&[(&str,&str)])->std::path::PathBuf{
 static NEXT:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
 let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
 let serial=NEXT.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
 let root=std::env::temp_dir().join(format!("cel-actor-project-{}-{stamp}-{serial}",std::process::id()));
 std::fs::create_dir_all(&root).unwrap();
 for (module,source) in files{
  let path=root.join(module.replace('.',"/")).with_extension("cer");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();std::fs::write(path,source).unwrap();
 }
 root
}
#[test]
fn actor_project_same_named_actors_keep_distinct_refs_state_and_handlers(){
 let root=actor_project_files(&[
  ("left",r#"module left.actor Store{state{value:Option<Json>=None}Put(value:Json) -> state.value=Some(value). Get():Json -> case clone(state.value) of Some(value) -> begin return value end; None -> begin return std::json::null() end end.}"#),
  ("right",r#"module right.actor Store{Get():u64 -> return 9.}"#),
  ("app",r#"module app.import left.import right.
  async save(store:ActorRef<left::Store>,value:Json):Json -> await call(store,left::Store::Put(value)),return await call(store,left::Store::Get()).
  async main():String -> a:ActorRef<left::Store>=await spawn(left::Store),b:ActorRef<right::Store>=await spawn(right::Store),
  assert(await call(b,right::Store::Get())==9),Store:String="module-owned",result:Json=await save(a,std::json::string(Store)),
  await stop(a,left::Store),await stop(b,right::Store),return std::json::stringify(result)."#),
 ]);
 let execution=evaluate_project(&root,"app",Options::default()).unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::Text("\"module-owned\"".into())));
 // Import ambiguity and reference mismatch must fail before any Actor runs.
 let source=std::fs::read_to_string(root.join("app.cer")).unwrap();
 std::fs::write(root.join("app.cer"),source.replace("spawn(left::Store)","spawn(Store)")).unwrap();
 assert!(evaluate_project(&root,"app",Options::default()).err().unwrap().iter().any(|d|d.message.contains("ambiguous imported type")));
 std::fs::write(root.join("app.cer"),source.replace("call(b,right::Store::Get())","call(a,right::Store::Get())")).unwrap();
 assert!(evaluate_project(&root,"app",Options::default()).is_err());
 std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn actor_project_rejects_transitive_access_unknown_handlers_and_native_actor_abi(){
 let root=actor_project_files(&[
  ("domain", "module domain.actor Store{Get():u64 -> return 1.}"),
  ("facade", "module facade.import domain.value():u64 -> return 2."),
  ("app", "module app.import facade.async main() -> a:ActorRef<domain::Store>=await spawn(domain::Store)."),
 ]);
 // A qualified reference discovers domain directly. Its unqualified names are
 // still private to facade unless app imports domain itself.
 assert!(evaluate_project(&root,"app",Options::default()).unwrap().outcome.error.is_none());
 std::fs::write(root.join("app.cer"),"module app.import facade.async main() -> a=await spawn(Store).").unwrap();
 let errors=evaluate_project(&root,"app",Options::default()).err().expect("unqualified transitive Actor");
 assert!(errors.iter().any(|d|d.message.contains("unresolved type Store")),"{errors:?}");
 std::fs::write(root.join("app.cer"),"module app.import domain.async main() -> a=await spawn(domain::Store),await call(a,domain::Store::Missing()).").unwrap();
 assert!(evaluate_project(&root,"app",Options::default()).err().unwrap().iter().any(|d|d.message.contains("unknown enum variant or Actor Handler")));
 std::fs::write(root.join("app.cer"),"module app.import domain.main():u64 -> return 0.").unwrap();
 assert!(celc_project::load(&root,"app").unwrap_err().0.contains("static native project does not support Actor"));
 std::fs::create_dir_all(root.join("std")).unwrap();
 std::fs::write(root.join("std/json.cer"),"module std.json.parse(text:String):u64 -> return 1.").unwrap();
 // The bundled module takes precedence over a project file at the same path.
 std::fs::write(root.join("app.cer"),r#"module app.import std.json.main():Result<Json,String> -> return parse("42")."#).unwrap();
 let execution=evaluate_project(&root,"app",Options::default()).unwrap();
 assert_eq!(execution.outcome.reply,Some(Value::Ok(Box::new(Value::Record(vec![Value::Text("42".into())])))));
 std::fs::write(root.join("std/net.cer"),"module std.net.tcp_listen():u64 -> return 1.").unwrap();
 std::fs::write(root.join("app.cer"),"module app.import std.net.main():u64 -> return 0.").unwrap();
 assert!(evaluate_project(&root,"app",Options::default()).err().unwrap().iter().any(|d|d.message.contains("shadows a standard-library function")));
 std::fs::remove_dir_all(root).unwrap();
}
#[test]
fn service_codec_json_and_text_work_in_sync_shell_and_across_actor_awaits(){
 let code=r#"main():String -> fields:Map<String,Json>=map_new(),map_put(fields,"text",std::json::string("你好")),map_put(fields,"count",std::json::unsigned(7)),value:Json=std::json::object(fields),text:String=std::json::stringify(value),copy:Binary=std::text::encode_utf8(text),case std::text::decode_utf8(copy) of Ok(decoded) -> begin return decoded end; Err(error) -> begin return error end end."#;
 let result=evaluate(code,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::Text("{\"count\":7,\"text\":\"你好\"}".into())));
 let mut shell=shell::Session::new(Default::default()).unwrap();let value=shell.submit("std::json::as_u64(std::json::unsigned(9))").unwrap();assert_eq!(value.outcome.reply,Some(Value::Some(Box::new(Value::U64(9)))));
 let source=r#"async keep<T>(value:T):T -> await std::time::sleep_ms(0),return value.
 actor Store{state{value:Option<Json>=None}Save(value:Json) -> state.value=Some(value). Load():Json -> case clone(state.value) of Some(value) -> begin return value end; None -> begin return std::json::null() end end.}
 async main():String -> store:ActorRef<Store>=await spawn(Store),value:Json=await keep(std::json::string("retained")),await call(store,Store::Save(value)),loaded:Json=await call(store,Store::Load()),return std::json::stringify(loaded)."#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::Text("\"retained\"".into())));
}
#[test]
fn service_codec_reserved_json_representation_and_forged_calls_are_rejected(){
 for source in ["main():Json -> return Json{__encoded_json:\"{}\"}.","main():String -> value:Json=std::json::null(),return value.__encoded_json.","main():Json -> value:Json=std::json::null(),value.__encoded_json=\"false\",return value."]{assert!(evaluate(source,Mode::Program,Options::default()).is_err(),"{source}");}
 let ast=celc_parser::parse("main():Json -> return std::json::null().").unwrap();let mut functions=celc_mir::nested::lower(&ast).unwrap();
 let operation=functions[0].blocks[0].operations.iter().find_map(|operation|match operation{celc_mir::nested::Op::Call{dest,..}=>Some(*dest),_=>None}).unwrap();functions[0].kinds[operation.0]=celc_mir::sum_layout::ValueShape::U64;
 assert!(cel_nested_vm::eval::Program::new(functions).is_err());
}
#[test]
fn service_codec_dns_requires_io_and_returns_bounded_numeric_endpoints(){
 let source=r#"async main():Result<Vec<String>,String> -> return await std::net::resolve("localhost",4051)."#;
 assert!(evaluate(source,Mode::Program,Options::default()).is_err());
 let runtime=Runtime{io:Some(cel_nested_vm::std_io::Config::default()),..Default::default()};
 let result=evaluate_with_runtime(source,Mode::Program,Options::default(),runtime).unwrap();assert_eq!(result.outcome.error,None);
 let Some(Value::Ok(value))=result.outcome.reply else{panic!("DNS failed")};let Value::Vector{elements,..}=*value else{panic!("endpoint Vec expected")};assert!(!elements.is_empty()&&elements.len()<=16);
 let mut addresses=std::collections::HashSet::new();for value in elements{let Value::Text(address)=value else{panic!("address String")};let address=address.parse::<std::net::SocketAddr>().unwrap();assert_eq!(address.port(),4051);assert!(address.ip().is_loopback());assert!(addresses.insert(address));}
}
