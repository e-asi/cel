use super::*;
use crate::local_actor::Catalog;
#[test]
fn frozen_live_output_is_not_charged_twice_and_disabled_mode_stays_quiet(){
 let source="actor Probe{on Run()->u64{print(\"12345678\");return 9;}}";
 for enabled in [false,true]{
  let prepared=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();let image=Arc::new(CodeImage::new(1,[0;32],1,()));let catalog=Arc::new(Catalog::compile(&prepared,image.clone()).unwrap());let mut vm=Vm::new(1,32).unwrap();
  let service=Service::attach_local(&vm,Config{max_actors:8,frame:Options{max_output_bytes:8,..Default::default()},..Default::default()},catalog.clone(),8,None).unwrap();if enabled{service.enable_events();}let actor=service.spawn(catalog.plans()["Probe"].clone(),image,8).unwrap();let call=actor.try_call(1,vec![]).unwrap();assert_eq!(call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(9));assert_eq!(call.report().output,b"12345678");assert_eq!(call.report().stats.backend,"cranelift-jit");
  let events=service.take_events();assert_eq!(events.events.len(),usize::from(enabled));service.shutdown();vm.shutdown();
 }
}
#[test]
fn frozen_live_expired_queued_turn_reports_admission_without_inventing_a_stack(){
 let source="actor Probe{on Block(){std::time::sleep_ms(100);}on Ping()->u64{return 9;}}";
 let prepared=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();let image=Arc::new(CodeImage::new(1,[0;32],1,()));let catalog=Arc::new(Catalog::compile(&prepared,image.clone()).unwrap());let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},catalog.clone(),8,None).unwrap();service.enable_events();let actor=service.spawn(catalog.plans()["Probe"].clone(),image,8).unwrap();let first=actor.try_call(1,vec![]).unwrap();wait(&service,||service.wait_stats().pending>0);
 let queued=actor.try_call_with_options(2,vec![],Options{deadline:Some(Instant::now()+Duration::from_millis(10)),..Default::default()}).unwrap();assert!(first.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_ok());assert!(queued.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_err());
 let events=service.take_events();let event=events.events.iter().find(|event|event.turn.handler_id==2).unwrap();assert_eq!(event.turn.invocation,0);assert!(matches!(&event.kind,crate::service_events::Kind::Failure{phase:"admission",stack,..} if stack.is_empty()));service.shutdown();vm.shutdown();
}
#[test]
fn frozen_live_logs_arrive_while_parked_and_failure_keeps_sync_and_async_locations(){
 let source="fn broken()->u64{print(\"helper\");assert(false);return 0;}fn middle()->u64{print(\"before\");std::time::sleep_ms(150);return broken();}actor Probe{state{n:u64=0;}on Run()->u64{state.n+=1;return middle();}on Count()->u64{return state.n;}}";
 let prepared=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();let image=Arc::new(CodeImage::new(7,[7;32],1,()));let catalog=Arc::new(Catalog::compile(&prepared,image.clone()).unwrap());
 let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},catalog.clone(),8,None).unwrap();service.enable_events();
 let actor=service.spawn(catalog.plans()["Probe"].clone(),image,8).unwrap();let call=actor.try_call(1,vec![]).unwrap();wait(&service,||service.wait_stats().pending>0);
 let live=service.take_events();assert!(matches!(call.receiver().try_recv(),Err(std::sync::mpsc::TryRecvError::Empty)));
 assert_eq!(live.events.iter().filter_map(|event|match &event.kind{crate::service_events::Kind::Log{text,..}=>Some(text.as_str()),_=>None}).collect::<String>(),"before");
 assert!(call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_err());let terminal=service.take_events();
 let failed=terminal.events.iter().find(|event|matches!(event.kind,crate::service_events::Kind::Failure{..})).unwrap();assert_eq!(failed.turn.version,7);assert_eq!(failed.turn.release,[7;32]);assert_eq!(failed.turn.handler,"Run");assert_eq!(failed.turn.actor_id,actor.id());assert_eq!(failed.turn.invocation,live.events[0].turn.invocation);
 let crate::service_events::Kind::Failure{stack,phase,..}=&failed.kind else{unreachable!()};assert_eq!(*phase,"execute");assert!(stack.iter().any(|frame|frame.function.contains("middle")),"{stack:?}");assert!(stack.iter().any(|frame|frame.function.contains("broken")&&frame.operation.is_some()&&frame.precision=="jit-operation"));
 let mut all=live.events;all.extend(terminal.events);let text=all.iter().filter_map(|event|match &event.kind{crate::service_events::Kind::Log{text,..}=>Some(text.as_str()),_=>None}).collect::<String>();assert_eq!(text,"beforehelper");assert_eq!(call.report().output,b"beforehelper");assert!(service.take_events().events.is_empty());
 let count=actor.try_call(2,vec![]).unwrap();assert_eq!(count.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(0));service.shutdown();vm.shutdown();
}
#[test]
fn frozen_live_cancel_captures_parked_location_before_releasing_frame(){
 let prepared=celc_actor::local_actor::prepare(&celc_parser::parse("actor Probe{on Run(){print(\"parked\");std::time::sleep_ms(60000);}}").unwrap()).unwrap();let image=Arc::new(CodeImage::new(1,[0;32],1,()));let catalog=Arc::new(Catalog::compile(&prepared,image.clone()).unwrap());
 let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},catalog.clone(),8,None).unwrap();service.enable_events();let actor=service.spawn(catalog.plans()["Probe"].clone(),image,8).unwrap();let call=actor.try_call(1,vec![]).unwrap();wait(&service,||service.wait_stats().pending>0);call.cancel();assert!(call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_err());
 let events=service.take_events();assert!(events.events.iter().any(|event|match &event.kind{crate::service_events::Kind::Failure{phase,stack,..}=>*phase=="retire"&&stack.iter().any(|frame|frame.waiting_for.as_deref()==Some("std::time::sleep_ms")),_=>false}));assert_eq!(call.report().output,b"parked");service.shutdown();vm.shutdown();
}
#[test]
fn frozen_service_diagnostics_observe_nested_wait_without_consuming_or_replaying_it(){
 let source="fn pause()->u64{std::time::sleep_ms(150);return 7;}actor Probe{state{calls:u64=0;}on Run()->u64{state.calls+=1;return pause();}on Count()->u64{return state.calls;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(9,[9;32],1,()));let catalog=Arc::new(Catalog::compile(&ast,image.clone()).unwrap());
 let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},catalog.clone(),8,None).unwrap();
 let actor=service.spawn(catalog.plans()["Probe"].clone(),image,8).unwrap();let call=actor.try_call(1,vec![]).unwrap();
 wait(&service,||service.wait_stats().pending>0);
 for _ in 0..4{
  let snapshot=service.diagnostics();let frame=snapshot.iter().find(|frame|frame.id==actor.id()).unwrap();
  assert_eq!(frame.status,"waiting");assert_eq!(frame.handler.as_deref(),Some("Run"));assert_eq!(frame.code_version,Some(9));assert_eq!(frame.release,Some([9;32]));
  assert!(frame.stack.len()>=2);assert_eq!(frame.stack.last().unwrap().waiting_for.as_deref(),Some("std::time::sleep_ms"));
 }
 assert_eq!(call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(7));
 let count=actor.try_call(2,vec![]).unwrap();assert_eq!(count.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(1));
 service.shutdown();assert!(service.diagnostics().is_empty());vm.shutdown();
}
#[test]
fn frozen_node_remote_business_budget_is_finite_and_does_not_poison_control(){
 let catalog=catalog(1);let mut vm=Vm::new(1,32).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:8,service:Some(ServicePolicy{control_handlers:Default::default(),request_timeout:Duration::from_millis(100)}),..Default::default()},catalog,8,None).unwrap();
 let parent=Arc::new(crate::owned_async::SharedBudget::service_control(4096));
 let options=Options{shared:Some(parent.clone()),..Default::default()};
 let request=service.owner.remote_options(options);let budget=request.shared.as_ref().unwrap();
 assert!(!budget.is_control());assert!(!Arc::ptr_eq(budget,&parent));
 let deadline=request.deadline.unwrap();assert!(deadline<=Instant::now()+Duration::from_millis(100));
 let nested=service.owner.remote_options(request.clone());assert_eq!(nested.deadline,request.deadline);assert!(Arc::ptr_eq(nested.shared.as_ref().unwrap(),budget));
 budget.fail(Fault::OutputExceeded);assert_eq!(parent.failure(),None);
 let at=Instant::now()+Duration::from_millis(1);let bounded=service.owner.remote_options(Options{shared:Some(parent),deadline:Some(at),..Default::default()});assert_eq!(bounded.deadline,Some(at));
 service.shutdown();vm.shutdown();
}
fn catalog(version:u32)->Arc<Catalog>{
 let extra=if version>1{"generation:u64=2;"}else{""};
 let suffix=if version>1{"\"v2\""}else{"\"v1\""};
 let source=format!(r#"actor Root{{on Ping()->u64{{return 1;}}}}
 actor Resource{{state{{socket:u64=0;table:u64=0;{extra}}}
 on Init(address:String)->Result<bool,String>{{state.socket=std::net::tcp_listen(address)?;t:u64=std::table::new(8,1024)?;assert(std::table::put(t,<<1>>,<<"kept">>)?) ;state.table=t;return Ok(true);}}
 on Peek()->Result<String,String>{{case std::table::get(state.table,<<1>>)? of Some(bytes) -> begin assert(len(bytes)==4);address=std::net::tcp_local_addr(state.socket)?;return Ok(str_concat(str_concat(address,"kept"),{suffix})); end; None -> begin return Err("missing table state"); end end}}
 on Hold()->Result<u64,String>{{return std::net::tcp_accept_or_shutdown(state.socket);}}
 }}"#);
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(&source).unwrap()).unwrap();
 Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())
}
fn wait(service:&Service,condition:impl Fn()->bool){let until=Instant::now()+Duration::from_secs(3);while !condition(){service.maintain();assert!(Instant::now()<until,"resource transition timed out: {:?}",service.lifecycle_stats());std::thread::sleep(Duration::from_millis(1));}}
fn ready(service:&Service,parent:u64,spec:u64,kind:u128)->Arc<ScheduledActor>{
 let mut id=None;let until=Instant::now()+Duration::from_secs(3);
 while id.is_none(){service.maintain();id=service.owner.poll_child_ready(parent,spec,kind).unwrap().unwrap();assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
 service.owner.directory.get(id.unwrap()).unwrap()
}
fn peek(actor:&Arc<ScheduledActor>)->String{
 let call=actor.try_call(2,vec![]).unwrap();let wire=call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 let signature=lock(&actor.state).core.contract().handlers.iter().find(|h|h.id==2).unwrap().output.clone().unwrap();
 let Value::Ok(value)=celc_actor::nested_contract::decode_typed(&signature,&wire).unwrap()else{panic!("peek failed")};let Value::Text(value)=*value else{panic!("text expected")};value
}
#[test]
fn frozen_recovery_upgrade_preserves_live_socket_shared_state_then_restart_uses_new_code(){
 let probe=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=probe.local_addr().unwrap().to_string();drop(probe);
 let old=catalog(1);let kind=old.plans()["Resource"].contract().actor_type_id;
 let mut vm=Vm::new(1,64).unwrap();let service=Service::attach_local(&vm,Config{max_actors:12,service:Some(ServicePolicy{control_handlers:Default::default(),request_timeout:Duration::from_secs(1)}),..Default::default()},old.clone(),8,Some(Default::default())).unwrap();
 let parent=service.spawn(old.plans()["Root"].clone(),old.image(),8).unwrap();
 let spec=service.owner.supervise_start(parent.id(),old.plans()["Resource"].clone(),old.image(),8,RestartPolicy::Temporary,8,10000,1,vec![Value::Text(address.clone())],1000,service.owner.config.frame.clone()).unwrap();
 let actor=ready(&service,parent.id(),spec,kind);assert_eq!(peek(&actor),format!("{address}keptv1"));
 let holding=actor.try_call(3,vec![]).unwrap();wait(&service,||{let st=lock(&actor.state);st.wait.is_some()||st.direct_tcp_read.is_some()});
 let next=catalog(2);let mut ticket=service.queue_catalog_upgrade(old.clone(),next.clone(),Duration::from_secs(2)).unwrap();
 assert_eq!(ticket.poll_prepare(),ReleasePhase::Draining);assert_eq!(service.io_stats().unwrap().sockets,1);holding.cancel();
 let until=Instant::now()+Duration::from_secs(2);while ticket.poll_prepare()==ReleasePhase::Draining{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
 assert_eq!(ticket.phase(),ReleasePhase::Prepared);ticket.commit().unwrap();ticket.release().unwrap();assert_eq!(peek(&actor),format!("{address}keptv2"));assert_eq!(service.io_stats().unwrap().sockets,1);
 assert!(service.owner.terminate_child(parent.id(),spec,kind).unwrap());
 wait(&service,||service.owner.child_status(parent.id(),spec,kind).unwrap().is_none()&&service.io_stats().unwrap().sockets==0);
 let mut administrative=service.owner.config.frame.clone();let request_budget=administrative.shared.as_ref().unwrap().fork_service(false);administrative.shared=Some(request_budget.clone());
 let replacement=service.owner.restart_child(parent.id(),spec,kind,administrative).unwrap();service.cancel_request(&request_budget);
 let restarted=ready(&service,parent.id(),spec,kind);assert_eq!(restarted.id(),replacement);assert_ne!(actor.id(),replacement);assert_eq!(lock(&restarted.state).core.code_image().version,2);assert_eq!(peek(&restarted),format!("{address}keptv2"));
 service.owner.unsupervise(parent.id(),spec,kind).unwrap();wait(&service,||service.io_stats().unwrap().sockets==0);
 service.shutdown();vm.shutdown();drop(std::net::TcpListener::bind(address).unwrap());
}

fn reference_http_recovers_workers(_native:bool){
 use std::io::{Read,Write};
 let source=include_str!("../../../examples/http-service/main.cer");
 let linked=celc_project::link_standard_imports(celc_parser::parse(source).unwrap()).unwrap();
 let ast=celc_actor::local_actor::prepare(&linked).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,image).unwrap());
 let policy=ServicePolicy{control_handlers:[(catalog.plans()["Server"].contract().actor_type_id,1),(catalog.plans()["Worker"].contract().actor_type_id,1)].into_iter().collect(),request_timeout:Duration::from_secs(2)};
 let mut vm=Vm::new(1,256).unwrap();let service=Service::attach_local(&vm,Config{max_actors:16,service:Some(policy),..Default::default()},catalog.clone(),16,Some(Default::default())).unwrap();
 let probe=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=probe.local_addr().unwrap().to_string();drop(probe);
 let server=service.spawn(catalog.plans()["Server"].clone(),catalog.image(),8).unwrap();
 let running=server.try_call(1,vec![Value::Text(address.clone()),Value::Bool(false),Value::Text(String::new()),Value::Text(String::new()),Value::U64(2),Value::U64(5000),Value::U64(1000),Value::Text(String::new()),Value::Text(String::new())]).unwrap();
 let kind=catalog.plans()["Worker"].contract().actor_type_id;
 wait(&service,||{service.owner.directory.snapshot_values().iter().filter(|actor|actor.actor_type==kind&&actor.is_ready()).count()==2&&service.io_stats().unwrap().sockets>=1});
 fn request(address:&str,method:&str,target:&str,body:&str)->String{
  let mut socket=std::net::TcpStream::connect(address).unwrap();socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
  write!(socket,"{method} {target} HTTP/1.1\r\nHost: recovery\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
  let mut reply=String::new();socket.read_to_string(&mut reply).unwrap();assert!(reply.starts_with("HTTP/1.1 200"),"{reply}");reply
 }
 assert!(request(&address,"PUT","/record",r#"{"value":"survives-worker-exit"}"#).contains("survives-worker-exit"));
 wait(&service,||service.io_stats().unwrap().sockets==1);
 let mut partial=std::net::TcpStream::connect(&address).unwrap();partial.set_read_timeout(Some(Duration::from_secs(3))).unwrap();partial.write_all(b"POST /echo HTTP/1.1\r\nHost: recovery\r\nContent-Length: 100\r\n\r\nx").unwrap();
 wait(&service,||service.io_stats().unwrap().sockets==2);
 let old=service.owner.directory.snapshot_values().iter().filter(|actor|actor.actor_type==kind&&actor.is_ready()).map(|actor|actor.id()).collect::<Vec<_>>();assert_eq!(old.len(),2);
 let mut cause=service.owner.config.frame.clone();let budget=cause.shared.as_ref().unwrap().fork_service(false);budget.fail(Fault::OutputExceeded);cause.shared=Some(budget);
 for id in &old{service.owner.exit_actor(*id,kind,"injected worker execution failure",cause.clone()).unwrap();}
 wait(&service,||{service.owner.directory.snapshot_values().iter().filter(|actor|actor.actor_type==kind&&!old.contains(&actor.id())&&actor.is_ready()).count()==2});
 let mut byte=[0;1];match partial.read(&mut byte){Ok(0)=>{},Err(e)if matches!(e.kind(),std::io::ErrorKind::ConnectionReset|std::io::ErrorKind::ConnectionAborted)=>{},other=>panic!("old half-body connection survived exit: {other:?}")}
 assert!(request(&address,"GET","/record","").contains("survives-worker-exit"));assert!(request(&address,"GET","/health","").contains("true"));assert_eq!(service.lifecycle_stats().restarts,2);
 assert!(request(&address,"POST","/shutdown","").contains("shutting down"));
 let wire=running.receiver().recv_timeout(Duration::from_secs(3)).unwrap().unwrap();let shape=catalog.plans()["Server"].contract().handlers[0].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap(),Value::Ok(Box::new(Value::U64(0))));
 wait(&service,||service.io_stats().unwrap().sockets==0&&service.lifecycle_stats().children==0&&service.wait_stats().registered==0);
 service.shutdown();vm.shutdown();drop(std::net::TcpListener::bind(address).unwrap());
}
#[test]
fn frozen_recovery_reference_http_preserves_record_after_both_worker_exits(){reference_http_recovers_workers(false);}

fn grouped_restart(strategy:RestartStrategy){
 let catalog=catalog(1);let kind=catalog.plans()["Resource"].contract().actor_type_id;
 let mut vm=Vm::new(1,64).unwrap();let service=Service::attach_local(&vm,Config{max_actors:16,service:Some(ServicePolicy{control_handlers:Default::default(),request_timeout:Duration::from_secs(1)}),..Default::default()},catalog.clone(),8,Some(Default::default())).unwrap();
 let parent=service.spawn(catalog.plans()["Root"].clone(),catalog.image(),8).unwrap();service.owner.configure_supervision(parent.id(),strategy,8,10000).unwrap();
 let mut children=vec![];let mut addresses=vec![];let mut originals=vec![];
 for _ in 0..3{
  let probe=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=probe.local_addr().unwrap().to_string();drop(probe);
  let spec=service.owner.supervise_start(parent.id(),catalog.plans()["Resource"].clone(),catalog.image(),8,RestartPolicy::Transient,8,10000,1,vec![Value::Text(address.clone())],1000,service.owner.config.frame.clone()).unwrap();
  let actor=ready(&service,parent.id(),spec,kind);assert_eq!(peek(&actor),format!("{address}keptv1"));children.push(spec);addresses.push(address);originals.push(actor);
 }
 let mut fault=service.owner.config.frame.clone();let budget=fault.shared.as_ref().unwrap().fork_service(false);budget.fail(Fault::OutputExceeded);fault.shared=Some(budget);
 service.owner.exit_actor(originals[1].id(),kind,"group member failed",fault).unwrap();
 let first=if strategy==RestartStrategy::OneForAll{0}else{1};
 wait(&service,||children.iter().enumerate().all(|(index,spec)|service.owner.poll_child_ready(parent.id(),*spec,kind).is_ok_and(|r|r.is_ok_and(|id|id.is_some_and(|id|if index<first{id==originals[index].id()}else{id!=originals[index].id()})))));
 for(index,spec)in children.iter().enumerate(){let actor=ready(&service,parent.id(),*spec,kind);assert_eq!(peek(&actor),format!("{}keptv1",addresses[index]));}
 assert_eq!(service.lifecycle_stats().restarts,(3-first)as u64);assert_eq!(service.io_stats().unwrap().sockets,3);
 for spec in children{service.owner.unsupervise(parent.id(),spec,kind).unwrap();}wait(&service,||service.io_stats().unwrap().sockets==0);
 service.shutdown();vm.shutdown();for address in addresses{drop(std::net::TcpListener::bind(address).unwrap());}
}
#[test]fn frozen_recovery_one_for_all_retires_all_sibling_resources_before_startup(){grouped_restart(RestartStrategy::OneForAll);}
#[test]fn frozen_recovery_rest_for_one_preserves_prefix_and_retires_tail_resources(){grouped_restart(RestartStrategy::RestForOne);}

#[test]
fn shared_is_rejected_at_compile_and_plan_load_entry_points(){
 let user_source="actor Bad{on Create()->Result<bool,String>{c:Shared<u64>=shared_new(1)?;return Ok(true);}}";
 let parsed=celc_parser::parse(user_source).unwrap();
 let compile_err=celc_actor::local_actor::prepare(&parsed).err().expect("Shared<T> must be rejected at compile entry");
 assert!(compile_err.0.contains("Shared<T> is disabled"),"unexpected compile error: {}",compile_err.0);

 let forged_source="actor __cel_shared_actor_forged{on Ping()->u64{return 1;}}";
 let forged_program=celc_parser::parse(forged_source).unwrap();
 let load_err=Plan::compile(&forged_program,"__cel_shared_actor_forged",1).err().expect("forged __cel_shared_* actor must be rejected at load entry");
 assert!(format!("{load_err:?}").contains("Shared<T> is disabled"),"unexpected load error: {load_err:?}");
}

#[test]
fn leaderboard_table_update_never_acquires_unrelated_player_actor_lock(){
 let source=r#"
 actor Leaderboard{
  state{table:u64=0;}
  on Init()->Result<u64,String>{
   t=std::table::new(16,65536)?;
   assert(std::table::put(t,<<1>>,<<"init">>)?) ;
   state.table=t;
   return Ok(t);
  }
  on Publish(snapshot:Binary)->Result<bool,String>{
   return std::table::put(state.table,<<1>>,snapshot);
  }
 }
 actor Player{
  on ReadBoard(table:u64)->Result<u64,String>{
   case std::table::get(table,<<1>>)? of
    Some(bytes) -> begin return Ok(len(bytes)); end;
    None -> begin return Err("missing snapshot"); end
   end
  }
 }
 "#;
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},Arc::clone(&catalog),32,None).unwrap();
 let board=service.spawn(catalog.plans()["Leaderboard"].clone(),Arc::clone(&image),32).unwrap();
 let player=service.spawn(catalog.plans()["Player"].clone(),Arc::clone(&image),32).unwrap();
 let unrelated=service.spawn(catalog.plans()["Player"].clone(),Arc::clone(&image),32).unwrap();

 let init=board.try_call(1,vec![]).unwrap();
 let wire=init.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 let shape=catalog.plans()["Leaderboard"].contract().handlers[0].output.clone().unwrap();
 let Value::Ok(table_val)=celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap() else{panic!("init table failed")};
 let Value::U64(table_id)=*table_val else{panic!("expected table id")};

 // Deliberately hold an unrelated Player Actor's execution lock throughout
 // repeated leaderboard snapshot updates and active player reads. With
 // Shared GC removed, neither table updates nor reads touch this lock.
 let held_unrelated_guard=lock(&unrelated.state);
 let mut latencies_us=Vec::with_capacity(64);
 for round in 0..64u64{
  let snapshot=vec![(round%251) as u8;256];
  let pub_call=board.try_call(2,vec![Value::Bytes(snapshot.into())]).unwrap();
  pub_call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
  let start=Instant::now();
  let read_call=player.try_call(1,vec![Value::U64(table_id)]).unwrap();
  let reply=read_call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
  latencies_us.push(start.elapsed().as_micros() as u64);
  let rshape=catalog.plans()["Player"].contract().handlers[0].output.clone().unwrap();
  assert_eq!(celc_actor::nested_contract::decode_typed(&rshape,&reply).unwrap(),Value::Ok(Box::new(Value::U64(256))));
 }
 drop(held_unrelated_guard);
 latencies_us.sort_unstable();
 let p99=latencies_us[(latencies_us.len()*99)/100];
 assert!(p99<50_000,"player p99 latency unexpectedly high: {p99}us");
 service.shutdown();vm.shutdown();
}

