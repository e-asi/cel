//! Finite correctness checks; no elapsed-time or throughput measurements.
use super::*;
use crate::owned_async::{Executable,Frame,Poll,Options};
use celc_mir::sum_layout::Value;
use std::sync::atomic::AtomicBool;
#[test]
fn native_checkpoint_keeps_size_reporting_and_execution_after_registry_drop(){
 let ast=celc_parser::parse("async fn entry()->u64{return 7;}").unwrap();
 let program=Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap());
 let directory=Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/native-ir-release/{}",std::process::id()));
 let registry=Registry::prepare(vec![Arc::clone(&program)],&Config::new(directory.clone()),false).unwrap();
 let bytes=registry.ir_bytes();assert!(bytes>0);
 assert!(std::fs::read_dir(&directory).unwrap().filter_map(Result::ok).any(|entry|entry.path().extension().is_some_and(|ext|ext=="ll")&&entry.metadata().unwrap().len() as usize==bytes));
 let module=Arc::downgrade(registry.module.as_ref().unwrap());
 let executable=Executable::prepare(Arc::clone(&program)).unwrap().with_native(registry.engine(&program).unwrap());
 drop(registry);assert!(module.upgrade().is_some());
 let mut frame=Frame::with_executable(Arc::new(cel_code_lifetime::CodeImage::new(1,[3;32],1,())),Arc::clone(&executable),&[],Options::default()).unwrap();
 loop{match frame.poll(64){Poll::Yielded=>{},result=>{assert_eq!(result,Poll::Complete(Some(Value::U64(7))));break;}}}
 drop(frame);drop(executable);drop(program);assert!(module.upgrade().is_none());
}
#[test]
fn native_checkpoint_resume_late_actor_runs_while_another_actor_never_finishes(){
 use std::time::{Duration,Instant};
 use crate::{async_actor::Plan,scheduled_actor::{Service,Config as ServiceConfig}};
 let ast=celc_parser::parse(r#"fn spin()->u64{n:u64=0;while true{n+=1}return n;}
 actor Busy{on Run()->u64{return spin();}on Ping()->u64{return 8;}}
 actor Probe{on Ping()->u64{return 7;}}"#).unwrap();
 let busy=Plan::compile(&ast,"Busy",1).unwrap();let probe=Plan::compile(&ast,"Probe",1).unwrap();
 let programs=busy.native_programs().into_iter().chain(probe.native_programs()).collect();
 let registry=Registry::prepare(programs,&Config::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/native-resume-20261115/actor-test")),false).unwrap();
 let busy=Arc::new(busy.with_native(&registry).unwrap());let probe=Arc::new(probe.with_native(&registry).unwrap());
 let image=Arc::new(cel_code_lifetime::CodeImage::new(1,[4;32],1,()));let mut vm=cel_runtime::Vm::new(1,32).unwrap();
 let service=Service::attach(&vm,ServiceConfig{frame:Options::default(),..Default::default()}).unwrap();
 let hot=service.spawn(busy,Arc::clone(&image),4).unwrap();let cold=service.spawn(probe,image,4).unwrap();let work=hot.try_call(1,vec![]).unwrap();
 let until=Instant::now()+Duration::from_secs(2);while registry.module.as_ref().unwrap().yields.load(Ordering::Acquire)==0{assert!(Instant::now()<until);std::thread::yield_now();}
 let short=cold.try_call(1,vec![]).unwrap();let wire=short.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&celc_mir::sum_layout::ValueShape::U64,&wire).unwrap(),Value::U64(7));
 assert!(matches!(work.receiver().try_recv(),Err(std::sync::mpsc::TryRecvError::Empty)));
 work.cancel();assert!(matches!(work.receiver().recv_timeout(Duration::from_secs(2)).unwrap(),Err(crate::Fault::Cancelled)));
 let next=hot.try_call(2,vec![]).unwrap();assert!(next.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
 service.shutdown();vm.shutdown();registry.write_usage().unwrap();
}
#[test]
fn native_checkpoint_resume_preserves_helpers_owned_phis_output_and_cancel(){
 #[cfg(feature="native-memory-audit")]let audit=AuditCleanOnDrop(std::cell::Cell::new(None));
 let source=r#"fn work(n:u64,text:String)->String{
  three:u64=3;five:u64=5;items:Vec<u64>=vec_from([three,five]);popped:Option<u64>=vec_pop(items);assert(len(items)==1);
  case popped of Some(last) -> begin assert(last==5); end; None -> begin assert(false); end end
  fields:Map<String,Json>=map_new();map_put(fields,"key",std::json::string("temporary"));removed:Option<Json>=map_remove(fields,"key");assert(len(fields)==0);
  case removed of Some(value) -> begin assert(str_eq(std::json::stringify(value),"\"temporary\"")); end; None -> begin assert(false); end end
  i:u64=0;total:u64=0;tag:String=text;
  while i<n{if i%2==0 -> begin tag=clone(tag); end; _ -> begin tag=str_concat(str_slice(tag,0,len(tag)),""); end end, total+=i,i+=1}
  return str_concat(tag,std::json::stringify(std::json::unsigned(total)));
 }
 fn recurse(depth:u64,n:u64,text:String)->String{if depth==0 -> begin return work(n,text); end end return str_concat(recurse(depth-1,n,text),"");}
 fn entry(n:u64)->String{print("start|");answer:String=recurse(3,n,"sum=");print("done");return answer;}"#;
 let mut ast=celc_parser::parse(source).unwrap();for item in &mut ast.items{if let celc_parser::Item::Function(f)=item{if f.name=="entry"{f.is_async=true;}}}
 let program=Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap());
 let directory=Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/native-resume-20261115/frame-test");
 let registry=Registry::prepare(vec![Arc::clone(&program)],&Config::new(directory),false).unwrap();
 #[cfg(feature="native-memory-audit")]audit.0.set(Some(registry.module.as_ref().unwrap()._audit.id()));
 let executable=Executable::prepare(Arc::clone(&program)).unwrap().with_native(registry.engine(&program).unwrap());
 let make=|options|Frame::with_executable(Arc::new(cel_code_lifetime::CodeImage::new(1,[9;32],1,())),Arc::clone(&executable),&[Value::U64(2000)],options).unwrap();
 let mut frame=make(Options::default());for _ in 0..25{assert_eq!(frame.poll(3),Poll::Yielded);}
 // Continuations carry no worker-affine native stack/TLS state.
 let(out,output,stats,slices)=std::thread::spawn(move||{let mut slices=0;loop{slices+=1;assert!(slices<200000);match frame.poll(7){Poll::Yielded=>{},result=>return(result,frame.take_output(),frame.statistics(),slices)}}}).join().unwrap();
 assert_eq!(out,Poll::Complete(Some(Value::Text("sum=1999000".into()))));assert_eq!(output,b"start|done");assert!(slices>10);assert!(stats.fuel_used>16384);assert!(stats.max_depth>=5);
 let cancelled=Arc::new(AtomicBool::new(false));let mut frame=make(Options{cancel:Some(Arc::clone(&cancelled)),..Default::default()});for _ in 0..25{assert_eq!(frame.poll(3),Poll::Yielded);}cancelled.store(true,Ordering::Release);assert_eq!(frame.poll(7),Poll::Failed(Error::Cancelled));assert_eq!(frame.output(),b"start|");
 let mut shallow=make(Options{max_depth:3,..Default::default()});loop{match shallow.poll(7){Poll::Yielded=>{},result=>{assert_eq!(result,Poll::Failed(Error::DepthExceeded));break;}}}
 registry.write_usage().unwrap();
}

