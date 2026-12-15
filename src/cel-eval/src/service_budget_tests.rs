use super::*;
use std::{sync::{Arc,atomic::AtomicBool},time::{Duration,Instant},net::TcpListener,io::Read};
use celc_mir::sum_layout::Value;

fn runtime()->Runtime{Runtime{service:Some(ServiceConfig::default()),..Default::default()}}
fn options()->Options{Options{deadline:Some(Instant::now()+Duration::from_secs(8)),..Default::default()}}
const REPEATED:&str=r#"
actor Work{on Count(n:u64)->u64{i:u64=0;while i<n{i+=1;}return i;}}
fn main()->u64{
 worker=spawn(Work);i:u64=0;
 while i<40{pending=request(worker,Work::Count(100));
  case receive(pending,Work::Count,1000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==100); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
  i+=1;
 }
 stop(worker,Work);return i;
}"#;
#[test]
fn frozen_service_and_ordinary_runs_complete_repeated_requests_and_report_fuel_used(){
 let service=evaluate_with_runtime(REPEATED,Mode::Program,options(),runtime()).unwrap();
 assert_eq!(service.outcome.error,None,"{:?}",service.outcome);
 assert_eq!(service.outcome.reply,Some(Value::U64(40)));
 assert!(service.outcome.stats.fuel_used>4000);
 let plain=evaluate(REPEATED,Mode::Program,options()).unwrap();
 assert_eq!(plain.outcome.error,None);
 assert_eq!(plain.outcome.reply,Some(Value::U64(40)));
}
#[test]
fn frozen_service_shared_last_use_survives_request_reply_handoff(){
 let source=r#"actor Work{on Read()->Result<String,String>{t=std::table::new(8,1024)?;assert(std::table::put(t,<<"k">>,<<"kept">>) ?);got=std::table::get(t,<<"k">>) ?;assert(std::table::close(t)?);case got of Some(v) -> begin assert(len(v)==4);return Ok("kept"); end; None -> begin return Err("missing"); end end}}
 fn main()->Result<String,String>{work=spawn(Work);pending=request(work,Work::Read());case receive(pending,Work::Read,3000)? of Some(value) -> begin return value; end; None -> begin return Err("missing"); end end}"#;
 let result=evaluate_with_runtime(source,Mode::Program,Options{deadline:Some(Instant::now()+Duration::from_secs(5)),..Default::default()},runtime()).unwrap();
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);
 assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Text("kept".into())))));
}
const ISOLATION:&str=r#"actor Work{
 on Burn()->u64{n:u64=0;while true{n+=1;}return n;}
 on Yielding()->u64{i:u64=0;while i<1000{std::time::sleep_ms(5);j:u64=0;while j<25{j+=1;}i+=1;}return i;}
 on Ping()->u64{return 7;}}
 fn main()->bool{work=spawn(Work);
 burn=request(work,Work::Burn());case receive(burn,Work::Burn,2000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end
 yielding=request(work,Work::Yielding());case receive(yielding,Work::Yielding,2000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end
 ping=request(work,Work::Ping());case receive(ping,Work::Ping,1000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==7); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 stop(work,Work);return true;}"#;
#[test]
fn frozen_service_cpu_exhaustion_and_yielding_request_do_not_poison_next_request(){
 let mut config=runtime();config.service.as_mut().unwrap().request_timeout=Duration::from_millis(80);
 let result=evaluate_with_runtime(ISOLATION,Mode::Program,options(),config).unwrap();
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Bool(true)));
}
#[test]
fn frozen_service_control_cpu_loop_is_still_bounded_and_selectors_checked(){
 let result=evaluate_with_runtime("fn main()->u64{n:u64=0;while true{n+=1;}return n;}",Mode::Program,Options{deadline:Some(Instant::now()+Duration::from_millis(50)),..Default::default()},runtime()).unwrap();
 assert!(result.outcome.error.is_some());
 let mut config=runtime();config.check_only=true;config.service.as_mut().unwrap().control_handlers.push("Typo::Run".into());
 let error=evaluate_with_runtime(REPEATED,Mode::Program,options(),config).err().unwrap();
 assert!(error.iter().any(|e|e.code=="E_SERVICE_CONFIG"&&e.message.contains("Typo::Run")));
}