#[test]
fn one_vm_allows_only_one_actor_system_and_preserves_vm_instance_identity(){
 let mut vm1=Vm::new(1,32).unwrap();
 let service1=Service::attach(&vm1,Config::default()).unwrap();
 assert_eq!(service1.domain(),vm1.instance_id());
 assert!(matches!(Service::attach(&vm1,Config::default()),Err(Error::Runtime(cel_runtime::RuntimeError::ActorSystemAlreadyAttached))));
 let mut vm2=Vm::new(1,32).unwrap();
 let service2=Service::attach(&vm2,Config::default()).unwrap();
 assert_ne!(service1.domain(),service2.domain());
 service1.shutdown();service2.shutdown();vm1.shutdown();vm2.shutdown();
}

#[test]
fn lock_free_direct_send_never_blocks_on_busy_target_actor_and_delivers_all_messages(){
 let source="actor Accum{state{total:u64=0;}on Add(v:u64){state.total+=v;}on Read()->u64{return state.total;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,128).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:1024,..Default::default()},Arc::clone(&catalog),0,None).unwrap();
 let target=service.spawn(catalog.plans()["Accum"].clone(),Arc::clone(&image),0).unwrap();

 // Hold the target Actor's execution lock while pushing 1,000 fire-and-forget
 // direct messages. Because MpscInbox::push is wait-free, this never blocks.
 let held_target_lock=lock(&target.state);
 for i in 1..=1000u64{
  target.try_send_direct(1,crate::owned_async::DirectArgs::One(Value::U64(i)),None).unwrap();
 }
 drop(held_target_lock);

 let until=Instant::now()+Duration::from_secs(5);
 while target.pending()>0{
  assert!(Instant::now()<until,"direct inbox did not drain");
  std::thread::sleep(Duration::from_millis(2));
 }
 let read=target.try_call(2,vec![]).unwrap();
 let wire=read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 let shape=catalog.plans()["Accum"].contract().handlers[1].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap(),Value::U64(500_500));
 service.shutdown();vm.shutdown();
}

