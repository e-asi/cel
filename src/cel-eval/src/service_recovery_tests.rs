use super::*;
use std::{net::TcpListener,time::{Duration,Instant}};
use celc_mir::sum_layout::Value;
fn address()->String{let socket=TcpListener::bind("127.0.0.1:0").unwrap();socket.local_addr().unwrap().to_string()}
fn run(source:&str,_native:bool,actors:usize,_fuel:u64)->Execution{
 let runtime=Runtime{io:Some(Default::default()),max_actors:actors,service:Some(ServiceConfig{control_handlers:vec!["Manager::Run".into()],..Default::default()}),..Default::default()};
 evaluate_with_runtime(source,Mode::Program,Options{deadline:Some(Instant::now()+Duration::from_secs(20)),..Default::default()},runtime).unwrap()
}
fn restart_source(address:&str)->String{format!(r#"
actor Worker{{state{{socket:u64=0}}
 on Init(address:String,counter:u64)->Result<bool,String>{{state.socket=std::net::tcp_listen(address)?;n=std::atomic::fetch_add_u64(counter,1)?;return Ok(true);}}
 on Socket()->u64{{return state.socket;}}
 on Crash(divisor:u64)->u64{{return 1/divisor;}}
}}
fn ready(spec:ChildRef<Worker>)->Result<ActorRef<Worker>,String>{{case child_ready(spec,Worker,2000)? of Some(worker) -> begin return Ok(worker); end; None -> begin return Err("child not ready"); end end}}
fn socket(worker:ActorRef<Worker>)->Result<u64,String>{{pending=request(worker,Worker::Socket());case receive(pending,Worker::Socket,1000)? of Some(value) -> begin return Ok(value); end; None -> begin return Err("no socket"); end end}}
actor Manager{{on Run(counter:u64)->Result<bool,String>{{
 supervision(Manager,"one_for_one",8,10000);supervision_backoff(Manager,0,0,0,1000);
 spec=supervise_start(Worker::Init("{address}",counter),"transient",8,10000,1000);
 worker=ready(spec)?;previous=socket(worker)?;i:u64=0;
 while i<4{{
  failed=request(worker,Worker::Crash(0));case receive(failed,Worker::Crash,1000) of Ok(value) -> begin assert(false); end; Err(error) -> begin end end
  worker=ready(spec)?;current=socket(worker)?;assert(current!=previous);
  case std::net::tcp_local_addr(previous) of Ok(value) -> begin assert(false); end; Err(error) -> begin end end
  assert(str_eq(std::net::tcp_local_addr(current)?,"{address}"));previous=current;i+=1;
  info=child_info(spec,Worker);assert(info.failures==i);
 }}
 assert(std::atomic::load_u64(counter)?==5);terminate_child(spec,Worker);
 waiting:bool=true;while waiting{{case child_status(spec,Worker) of Some(value) -> begin std::time::sleep_ms(1); end; None -> begin waiting=false; end end}}
 replacement=restart_child(spec,Worker);fresh=socket(replacement)?;assert(fresh!=previous);assert(std::atomic::load_u64(counter)?==6);
 unsupervise(spec,Worker);return Ok(true);
}}}}
fn main()->Result<bool,String>{{counter:u64=std::atomic::new_u64(0)?;manager=spawn(Manager);pending=request(manager,Manager::Run(counter));
 case receive(pending,Manager::Run,10000)? of Some(value) -> begin stop(manager,Manager);return value; end; None -> begin cancel_request(pending);return Err("manager timed out"); end end}}
"#)}
#[test]
fn frozen_recovery_service_restarts_rebind_port_and_keep_supervisor_budget(){
 let address=address();let result=run(&restart_source(&address),false,12,6000);
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))));
 drop(TcpListener::bind(address).unwrap());
}
#[test]
fn frozen_recovery_service_request_expiry_retires_ready_supervision_and_specs(){
 let address=address();let source=format!(r#"
 actor Worker{{on Init(address:String,counter:u64)->Result<bool,String>{{listener=std::net::tcp_listen(address)?;n=std::atomic::fetch_add_u64(counter,1)?;return Ok(true);}}}}
 actor Caller{{on Run(counter:u64)->Result<bool,String>{{spec=supervise_start(Worker::Init("{address}",counter),"permanent",4,10000,500);
 case child_ready(spec,Worker,500)? of Some(worker) -> begin end; None -> begin return Err("not ready"); end end std::time::sleep_ms(5000);return Ok(true);}}}}
 actor Manager{{on Run(counter:u64)->Result<bool,String>{{caller=spawn(Caller);i:u64=0;
 while i<4{{pending=request(caller,Caller::Run(counter));case receive(pending,Caller::Run,2000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end
  bound:bool=false;while not bound{{case std::net::tcp_listen("{address}") of Ok(listener) -> begin std::net::tcp_close(listener);bound=true; end; Err(error) -> begin std::time::sleep_ms(1); end end}}i+=1;
 }}assert(std::atomic::load_u64(counter)?==4);stop(caller,Caller);return Ok(true);}}}}
 fn main()->Result<bool,String>{{counter:u64=std::atomic::new_u64(0)?;manager=spawn(Manager);pending=request(manager,Manager::Run(counter));case receive(pending,Manager::Run,10000)? of Some(value) -> begin stop(manager,Manager);return value; end; None -> begin return Err("timeout"); end end}}
 "#);
 let mut runtime=Runtime{io:Some(Default::default()),max_actors:6,service:Some(ServiceConfig{control_handlers:vec!["Manager::Run".into()],request_timeout:Duration::from_millis(300)}),..Default::default()};
 runtime.handle_signals=false;
 let result=evaluate_with_runtime(&source,Mode::Program,Options{deadline:Some(Instant::now()+Duration::from_secs(12)),..Default::default()},runtime).unwrap();
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))));drop(TcpListener::bind(address).unwrap());
}
#[test]
fn frozen_recovery_startup_attempts_have_private_finite_budgets(){
 let source=r#"actor Worker{on Init(counter:u64)->Result<bool,String>{n=std::atomic::fetch_add_u64(counter,1)?;i:u64=0;while i<100{i+=1;}if n<4 -> begin return Err("retry"); end end return Ok(true);}
 on Burn()->Result<bool,String>{i:u64=0;while true{i+=1;}return Ok(true);}}
 actor Manager{on Run(counter:u64)->Result<bool,String>{
 good=supervise_start(Worker::Init(counter),"transient",8,10000,1000);case child_ready(good,Worker,3000)? of Some(worker) -> begin end; None -> begin return Err("retry failed"); end end assert(std::atomic::load_u64(counter)?==5);
 bad=supervise_start(Worker::Burn(),"temporary",1,10000,100);case child_ready(bad,Worker,3000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end
 unsupervise(good,Worker);unsupervise(bad,Worker);return Ok(true);}}
 fn main()->Result<bool,String>{counter:u64=std::atomic::new_u64(0)?;manager=spawn(Manager);pending=request(manager,Manager::Run(counter));case receive(pending,Manager::Run,10000)? of Some(value) -> begin stop(manager,Manager);return value; end; None -> begin return Err("timeout"); end end}"#;
 let result=run(source,false,12,8000);assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))),"{:?}",result.outcome);
}
#[cfg(all(target_os="windows",target_arch="x86_64"))]
#[test]
fn frozen_recovery_native_supervision_restarts_without_fallback(){
 let address=address();let result=run(&restart_source(&address),true,12,6000);
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))));drop(TcpListener::bind(address).unwrap());
 let usage=std::fs::read_to_string(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/frozen-recovery-native/{}/usage.json",std::process::id()))).unwrap();assert!(usage.contains("\"fallback\":false"));assert!(!usage.contains("\"executions\":0"));
}
#[test]
fn frozen_recovery_supervision_installed_in_initializer_survives_ready_transition(){
 let source=r#"actor Leaf{state{n:u64=0;}on Init()->Result<bool,String>{state.n=7;return Ok(true);}on Get()->u64{return state.n;}}
 actor Middle{state{leaf:Option<ChildRef<Leaf>>=None;}
 on Init()->Result<bool,String>{spec=supervise_start(Leaf::Init(),"permanent",4,10000,1000);case child_ready(spec,Leaf,1000)? of Some(worker) -> begin end; None -> begin return Err("leaf not ready"); end end state.leaf=Some(spec);return Ok(true);}
 on Peek()->Result<u64,String>{case clone(state.leaf) of Some(spec) -> begin worker=child(spec,Leaf);pending=request(worker,Leaf::Get());case receive(pending,Leaf::Get,1000)? of Some(value) -> begin return Ok(value); end; None -> begin return Err("no leaf reply"); end end end; None -> begin return Err("no leaf"); end end}}
 actor Manager{on Run()->Result<bool,String>{spec=supervise_start(Middle::Init(),"transient",4,10000,1000);worker:Option<ActorRef<Middle>>=None;
 case child_ready(spec,Middle,2000)? of Some(value) -> begin worker=Some(value); end; None -> begin return Err("middle not ready"); end end std::time::sleep_ms(20);
 case worker of Some(middle) -> begin pending=request(middle,Middle::Peek());case receive(pending,Middle::Peek,1000)? of Some(value) -> begin assert(value?==7); end; None -> begin return Err("middle timed out"); end end end; None -> begin assert(false); end end
 unsupervise(spec,Middle);return Ok(true);}}
 fn main()->Result<bool,String>{manager=spawn(Manager);pending=request(manager,Manager::Run());case receive(pending,Manager::Run,5000)? of Some(value) -> begin stop(manager,Manager);return value; end; None -> begin return Err("timeout"); end end}"#;
 let result=run(source,false,12,10000);assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))));
}