fn child_socket_cleanup(mode:u8){
 let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
 let closed=Arc::new(AtomicBool::new(false));let signal=Arc::clone(&closed);
 let (admitted,accepted)=std::sync::mpsc::sync_channel(1);
 let peer=std::thread::spawn(move||{
  listener.set_nonblocking(true).unwrap();let until=Instant::now()+Duration::from_secs(5);
  let mut socket=loop{match listener.accept(){Ok((s,_))=>break s,Err(e)if e.kind()==std::io::ErrorKind::WouldBlock&&Instant::now()<until=>std::thread::sleep(Duration::from_millis(1)),other=>panic!("child connection was not admitted: {other:?}")}};
  socket.set_nonblocking(false).unwrap();socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();admitted.send(()).unwrap();let mut byte=[0;1];
  match socket.read(&mut byte){Ok(0)=>{},Err(e)if matches!(e.kind(),std::io::ErrorKind::ConnectionReset|std::io::ErrorKind::ConnectionAborted)=>{},other=>panic!("request socket leaked: {other:?}")}
  signal.store(true,std::sync::atomic::Ordering::Release);
 });
 // The parent returns, is explicitly canceled, or expires while its child
 // remains parked. The socket belongs to the child's still-live Actor.
 let parent_end=if mode==0{"return 3;"}else{"std::time::sleep_ms(5000);return 3;"};
 let caller=if mode==1{"std::time::sleep_ms(100);assert(cancel_request(pending));"}else if mode==0{
  "case receive(pending,Parent::Run,2000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==3); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end"
 }else{"case receive(pending,Parent::Run,2000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,\"DeadlineExceeded\")); end end"};
 let source=format!(r#"actor Child{{on Open()->Result<u64,String>{{socket=std::net::tcp_connect("{address}")?;std::time::sleep_ms(5000);return Ok(socket);}}on Ping()->u64{{return 7;}}}}
 actor Parent{{on Run(child:ActorRef<Child>)->u64{{orphan=request(child,Child::Open());std::time::sleep_ms(70);{parent_end}}}}}
 fn main()->bool{{child=spawn(Child);parent=spawn(Parent);pending=request(parent,Parent::Run(child));{caller}
 std::time::sleep_ms(50);ping=request(child,Child::Ping());
 case receive(ping,Child::Ping,1000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==7); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 stop(parent,Parent);stop(child,Child);return true;}}"#);
 let mut config=runtime();config.io=Some(Default::default());config.service.as_mut().unwrap().request_timeout=Duration::from_millis(250);
 let result=evaluate_with_runtime(&source,Mode::Program,options(),config).unwrap();
 assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Bool(true)));
 accepted.recv_timeout(Duration::from_secs(1)).unwrap();peer.join().unwrap();assert!(closed.load(std::sync::atomic::Ordering::Acquire));
}
#[test]fn frozen_service_success_retires_detached_children_and_their_sockets(){child_socket_cleanup(0);}
#[test]fn frozen_service_cancel_retires_detached_children_and_their_sockets(){child_socket_cleanup(1);}
#[test]fn frozen_service_deadline_retires_detached_children_and_their_sockets(){child_socket_cleanup(2);}

#[test]
fn frozen_service_queue_time_counts_against_request_deadline(){
 let source=r#"actor Work{on Block()->u64{std::time::sleep_ms(120);return 1;}on Ping()->u64{return 7;}}
 fn main()->bool{work=spawn(Work);first=request(work,Work::Block());queued=request(work,Work::Ping());
 case receive(first,Work::Block,1000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==1); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 case receive(queued,Work::Ping,1000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end
 fresh=request(work,Work::Ping());case receive(fresh,Work::Ping,1000) of Ok(value) -> begin case value of Some(n) -> begin assert(n==7); end; None -> begin assert(false); end end end; Err(error) -> begin assert(false); end end
 stop(work,Work);return true;}"#;
 let mut config=runtime();config.service.as_mut().unwrap().control_handlers.push("Work::Block".into());config.service.as_mut().unwrap().request_timeout=Duration::from_millis(50);
 let result=evaluate_with_runtime(source,Mode::Program,options(),config).unwrap();assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Bool(true)));
}

#[test]
fn frozen_service_failed_request_releases_shared_roots_and_successful_reply_retains_them(){
 let source=r#"actor Work{
 on Fail()->Result<bool,String>{t=std::table::new(4,512)?;assert(std::table::put(t,<<"tmp">>,<<"temporary">>) ?);n:u64=0;while true{n+=1;}return Ok(false);}
 on Make()->Result<u64,String>{t=std::table::new(4,512)?;assert(std::table::put(t,<<"k">>,<<"retained">>) ?);return Ok(t);}}
 fn main()->Result<bool,String>{work=spawn(Work);i:u64=0;
 while i<5{failed=request(work,Work::Fail());case receive(failed,Work::Fail,1000) of Ok(value) -> begin assert(false); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded")); end end i+=1;}
 pending=request(work,Work::Make());
 case receive(pending,Work::Make,1000)? of Some(reply) -> begin t:u64=reply?;std::time::sleep_ms(30);case std::table::get(t,<<"k">>) ? of Some(v) -> begin assert(len(v)==8); end; None -> begin assert(false); end end end; None -> begin assert(false); end end
 stop(work,Work);return Ok(true);}"#;
 let mut config=runtime();config.max_actors=8;config.service.as_mut().unwrap().request_timeout=Duration::from_millis(25);
 let result=evaluate_with_runtime(source,Mode::Program,options(),config).unwrap();assert_eq!(result.outcome.error,None,"{:?}",result.outcome);assert_eq!(result.outcome.reply,Some(Value::Ok(Box::new(Value::Bool(true)))));
}