#[test]
fn spawn_ten_thousand_actors_beyond_old_128_and_4096_caps(){
 assert!(std::mem::size_of::<ScheduledActor>()<=1024,"expected slim ScheduledActor, got {} bytes",std::mem::size_of::<ScheduledActor>());
 let source="actor Leaf{state{v:u64=0;}on Set(x:u64){state.v=x;}on Get()->u64{return state.v;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,128).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:100_000,..Default::default()},Arc::clone(&catalog),0,None).unwrap();
 let plan=catalog.plans()["Leaf"].clone();
 let mut last=None;
 for i in 0..10_000u64{
  let actor=service.spawn(Arc::clone(&plan),Arc::clone(&image),0).unwrap();
  if i==9_999{last=Some(actor);}
 }
 let last=last.unwrap();
 last.try_send_direct(1,crate::owned_async::DirectArgs::One(Value::U64(12345)),None).unwrap();
 let until=Instant::now()+Duration::from_secs(5);
 while last.pending()>0{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
 let read=last.try_call(2,vec![]).unwrap();
 let wire=read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 let shape=plan.contract().handlers[1].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap(),Value::U64(12345));
 service.shutdown();vm.shutdown();
}

#[test]
fn local_zero_copy_call_passes_binary_value_directly_and_validates_shape(){
 let source="actor Echo{on Bounce(data:Binary)->Binary{return data;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(1,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},Arc::clone(&catalog),16,None).unwrap();
 let echo=service.spawn(catalog.plans()["Echo"].clone(),Arc::clone(&image),16).unwrap();

 // Type mismatch rejected by zero-alloc validate_local_value without wire encoding.
 let bad=service.owner.admit_local(echo.id(),echo.actor_type,1,vec![Value::U64(7)],Options::default());
 assert!(bad.is_err(),"expected type mismatch rejection");

 // 64 KiB Binary round-trips directly as `Value::Bytes` without WireValue encode/decode.
 let payload=(0..65536usize).map(|i|(i%251) as u8).collect::<Vec<u8>>();
 let call=service.owner.admit_local(echo.id(),echo.actor_type,1,vec![Value::Bytes(payload.clone().into())],Options::default()).unwrap();
 let reply=call.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 assert_eq!(reply,Some(Value::Bytes(payload.into())));
 service.shutdown();vm.shutdown();
}

