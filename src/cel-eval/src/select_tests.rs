use super::*;
use celc_mir::sum_layout::Value;
#[test]
fn shell_select_races_tasks_across_independent_submissions(){
 use crate::shell::{Config,Session};
 let mut shell=Session::new(Config::default()).unwrap();
 shell.submit("fn first(n:u64)->u64{print(\"first\");return n;}").unwrap();
 shell.submit("fn later()->u64{std::time::sleep_ms(1000);print(\"late\");return 0;}").unwrap();
 shell.submit("n:u64=42;").unwrap();
 let result=shell.submit("select(first(n),later())").unwrap();
 assert_eq!(result.outcome.error,None);
 assert_eq!(result.outcome.reply,Some(Value::U64(42)));
 assert_eq!(result.outcome.output,b"first");
 shell.submit("fn text()->String{return \"ready\";}fn late_text()->String{std::time::sleep_ms(1000);return \"late\";}").unwrap();
 let result=shell.submit("select(text(),late_text())").unwrap();
 assert_eq!(result.outcome.error,None);
 assert_eq!(result.outcome.reply,Some(Value::Text("ready".into())));
 assert_eq!(shell.submit("n").unwrap().outcome.reply,Some(Value::U64(42)));
}
#[test]
fn shell_task_selection_preserves_existing_actor_requests(){
 use crate::shell::{Config,Session};
 let mut shell=Session::new(Config::default()).unwrap();
 shell.submit("actor Worker{on Read()->u64{return 7;}}").unwrap();
 shell.submit("worker=spawn(Worker);").unwrap();
 shell.submit("reference=request(worker,Worker::Read());").unwrap();
 shell.submit("fn first()->u64{return 42;}fn later()->u64{std::time::sleep_ms(1000);return 0;}").unwrap();
 assert_eq!(shell.submit("select(first(),later())").unwrap().outcome.reply,Some(Value::U64(42)));
 assert_eq!(shell.submit("receive reference of value -> value; Err(reason) -> 0 after 1000 -> 0 end").unwrap().outcome.reply,Some(Value::U64(7)));
}
#[test]
fn shell_task_selection_retries_after_a_timed_out_submission(){
 use crate::shell::{Config,Session};
 use std::time::Duration;
 let mut shell=Session::new(Config{request_timeout:Duration::from_millis(200),..Config::default()}).unwrap();
 shell.submit("fn delay()->u64{std::time::sleep_ms(1000);return 0;}fn ready()->String{return \"ready\";}fn later()->String{std::time::sleep_ms(1000);return \"late\";}").unwrap();
 let timed_out=shell.submit("select(delay(),delay())").unwrap();
 assert_eq!(timed_out.outcome.error,Some(cel_nested_vm::eval::Error::DeadlineExceeded));
 let result=shell.submit("select(ready(),later())").unwrap();
 assert_eq!(result.outcome.error,None);
 assert_eq!(result.outcome.reply,Some(Value::Text("ready".into())));
}
#[test]
fn select_legacy_explicit_suspension_remains_compatible(){
 let source=r#"async fn ready()->u64{return 5;}async fn late()->u64{await std::time::sleep_ms(10000);return 0;}async fn main()->u64{return await select((ready()),late());}"#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(5)));
}
#[test]
fn select_ref_selection_preserves_unselected_and_timed_out_requests(){
 let source=r#"actor Worker{on Read(ms:u64)->String{std::time::sleep_ms(ms);return "ready";}}
 fn main()->u64{slow=spawn(Worker);fast=spawn(Worker);a=request(slow,Worker::Read(100));b=request(fast,Worker::Read(0));refs:Vec<Ref>=vec_from([a,b]);
 case select(clone(refs),1000) of Ok(result) -> begin case result of Some(index) -> begin assert(index==1); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 case receive(b,Worker::Read,0) of Ok(result) -> begin case result of Some(text) -> begin assert(str_eq(text,"ready")); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 case receive(a,Worker::Read,1000) of Ok(result) -> begin case result of Some(text) -> begin assert(str_eq(text,"ready")); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 late=request(slow,Worker::Read(50));pending:Vec<Ref>=vec_from([late]);case select(pending,0) of Ok(result) -> begin case result of Some(index) -> begin assert(false); end; None -> begin end end end; Err(error) -> begin assert(false); end end
 case receive(late,Worker::Read,1000) of Ok(result) -> begin case result of Some(text) -> begin end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 stop(slow,Worker);stop(fast,Worker);return 3;}"#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(3)));
}
#[test]
fn select_plain_functions_infer_transitive_suspension_and_support_sync_branches(){
 for(source,expected)in [
  (r#"fn delay()->u64{std::time::sleep_ms(0);return 7;}fn chain()->u64{return delay();}fn later()->u64{std::time::sleep_ms(10000);return 0;}fn main()->u64{return select(chain(),later());}"#,7),
  (r#"fn ready()->u64{return 9;}fn other()->u64{return 9;}fn main()->u64{return select(ready(),other());}"#,9),
  (r#"fn main()->u64{std::time::sleep_ms(0);return 11;}"#,11),
 ]{let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(expected)));}
}
#[test]
fn select_legacy_call_shorthand_preserves_result_values_and_requires_common_types(){
 let source=r#"actor Worker{on Read(ms:u64)->Result<String,String>{std::time::sleep_ms(ms);return Err("business error");}}
 fn fallback()->Result<String,String>{std::time::sleep_ms(10000);return Ok("late");}
 fn main()->String{worker=spawn(Worker);result=select(call(worker,Worker::Read(0)),fallback());stop(worker,Worker);case result of Ok(text) -> begin return text; end; Err(error) -> begin return error; end end}"#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::Text("business error".into())));
 let mismatched=r#"fn text()->String{return "text";}fn number()->u64{return 1;}fn main(){select(text(),number());}"#;
 assert!(evaluate(mismatched,Mode::Program,Options::default()).is_err());
}
#[test]
fn select_repeated_owned_results_cancel_losers_without_ref_budget_leaks(){
 let source=r#"fn pick(ms:u64,text:String)->String{std::time::sleep_ms(ms);return text;}
 fn main()->u64{n:u64=0;while n<16{value:String=select(pick(10000,"late"),pick(0,"ready")),assert(str_eq(value,"ready")),n+=1}return n;}"#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(16)));
}
#[test]
fn select_supports_nested_calls_unit_and_rejects_implicit_owned_aliases(){
 let source=r#"fn number(ms:u64)->u64{std::time::sleep_ms(ms);return ms;}
 fn main()->u64{select(std::time::sleep_ms(1),std::time::sleep_ms(10000));return select(select(number(0),number(10000)),number(10000));}"#;
 let result=evaluate(source,Mode::Program,Options::default()).unwrap();assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::U64(0)));
 let moved=r#"fn keep(text:String)->String{return text;}fn main()->String{text:String="owned";return select(keep(text),keep(text));}"#;
 assert!(evaluate(moved,Mode::Program,Options::default()).is_err());
}
#[test]
fn select_outer_call_cancellation_retires_scoped_tasks_and_parent_stays_usable(){
 use std::{sync::Arc,time::{Duration,Instant}};
 use cel_nested_vm::{local_actor::Catalog,async_actor::Plan,scheduled_actor::{Service,Config}};
 let source=r#"fn blocked()->u64{std::time::sleep_ms(10000);return 1;}
 actor Root{on Run()->u64{return select(blocked(),blocked());}on Ping()->u64{return 9;}}"#;
 let ast=celc_parser::parse(source).unwrap();let prepared=celc_actor::local_actor::prepare(&ast).unwrap();
 let image=Arc::new(cel_code_lifetime::CodeImage::new(1,[7;32],1,()));let catalog=Arc::new(Catalog::compile(&prepared,Arc::clone(&image)).unwrap());
 let root=Arc::new(Plan::compile(prepared.program(),"Root",1).unwrap());
 let mut vm=cel_runtime::Vm::new(1,64).unwrap();let service=Service::attach_local(&vm,Config{max_actors:4,..Default::default()},catalog,8,None).unwrap();
 let actor=service.spawn(root,image,8).unwrap();let call=actor.try_call(1,vec![]).unwrap();
 let until=Instant::now()+Duration::from_secs(2);while service.pending()<3{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
 call.cancel();let until=Instant::now()+Duration::from_secs(2);
 while service.pending()!=0||service.local_stats().unwrap().inflight!=0{assert!(Instant::now()<until,"scoped tasks outlived cancelled parent call");std::thread::sleep(Duration::from_millis(2));}
 let ping=actor.try_call(2,vec![]).unwrap();assert!(ping.receiver().recv_timeout(Duration::from_secs(1)).unwrap().is_ok());
 service.shutdown();vm.shutdown();
}
