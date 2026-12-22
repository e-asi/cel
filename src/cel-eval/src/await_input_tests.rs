use super::*;
use celc_mir::sum_layout::Value;

#[test]
fn async_match_generic_functions_run_in_shell_and_actor(){
 let helper="async fn echo<T>(value:T)->T{await std::time::sleep_ms(0);return value;}";
 let mut shell=shell::Session::new(shell::Config::default()).unwrap();shell.submit(helper).unwrap();
 let execution=shell.submit("total:i64=0;choice:Option<i64>=Some(7);case await echo(choice) of Some(value) -> begin total=await echo(value); end; None -> begin total=-1; end end total").unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(7)));
 assert_eq!(shell.bindings().into_iter().map(|(name,_)|name.to_owned()).collect::<Vec<_>>(),vec!["total","choice"]);
 let empty=shell.submit("absent:Option<i64>=None;case await echo(absent) of Some(item) -> begin total=-1; end; None -> begin total=await echo(9); end end total").unwrap();
 assert_eq!(empty.outcome.error,None);assert_eq!(empty.outcome.reply,Some(Value::I64(9)));
 let source=format!("{helper} actor Counter{{state{{total:i64=0}} async on Add(value:i64)->i64{{choice:Option<i64>=Some(value);case await echo(choice) of Some(item) -> begin state.total+=await echo(item);return state.total; end; None -> begin return -1; end end}}}}");
 let mut actor=resident::Plan::compile(&source,"Counter",resident::Config::default()).unwrap().start().unwrap();
 for expected in [5,10]{let execution=actor.request_values(1,vec![Value::I64(5)],std::time::Instant::now()+std::time::Duration::from_secs(5)).unwrap();assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(expected)));}
}
#[test]
fn async_expression_arithmetic_and_arguments_run_in_shell_and_actor(){
 let helper="fn add(a:i64,b:i64)->i64{return a+b;} async fn number(value:i64)->i64{await std::time::sleep_ms(0);return value;}";
 let mut shell=shell::Session::new(shell::Config::default()).unwrap();
 shell.submit(helper).unwrap();
 let execution=shell.submit("total=add(await number(2),await number(3))*2;total+=await number(await number(1));total").unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(11)));
 assert_eq!(shell.bindings().into_iter().map(|(name,_)|name.to_owned()).collect::<Vec<_>>(),vec!["total"]);
 let source=format!("{helper} actor Counter{{state{{total:i64=0}} async on Add()->i64{{state.total+=add(await number(2),await number(3));return state.total+await number(1);}}}}");
 let mut actor=resident::Plan::compile(&source,"Counter",resident::Config::default()).unwrap().start().unwrap();
 for expected in [6,11]{let execution=actor.request_values(1,vec![],std::time::Instant::now()+std::time::Duration::from_secs(5)).unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(expected)));}
}
#[test]
fn async_composition_runs_in_shell_and_actor_reply_expressions(){
 let mut shell=shell::Session::new(shell::Config::default()).unwrap();
 shell.submit("async fn flag(label:String,value:bool)->bool{print(label);await std::time::sleep_ms(0);return value;}").unwrap();
 let execution=shell.submit("accepted=await flag(\"a\",true) andalso not await flag(\"b\",false);accepted orelse await flag(\"skip\",false)").unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::Bool(true)));assert_eq!(execution.outcome.output,b"ab");
 assert_eq!(shell.bindings().into_iter().map(|(name,_)|name.to_owned()).collect::<Vec<_>>(),vec!["accepted"]);
 let source=r#"async fn flag(label:String,value:bool)->bool{print(label);await std::time::sleep_ms(0);return value;}
 actor Gate{state{count:i64=0} async on Check()->bool{
  if await flag("a",true) andalso not await flag("b",false) -> begin state.count+=1; end end
  return state.count==1 orelse await flag("skip",false);
 }}"#;
 let mut actor=resident::Plan::compile(source,"Gate",resident::Config::default()).unwrap().start().unwrap();
 for(expected,output)in [(true,b"ab".as_slice()),(false,b"abskip".as_slice())]{
  let execution=actor.request_values(1,vec![],std::time::Instant::now()+std::time::Duration::from_secs(5)).unwrap();
  assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::Bool(expected)));assert_eq!(execution.outcome.output,output);
 }
}

#[test]
fn shell_keeps_awaited_inputs_private_and_commits_only_successful_submissions(){
 let mut shell=shell::Session::new(shell::Config::default()).unwrap();
 for source in ["count:i64=0;","total:i64=0;",
  "async fn ready(value:i64)->bool{print_i64(value);await std::time::sleep_ms(0);return value<3;}",
  "async fn values()->Vec<i64>{print(\"load\");await std::time::sleep_ms(0);return vec_from([1,2,3]);}"]{
  assert!(shell.submit(source).unwrap().outcome.error.is_none());
 }
 let execution=shell.submit("while await ready(count){count+=1,if count==2 -> begin continue; end end, total+=count}if await ready(0) -> begin total+=10; end end for item in await values(){total+=item}total").unwrap();
 assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(20)));assert_eq!(execution.outcome.output,b"01230load");
 assert_eq!(shell.bindings().into_iter().map(|(name,_)|name.to_owned()).collect::<Vec<_>>(),vec!["count","total"]);
 shell.submit("async fn fail(value:i64)->bool{print(\"fail\");return value/(value-value)==0;}").unwrap();
 let rejected=shell.submit("total=99;if await fail(total) -> begin total=0; end end total").unwrap();assert!(rejected.outcome.error.is_some());
 assert_eq!(shell.submit("total").unwrap().outcome.reply,Some(Value::I64(20)));
}

#[test]
fn resident_actor_accepts_awaited_conditions_and_iterables_across_calls(){
 let source=r#"
 async fn ready(value:i64)->bool{await std::time::sleep_ms(0);return value<3;}
 async fn values()->Vec<i64>{await std::time::sleep_ms(0);return vec_from([1,2,3]);}
 actor Counter{
  state{total:i64=0}
  on Run()->i64{
   count=0;
   while await ready(count){count+=1,if count==2 -> begin continue; end end, state.total+=count}
   if await ready(0) -> begin state.total+=10; end end
   for value in await values(){state.total+=value}
   return state.total;
  }
 }"#;
 let mut session=resident::Plan::compile(source,"Counter",resident::Config::default()).unwrap().start().unwrap();
 for expected in [20,40]{
  let execution=session.request_values(1,vec![],std::time::Instant::now()+std::time::Duration::from_secs(5)).unwrap();
  assert_eq!(execution.outcome.error,None);assert_eq!(execution.outcome.reply,Some(Value::I64(expected)));
 }
}