#[test]
fn mutual_concurrent_direct_requests_never_deadlock_workers(){
 // Regression for P0 ABBA deadlock: Actor A holds A.state while issuing
 // `request(B, ...)` and Actor B simultaneously holds B.state while issuing
 // `request(A, ...)` — without even calling `receive`. On contention, direct
 // request falls back to the local_actor Driver so neither worker blocks.
 let source=r#"
 actor Peer {
  state { hits: u64 = 0; }
  on Echo(v: u64) -> u64 {
   state.hits += 1;
   return v + 1;
  }
  on BlastRequests(peer: ActorRef<Peer>, rounds: u64) -> u64 {
   i: u64 = 0;
   while i < rounds {
    _p = request(peer, Peer::Echo(i));
    i += 1;
   }
   return rounds;
  }
  on Hits() -> u64 { return state.hits; }
 }
 "#;
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},Arc::clone(&catalog),1024,None).unwrap();
 let a=service.spawn(catalog.plans()["Peer"].clone(),Arc::clone(&image),1024).unwrap();
 let b=service.spawn(catalog.plans()["Peer"].clone(),Arc::clone(&image),1024).unwrap();
 let domain=vm.instance_id();
 let rounds=200u64;
 let ref_a=Value::Record(vec![Value::U64(domain),Value::U64(a.id())]);
 let ref_b=Value::Record(vec![Value::U64(domain),Value::U64(b.id())]);
 let call_a=a.try_call(2,vec![ref_b,Value::U64(rounds)]).unwrap();
 let call_b=b.try_call(2,vec![ref_a,Value::U64(rounds)]).unwrap();
 let wire_a=call_a.receiver().recv_timeout(Duration::from_secs(10)).expect("actor A deadlocked").unwrap();
 let wire_b=call_b.receiver().recv_timeout(Duration::from_secs(10)).expect("actor B deadlocked").unwrap();
 let shape_blast=catalog.plans()["Peer"].contract().handlers[1].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape_blast,&wire_a).unwrap(),Value::U64(rounds));
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape_blast,&wire_b).unwrap(),Value::U64(rounds));
 // Poll until all 200 Echo requests sent by each peer have been processed.
 let shape_hits=catalog.plans()["Peer"].contract().handlers[2].output.clone().unwrap();
 let deadline=Instant::now()+Duration::from_secs(5);
 for peer in [&a,&b]{
  loop{
   let c=peer.try_call(3,vec![]).unwrap();
   let w=c.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
   if celc_actor::nested_contract::decode_typed(&shape_hits,&w).unwrap()==Value::U64(rounds){break;}
   assert!(Instant::now()<deadline,"peer did not drain mutual Echo requests");
   std::thread::sleep(Duration::from_millis(2));
  }
 }
 service.shutdown();vm.shutdown();
}