#[cfg(feature="native-memory-audit")]
struct AuditCleanOnDrop(std::cell::Cell<Option<u64>>);

#[cfg(feature="native-memory-audit")]
#[test]
fn native_checkpoint_hot_unload_on_a_live_worker_releases_dll_allocations(){
 let (send,receive)=std::sync::mpsc::channel::<Frame>();
 let (done,results)=std::sync::mpsc::channel();
 let worker=std::thread::spawn(move||{for mut frame in receive{
  let result=loop{match frame.poll(64){Poll::Yielded=>{},result=>break result}};
  drop(frame);done.send(result).unwrap();
 }});
 for iteration in 0..3{
  let ast=celc_parser::parse("async fn entry()->String{return str_concat(\"hot\",\"-worker\");}").unwrap();
  let program=Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap());
  let directory=Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/native-live-worker/{}/{iteration}",std::process::id()));
  let registry=Registry::prepare(vec![Arc::clone(&program)],&Config::new(directory),false).unwrap();
  let module=Arc::downgrade(registry.module.as_ref().unwrap());
  let image=registry.module.as_ref().unwrap()._audit.id();
  let executable=Executable::prepare(Arc::clone(&program)).unwrap().with_native(registry.engine(&program).unwrap());
  let frame=Frame::with_executable(Arc::new(cel_code_lifetime::CodeImage::new(1,[7;32],1,())),Arc::clone(&executable),&[],Options::default()).unwrap();
  send.send(frame).unwrap();
  assert_eq!(results.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),Poll::Complete(Some(Value::Text("hot-worker".into()))));
  drop(registry);drop(executable);drop(program);assert!(module.upgrade().is_none());
  // The worker has NOT exited: thread exit must not be needed for DLL cleanup.
  drop(AuditCleanOnDrop(std::cell::Cell::new(Some(image))));
 }
 drop(send);worker.join().unwrap();
}
#[cfg(feature="native-memory-audit")]
impl Drop for AuditCleanOnDrop{
 fn drop(&mut self){
  if std::thread::panicking(){return;}
  let Some(image)=self.0.get()else{return;};let snapshot=cel_value_runtime::audit::image_snapshot(image).unwrap();
  assert!(snapshot.retired&&snapshot.c_bytes==0&&snapshot.rust_bytes==0&&snapshot.active==0,"{snapshot:?}");
  assert!(snapshot.c_allocated>0&&snapshot.rust_allocated>0,"audit did not cover both allocators: {snapshot:?}");
 }
}