#[test]
fn direct_receive_timeout_wakes_without_reply_or_subsequent_messages(){
 // Regression for P1: direct_receive timer expiry must wake the waiting Actor
 // even when the target never replies and no other message arrives.
 let source=r#"
 actor Slow {
  on Hold() -> u64 {
   std::time::sleep_ms(2000);
   return 42;
  }
 }
 actor Caller {
  on WaitTimeout(target: ActorRef<Slow>) -> Result<u64, String> {
   pending = request(target, Slow::Hold());
   case receive(pending, Slow::Hold, 30)? of
    Some(v) -> begin return Ok(v); end;
    None -> begin return Ok(0); end
   end
  }
 }
 "#;
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,tick:Duration::from_millis(5),..Default::default()},Arc::clone(&catalog),16,None).unwrap();
 let slow=service.spawn(catalog.plans()["Slow"].clone(),Arc::clone(&image),16).unwrap();
 let caller=service.spawn(catalog.plans()["Caller"].clone(),Arc::clone(&image),16).unwrap();
 let tref=Value::Record(vec![Value::U64(vm.instance_id()),Value::U64(slow.id())]);
 let start=Instant::now();
 let call=caller.try_call(1,vec![tref]).unwrap();
 let wire=call.receiver().recv_timeout(Duration::from_millis(800)).expect("direct_receive failed to wake on timeout").unwrap();
 let elapsed=start.elapsed();
 assert!(elapsed<Duration::from_millis(800),"direct_receive woke too late: {elapsed:?}");
 let shape=catalog.plans()["Caller"].contract().handlers[0].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap(),Value::Ok(Box::new(Value::U64(0))));
 service.shutdown();vm.shutdown();
}

#[test]
fn fast_burst_yielding_across_slices_commits_state_without_panic(){
 // Regression for P1: a fire-and-forget direct send entering `FastBurst` that
 // exceeds a single slice budget yields to `self.current` with `original: None`.
 // Flushing `hot_state` at slice end must refresh `active.(revision, original)`
 // so completing on a later slice commits cleanly without panicking.
 let source=r#"
 actor HeavySink {
  state { total: u64 = 0; }
  on Work(iters: u64) {
   i: u64 = 0;
   acc: u64 = 0;
   while i < iters {
    acc += 1;
    i += 1;
   }
   state.total += acc;
  }
  on Read() -> u64 { return state.total; }
 }
 "#;
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 // Small quantum (16 steps) guarantees `Work(2000)` yields across many slices.
 let mut vm=Vm::new(1,16).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},Arc::clone(&catalog),0,None).unwrap();
 let sink=service.spawn(catalog.plans()["HeavySink"].clone(),Arc::clone(&image),0).unwrap();
 // Push a short send (updates hot_state), then a heavy yielding send, then another short send.
 sink.try_send_direct(1,crate::owned_async::DirectArgs::One(Value::U64(5)),None).unwrap();
 sink.try_send_direct(1,crate::owned_async::DirectArgs::One(Value::U64(2000)),None).unwrap();
 sink.try_send_direct(1,crate::owned_async::DirectArgs::One(Value::U64(7)),None).unwrap();
 let until=Instant::now()+Duration::from_secs(5);
 while sink.pending()>0{
  assert!(Instant::now()<until,"HeavySink stalled across slices");
  std::thread::sleep(Duration::from_millis(2));
 }
 let read=sink.try_call(2,vec![]).unwrap();
 let wire=read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
 let shape=catalog.plans()["HeavySink"].contract().handlers[1].output.clone().unwrap();
 assert_eq!(celc_actor::nested_contract::decode_typed(&shape,&wire).unwrap(),Value::U64(2012));
 service.shutdown();vm.shutdown();
}




#[test]
fn mailbox_quota_mixes_direct_and_ordinary_messages_without_over_admission(){
 let source="actor Accum{state{total:u64=0;}on Hold()->u64{std::time::sleep_ms(2000);return state.total;}on Add(v:u64){state.total+=v;}on Read()->u64{return state.total;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,128).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},Arc::clone(&catalog),3,None).unwrap();
 let target=service.spawn(catalog.plans()["Accum"].clone(),image,3).unwrap();
 let held=target.try_call(1,vec![]).unwrap();
 let deadline=Instant::now()+Duration::from_secs(1);
 while lock(&target.state).wait.is_none(){assert!(Instant::now()<deadline);std::thread::yield_now();}
 target.try_send_direct(2,crate::owned_async::DirectArgs::One(Value::U64(7)),None).unwrap();
 let read=target.try_call(3,vec![]).unwrap();
 assert_eq!(target.pending(),3);
 assert!(target.try_send_direct(2,crate::owned_async::DirectArgs::One(Value::U64(99)),None).is_err());
 assert!(target.try_call(3,vec![]).is_err());
 held.cancel();
 assert!(held.receiver().recv_timeout(Duration::from_secs(2)).unwrap().is_err());
 assert_eq!(read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(7));
 let deadline=Instant::now()+Duration::from_secs(1);
 while target.pending()!=0{assert!(Instant::now()<deadline);std::thread::yield_now();}
 let read=target.try_call(3,vec![]).unwrap();
 assert_eq!(read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(7));
 service.shutdown();vm.shutdown();
}

#[test]
fn actor_exit_events_retire_once_and_preserve_live_directory_entries(){
 let mut vm=Vm::new(2,32).unwrap();
 let service=Service::attach(&vm,Config{max_actors:128,..Default::default()}).unwrap();
 let plan=Arc::new(Plan::compile(&celc_parser::parse("actor Root{on Ping()->u64{return 1;}}").unwrap(),"Root",1).unwrap());
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let actors=(0..64).map(|_|service.spawn(plan.clone(),image.clone(),8).unwrap()).collect::<Vec<_>>();
 assert!(lock(&service.owner.exits).is_empty());
 for actor in actors.iter().step_by(2){
  assert!(service.stop(actor.id()));
  actor.stop_with_reason(ExitReason::Shutdown);
 }
 assert_eq!(lock(&service.owner.exits).len(),32);
 service.maintain();
 assert_eq!(service.lifecycle_stats().actors,32);
 assert!(lock(&service.owner.exits).is_empty());
 for (i,actor) in actors.iter().enumerate(){
  assert_eq!(service.owner.directory.get(actor.id()).is_some(),i%2==1);
 }
 service.maintain();
 assert_eq!(service.lifecycle_stats().actors,32);
 service.shutdown();vm.shutdown();
}

#[test]
fn fused_send_final_wake_drains_after_the_receiver_goes_idle() {
 let source="actor Accum{state{total:u64=0;}on Add(v:u64){state.total+=v;}on Read()->u64{return state.total;}}";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&ast,Arc::clone(&image)).unwrap());
 let mut vm=Vm::new(2,128).unwrap();
 let service=Service::attach_local(&vm,Config::default(),Arc::clone(&catalog),0,None).unwrap();
 let plan=catalog.plans()["Accum"].clone();
 let target=service.spawn(plan.clone(),image,0).unwrap();
 let mut route=BoundSend{target:Arc::clone(&target),ticket:target.env.gate.try_fast_ticket().unwrap(),handler:1,pending:0,value:0,first:true,chain:true,congested:false};
 use crate::owned_async::ScalarSendRoute;
 let idle=||{
  let until=Instant::now()+Duration::from_secs(5);
  while target.pending()!=0||target.scheduled_atomic.load(Ordering::Acquire){
   assert!(Instant::now()<until,"receiver did not become idle");
   std::thread::yield_now();
  }
 };
 route.send(7).unwrap();
 idle();
 route.send(9).unwrap();
 assert_eq!(route.pending,1);
 assert!(!target.scheduled_atomic.load(Ordering::Acquire));
 drop(route);
 // A query could wake a stranded mailbox, so prove it drains before querying.
 idle();
 let read=target.try_call(2,vec![]).unwrap();
 assert_eq!(read.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(16));
 service.shutdown();vm.shutdown();
}

#[test]
fn ordered_host_markers_preserve_unlinked_prefix_multiple_cuts_and_cancel(){
 let ast=celc_parser::parse("actor Room{state{n:u64=0;}on Block(){std::time::sleep_ms(60000);}on Add(v:u64){state.n+=v;}on Read()->u64{return state.n;}}").unwrap();
 let prepared=celc_actor::local_actor::prepare(&ast).unwrap();
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let catalog=Arc::new(Catalog::compile(&prepared,image.clone()).unwrap());
 let mut vm=Vm::new(2,32).unwrap();
 let service=Service::attach_local(&vm,Config::default(),catalog.clone(),0,None).unwrap();
 let room=service.spawn(catalog.plans()["Room"].clone(),image,0).unwrap();
 let block=room.try_call(1,vec![]).unwrap();
 wait(&service,||service.wait_stats().pending>0);
 let (entered,seen)=mpsc::channel();
 let (release,continue_link)=mpsc::channel();
 let receiver=Arc::clone(&room);
 let thread=std::thread::spawn(move||{
  receiver.direct_inbox.push_paused_chain_for_test(std::iter::once(Ingress::Send(DirectMessage{
   handler:2,arguments:crate::owned_async::DirectArgs::One(Value::U64(2)),extra:None,
  })),||{
   entered.send(()).unwrap();continue_link.recv_timeout(Duration::from_secs(3)).unwrap();
  }).unwrap();
  receiver.schedule_atomic();
 });
 seen.recv_timeout(Duration::from_secs(2)).unwrap();
 let (admitted,result)=mpsc::channel();
 let caller=Arc::clone(&room);
 let call_thread=std::thread::spawn(move||{
  let call=caller.try_call(3,vec![]).unwrap();
  admitted.send(call).unwrap();
 });
 // The call must return while the earlier producer is still paused after head exchange.
 let first=result.recv_timeout(Duration::from_secs(1)).unwrap();
 assert!(matches!(first.receiver().try_recv(),Err(mpsc::TryRecvError::Empty)));
 room.try_send_direct(2,crate::owned_async::DirectArgs::One(Value::U64(4)),None).unwrap();
 let cancelled=room.try_call(2,vec![Value::U64(999)]).unwrap();
 room.try_send_direct(2,crate::owned_async::DirectArgs::One(Value::U64(8)),None).unwrap();
 let second=room.try_call(3,vec![]).unwrap();
 cancelled.cancel();
 assert_eq!(cancelled.receiver().try_recv().unwrap(),Err(Fault::Cancelled));
 release.send(()).unwrap();thread.join().unwrap();call_thread.join().unwrap();
 block.cancel();
 assert_eq!(first.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(2));
 assert_eq!(second.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(14));
 assert_eq!(room.try_call(3,vec![]).unwrap().receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(14));
 service.shutdown();vm.shutdown();
}

#[test]
fn child_shutdown_ms_drains_inflight_and_kills_on_timeout(){
 let source="
  actor Parent { on Ping()->u64 { return 1; } }
  actor Worker {
   on Work(ms:u64)->u64 { std::time::sleep_ms(ms); return 42; }
  }
 ";
 let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
 let catalog=Arc::new(Catalog::compile(&ast,Arc::new(CodeImage::new(1,[7;32],1,()))).unwrap());
 let mut vm=Vm::new(2,64).unwrap();
 let service=Service::attach_local(&vm,Config{max_actors:16,..Default::default()},catalog.clone(),8,Some(Default::default())).unwrap();
 let parent=service.spawn(catalog.plans()["Parent"].clone(),catalog.image(),8).unwrap();
 let worker_plan=catalog.plans()["Worker"].clone();
 let kind=worker_plan.contract().actor_type_id;

 // 1. Graceful drain: in-flight Work(40ms) finishes, new call is rejected, then child closes.
 let spec1=service.owner.supervise(parent.id(),worker_plan.clone(),catalog.image(),8,RestartPolicy::Temporary,3,5000,Options::default()).unwrap();
 let child1_id=service.owner.child(parent.id(),spec1,kind).unwrap();
 let child1=service.owner.directory.get(child1_id).unwrap();
 let inflight=child1.try_call(1,vec![Value::U64(40)]).unwrap();
 std::thread::sleep(Duration::from_millis(5));
 assert!(service.owner.terminate_child(parent.id(),spec1,kind).unwrap());
 // New requests are immediately rejected while draining.
 assert!(child1.try_call(1,vec![Value::U64(1)]).is_err());
 // In-flight handler completes cleanly.
 assert_eq!(inflight.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),WireValue::U64(42));
 wait(&service,||child1.is_closed());
 assert_eq!(child1.exit_reason(),Some(ExitReason::Shutdown));

 // 2. Timeout brutal kill: Work(5000ms) with shutdown_ms=40ms is force-killed quickly.
 let spec2=service.owner.supervise(parent.id(),worker_plan.clone(),catalog.image(),8,RestartPolicy::Temporary,3,5000,Options::default()).unwrap();
 service.owner.set_child_shutdown(parent.id(),spec2,kind,40).unwrap();
 let child2_id=service.owner.child(parent.id(),spec2,kind).unwrap();
 let child2=service.owner.directory.get(child2_id).unwrap();
 let slow=child2.try_call(1,vec![Value::U64(5000)]).unwrap();
 std::thread::sleep(Duration::from_millis(5));
 let started=Instant::now();
 assert!(service.owner.terminate_child(parent.id(),spec2,kind).unwrap());
 assert!(!child2.is_closed());
 wait(&service,||{service.owner.reap_stopped();child2.is_closed()});
 assert!(started.elapsed()<Duration::from_secs(2),"child2 was not force-killed on shutdown_ms timeout");
 assert_eq!(child2.exit_reason(),Some(ExitReason::Shutdown));
 assert!(slow.receiver().recv_timeout(Duration::from_secs(1)).unwrap().is_err());

 // 3. Brutal kill (shutdown_ms = 0): closes immediately.
 let spec3=service.owner.supervise(parent.id(),worker_plan,catalog.image(),8,RestartPolicy::Temporary,3,5000,Options::default()).unwrap();
 service.owner.set_child_shutdown(parent.id(),spec3,kind,0).unwrap();
 let child3_id=service.owner.child(parent.id(),spec3,kind).unwrap();
 let child3=service.owner.directory.get(child3_id).unwrap();
 let _slow3=child3.try_call(1,vec![Value::U64(5000)]).unwrap();
 std::thread::sleep(Duration::from_millis(5));
 assert!(service.owner.terminate_child(parent.id(),spec3,kind).unwrap());
 assert!(child3.is_closed());
 assert_eq!(child3.exit_reason(),Some(ExitReason::Shutdown));

 service.shutdown();vm.shutdown();
}
