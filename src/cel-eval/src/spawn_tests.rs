use super::*;
use std::{net::{TcpListener,TcpStream},thread,time::{Duration,Instant}};
use ed25519_dalek::SigningKey;
use cel_distributed::{NodeId,node::{NodeIdentity,NodeName},manager::PeerLease,
 cookie::Cookie,transport::{PeerConnection,PeerOptions,TransportPolicy},rpc::{Endpoint,Answer,Binding,Pending,SpawnCall}};
use cel_mailbox::Reference;
use celc_mir::sum_layout::Value;
const TIME:Duration=Duration::from_secs(4);
const PUBLISH_OLD:&str=r#"actor Counter{state{total:i64=0 label:String="kept"}
 on Add(value:i64)->i64{state.total+=value;return state.total;}
 on Total()->i64{return state.total;}}"#;
fn publication_package(source:&str,counter:u64)->(Vec<u8>,HashMap<String,VerifyingKey>){
 signed_publication_package(source,counter,b"CEL-SOURCE-SPAWN-1\ncounter|src/counter.cer|Counter|1|Add,Total|no-io|-\n")
}
fn signed_publication_package(source:&str,counter:u64,descriptor:&[u8])->(Vec<u8>,HashMap<String,VerifyingKey>){
 let key=SigningKey::from_bytes(&[82;32]);
 let entries=build_bytecode_bundle_entries(&[("src/counter.cer",source)],Some(descriptor)).unwrap();
 let bundle=cel_arb::Bundle{manifest:b"publication fixture".to_vec(),target:TARGET.into(),abi_major:ABI_MAJOR,entries};
 (cel_arb::sign(&bundle,&key,"publisher",counter).unwrap(),HashMap::from([("publisher".into(),key.verifying_key())]))
}
fn publication_source()->String{PUBLISH_OLD.replace("state.total+=value;","state.total+=value+100;").replace("label:String=\"kept\"","label:String=\"changed\" added:String=\"new field\"")}
#[test]
fn coordinated_release_signed_agent_drains_then_prepares_and_retries_without_replay(){
 use crate::{release_agent::ReleaseAgent,resident::{CohortMember,PublicationGroup}};
 use cel_distributed::release::{Action,Command,Phase};
 let(a,b)=endpoints();let node=b.handle();let coordinator=a.handle();node.allow_release_coordinator(coordinator.local().name.clone(),true).unwrap();
 let plan=resident::Plan::compile(PUBLISH_OLD,"Counter",resident::Config{attached_node:true,..Default::default()}).unwrap();let contract=plan.contract();
 node.publish("counter",contract.actor_type_id,contract.version,contract.directory_hash,BTreeSet::from([1,2])).unwrap();
 let mut session=plan.start().unwrap();session.attach_node(node.clone()).unwrap();assert_eq!(session.request("Add(5)").unwrap().outcome.reply,Some(Value::I64(5)));
 let(bytes,keys)=publication_package(&publication_source(),7);let candidate=session.prepare_signed_publication(&bytes,&keys,"counter",1).unwrap();let release=candidate.release_id();let root=session.scheduled_root();
 let mut agent=ReleaseAgent::new("deploy".into(),node,coordinator.local().clone(),vec![CohortMember{name:"one".into(),group:PublicationGroup::Session(session),candidate}]).ok().unwrap();
 let transaction=Reference::fresh().unwrap();
 let command=|action,scope:&str,agent:&mut ReleaseAgent|{
  let command=Command{transaction,release,action,drain_ms:if matches!(action,Action::Drain|Action::Prepare){50}else{0}};
  let pending=coordinator.release_command(&b.handle().local().name,scope,command,TIME).unwrap();let incoming=b.receive_timeout(TIME).unwrap().unwrap();
  let result=agent.handle(&incoming);let receipt=match result{Ok(reply)=>incoming.release_reply(reply),Err(reason)=>incoming.reject(reason)};
  receipt.map_err(|(error,_)|error).unwrap().wait(TIME).unwrap();answer(pending)
 };
 assert!(matches!(command(Action::Drain,"wrong-scope",&mut agent),Answer::Rejected(_)));
 assert!(matches!(command(Action::Drain,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Drained));
 assert!(root.try_call(1,vec![Value::I64(999)]).is_err());
 let continuation=root.try_call_continuation_with_options(1,vec![Value::I64(2)],Default::default()).unwrap();assert!(continuation.receiver().recv_timeout(TIME).unwrap().is_ok());
 assert!(matches!(command(Action::Prepare,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Prepared));
 thread::sleep(Duration::from_millis(60));agent.poll();assert_eq!(agent.phase(),Phase::Prepared);assert!(root.try_call(1,vec![Value::I64(999)]).is_err());
 assert!(matches!(command(Action::Prepare,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Prepared));
 assert!(matches!(command(Action::Commit,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Committed));let snapshot=root.snapshot();
 assert!(matches!(command(Action::Commit,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Committed));assert_eq!(root.snapshot(),snapshot);
 assert!(matches!(command(Action::Abort,"deploy",&mut agent),Answer::Rejected(_)));assert!(root.try_call(1,vec![Value::I64(999)]).is_err());
 assert!(matches!(command(Action::Release,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Released));
 assert!(matches!(command(Action::Release,"deploy",&mut agent),Answer::Release(reply) if reply.phase==Phase::Released));
 let mut groups=agent.into_groups().ok().unwrap();let PublicationGroup::Session(session)=&mut groups[0].1 else{unreachable!()};
 assert_eq!(session.request("Add(1)").unwrap().outcome.reply,Some(Value::I64(108)));
}
#[test]
fn signed_group_publication_updates_nested_actors_and_pool_spawn_catalog(){
 let manager=r#"actor Manager{state{target:Option<ActorRef<Counter>>=None}
 async on Add(value:i64)->i64{case clone(state.target) of
  Some(target) -> begin return await call(target,Counter::Add(value)); end;
  None -> begin target:ActorRef<Counter>=await spawn(Counter);state.target=Some(target);return await call(target,Counter::Add(value)); end end}
 async on Total()->i64{case clone(state.target) of Some(target) -> begin return await call(target,Counter::Total()); end; None -> begin return 0; end end}}
 "#;
 let old=format!("{PUBLISH_OLD}{manager}");let next=format!("{}{manager}",publication_source());
 let mut pool=resident::Plan::compile(&old,"Manager",resident::Config::default()).unwrap().start_pool().unwrap();
 let first=pool.spawn().unwrap();let second=pool.spawn().unwrap();
 let request=|pool:&mut resident::Pool,id,value|pool.request_values(id,1,vec![Value::I64(value)],Instant::now()+TIME).unwrap().outcome.reply;
 assert_eq!(request(&mut pool,first,5),Some(Value::I64(5)));assert_eq!(request(&mut pool,second,10),Some(Value::I64(10)));
 let descriptor=b"CEL-SOURCE-SPAWN-1\ncounter|src/counter.cer|Manager|4|Add,Total|no-io|-\n";
 let(bad,trusted)=signed_publication_package(&next.replace("label:String=\"changed\"","label:Binary=<<1>>"),7,descriptor);
 assert!(pool.prepare_signed_publication(&bad,&trusted,"counter",1).is_err());
 let(bytes,trusted)=signed_publication_package(&next,7,descriptor);
 let candidate=pool.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 let report=pool.publish_signed(candidate).unwrap();assert_eq!(report.actors,4);
 assert_eq!(request(&mut pool,first,7),Some(Value::I64(112)));assert_eq!(request(&mut pool,second,1),Some(Value::I64(111)));
 let third=pool.spawn().unwrap();assert_eq!(request(&mut pool,third,2),Some(Value::I64(102)));
}
#[test]
fn signed_group_publication_switches_every_factory_instance_and_future_spawns(){
 let(a,b)=endpoints();let node=b.handle();let mut host=Host::new(catalog());
 let first=found(create(&mut host,&a,&b,"worker",10,None));let second=found(create(&mut host,&a,&b,"worker",20,None));
 let other=found(create(&mut host,&a,&b,"other",30,None));
 assert_eq!(request(&mut host,&a,&b,&first,2,&[Value::U64(7)]),Value::U64(17));
 let reference=Reference::fresh().unwrap();let serial=u128::from(reference.parts()[2]);
 let payload=host.contract(first.address).unwrap().encode_message(2,serial,&[Value::U64(999)]).unwrap();
 let queued=a.handle().request(&first,reference,2,payload,TIME).unwrap();let incoming=b.receive_timeout(TIME).unwrap().unwrap();
 let(key,trusted,options)=package();let verified=cel_arb::verify(&key,&trusted,1).unwrap();let mut bundle=verified.bundle().clone();
 bundle.entries.get_mut("modules/worker.ccm").unwrap().bytes=encode_source_ccm2("src/worker.cer",&WORKER.replace("state.total+=value;","state.total+=value+100;")).unwrap().1;
 let bytes=cel_arb::sign(&bundle,&SigningKey::from_bytes(&[81;32]),"fixture",8).unwrap();
 let candidate=host.prepare_entry_publication(&bytes,&trusted,"worker",options.minimum_counter).unwrap();
 let report=host.publish_entry(candidate,&node).unwrap();assert_eq!(report.actors,2);assert_eq!(report.bindings.len(),2);
 assert!(!incoming.export_current());incoming.reject("schema changed").map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();assert!(matches!(answer(queued),Answer::Rejected(_)));
 let new_members=members(&a,&b,&host,"$spawn:worker");assert_eq!(new_members.len(),2);
 let fresh_first=new_members.iter().find(|binding|binding.address==first.address).unwrap();let fresh_second=new_members.iter().find(|binding|binding.address==second.address).unwrap();
 assert_eq!(request(&mut host,&a,&b,fresh_first,2,&[Value::U64(7)]),Value::U64(124));
 assert_eq!(request(&mut host,&a,&b,fresh_second,2,&[Value::U64(1)]),Value::U64(121));
 assert_eq!(request(&mut host,&a,&b,&other,2,&[Value::U64(1)]),Value::U64(31));
 assert!(host.stop(first.address,&node));
 let third=found(create(&mut host,&a,&b,"worker",40,None));assert_eq!(third.version,2);
 assert_eq!(request(&mut host,&a,&b,&third,2,&[Value::U64(1)]),Value::U64(141));
 host.shutdown(&node);
}
#[test]
fn signed_publication_resolves_permissions_after_handler_id_alignment(){
 let old=r#"actor Counter {
  Read(): i64 -> 1.
  Admin(): i64 -> 2.
  Init(): Result<bool,String> -> Ok(true).
 }"#;
 let next=r#"actor Counter version 2 {
  Admin(): i64 -> 20.
  Extra(): i64 -> 30.
  Init(): Result<bool,String> -> Ok(true).
  Read(): i64 -> 10.
 }"#;
 let plan=resident::Plan::compile(old,"Counter",resident::Config::default()).unwrap();
 let descriptor=b"CEL-SOURCE-SPAWN-1\ncounter|src/counter.cer|Counter|1|Read|no-io|Init\n";
 let (bytes,trusted)=signed_publication_package(next,7,descriptor);
 let candidate=plan.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 let entry=candidate.verified_entry();
 assert_eq!(entry.handlers,BTreeSet::from([1]));
 assert_eq!(entry.initializer,Some(3));
 assert_eq!(entry.contract().handlers.iter().find(|h|h.id==1).unwrap().name,"Read");
 assert_eq!(entry.contract().handlers.iter().find(|h|h.id==2).unwrap().name,"Admin");
 assert_eq!(entry.contract().handlers.iter().find(|h|h.id==4).unwrap().name,"Extra");
 let mut session=plan.start().unwrap();
 session.publish_signed(candidate).unwrap();
 assert_eq!(session.contract().directory_hash,entry.contract().directory_hash);
 // The installed factory entry uses the exact same image as the candidate,
 // allowing the next publication to compare its original image by identity.
 let next3=next.replace("version 2","version 3");
 let (bytes,trusted)=signed_publication_package(&next3,8,descriptor);
 let candidate=entry.plan.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 assert!(candidate.matches_plan(&entry.plan));
}
#[test]
fn signed_publication_verifies_before_atomic_local_state_cutover(){
 let mut session=resident::Plan::compile(PUBLISH_OLD,"Counter",resident::Config::default()).unwrap().start().unwrap();
 assert_eq!(session.request("Add(5)").unwrap().outcome.reply,Some(Value::I64(5)));
 let(bytes,trusted)=publication_package(&publication_source(),7);
 let mut tampered=bytes.clone();*tampered.last_mut().unwrap()^=1;
 assert!(session.prepare_signed_publication(&tampered,&trusted,"counter",1).is_err());
 assert!(session.prepare_signed_publication(&bytes,&HashMap::new(),"counter",1).is_err());
 assert!(session.prepare_signed_publication(&bytes,&trusted,"counter",8).is_err());
 let(bad,_)=publication_package(&publication_source().replace("label:String=\"changed\"","label:Binary=<<1>>"),7);
 assert!(session.prepare_signed_publication(&bad,&trusted,"counter",1).is_err());
 let candidate=session.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 let stale=session.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 let report=session.publish_signed(candidate).unwrap();assert_eq!(report.release_counter,7);assert_eq!(report.schema_version,2);assert_eq!(report.key_id,"publisher");
 assert!(session.publish_signed(stale).is_err());assert!(session.prepare_signed_publication(&bytes,&trusted,"counter",1).is_err());
 assert_eq!(session.request("Add(7)").unwrap().outcome.reply,Some(Value::I64(112)));
}
#[test]
fn signed_publication_switches_remote_directory_and_fences_queued_old_schema(){
 let(a,b)=endpoints();let node=b.handle();
 let config=resident::Config{attached_node:true,..Default::default()};
 let plan=resident::Plan::compile(PUBLISH_OLD,"Counter",config).unwrap();let contract=plan.contract();
 let address=node.publish("counter",contract.actor_type_id,contract.version,contract.directory_hash,BTreeSet::from([1,2])).unwrap();
 let mut session=plan.clone().start().unwrap();session.attach_node(node.clone()).unwrap();
 let old=found(answer(a.handle().lookup(&node.local().name,"counter",contract.actor_type_id,contract.version,contract.directory_hash,TIME).unwrap()));
 assert_eq!(session.request("Add(5)").unwrap().outcome.reply,Some(Value::I64(5)));
 let local=node.exported_bindings().into_iter().find(|binding|binding.address==address).unwrap();node.group_join_local("workers",&local).unwrap();
 let monitor=a.handle().monitor_remote(&old,TIME).unwrap();until(||monitor.acknowledged());
 let reference=Reference::fresh().unwrap();let serial=u128::from(reference.parts()[2]);
 let pending=a.handle().request(&old,reference,1,contract.encode_message(1,serial,&[Value::I64(999)]).unwrap(),TIME).unwrap();
 let queued=b.receive_timeout(TIME).unwrap().unwrap();assert!(queued.export_current());
 let(bytes,trusted)=publication_package(&publication_source(),7);
 let candidate=session.prepare_signed_publication(&bytes,&trusted,"counter",1).unwrap();
 let report=session.publish_export(candidate,&node,address).unwrap();let next=report.binding.unwrap();
 assert_eq!(next.address,old.address);assert_eq!(next.version,2);assert_ne!(next.directory,old.directory);
 assert!(!queued.export_current());queued.reject("schema changed").map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();
 assert!(matches!(answer(pending),Answer::Rejected(_)));
 assert!(matches!(answer(a.handle().lookup(&node.local().name,"counter",old.actor_type,old.version,old.directory,TIME).unwrap()),Answer::Rejected(_)));
 let fresh=found(answer(a.handle().lookup(&node.local().name,"counter",next.actor_type,next.version,next.directory,TIME).unwrap()));
 assert_eq!(fresh.address,old.address);
 let reference=Reference::fresh().unwrap();let serial=u128::from(reference.parts()[2]);
 let contract=session.contract();let pending=a.handle().request(&fresh,reference,1,contract.encode_message(1,serial,&[Value::I64(7)]).unwrap(),TIME).unwrap();
 let incoming=b.receive_timeout(TIME).unwrap().unwrap();assert!(incoming.export_current());
 let(id,_,args)=contract.decode_message(&incoming.payload).unwrap();
 let execution=session.request_values(id,args,incoming.deadline).unwrap();assert_eq!(execution.outcome.reply,Some(Value::I64(112)));
 incoming.reply(session.contract().encode_reply(1,serial,&celc_actor::nested_contract::TypedReply::Success(execution.outcome.reply)).unwrap()).map_err(|(e,_,_)|e).unwrap().wait(TIME).unwrap();
 assert!(matches!(answer(pending),Answer::Reply(_)));
 match answer(a.handle().remote_group_members(&node.local().name,"workers",next.actor_type,next.version,next.directory,TIME).unwrap()){
  Answer::Members(members)=>assert_eq!(members,vec![fresh]),other=>panic!("{other:?}"),
 }
 assert!(monitor.try_claim().unwrap().is_none());
}
const WORKER:&str=r#"
actor Worker {
 state { total:u64=0 }
 on Init(start:u64)->Result<bool,String> {
  warmup=remote_group_members(Worker,"a@localhost","warmup");
  state.total=start;return Ok(start!=999);
 }
 on Add(value:u64)->u64 { state.total+=value;return state.total; }
 on Total()->u64 {
  warmup=remote_group_members(Worker,"a@localhost","warmup");
  return state.total;
 }
}
"#;
fn package()->(Vec<u8>,HashMap<String,VerifyingKey>,Options){
 // Fixed key only signs this in-memory test fixture.
 let key=SigningKey::from_bytes(&[81;32]);
 let entries=build_bytecode_bundle_entries(&[("src/worker.cer",WORKER)],Some(b"CEL-SOURCE-SPAWN-1\nworker|src/worker.cer|Worker|2|Add,Total|no-io|Init\nother|src/worker.cer|Worker|2|Add,Total|no-io|Init\nplain|src/worker.cer|Worker|2|Add,Total|no-io|-\n")).unwrap();
 let bundle=cel_arb::Bundle{manifest:b"test fixture".to_vec(),target:TARGET.into(),abi_major:ABI_MAJOR,entries};
 let bytes=cel_arb::sign(&bundle,&key,"fixture",7).unwrap();
 let options=Options{allow:BTreeSet::from(["worker".into(),"other".into(),"plain".into()]),capacity:4,..Default::default()};
 (bytes,HashMap::from([("fixture".into(),key.verifying_key())]),options)
}
fn catalog()->Catalog{
 let(bytes,trusted,options)=package();let mut catalog=Catalog{entries:BTreeMap::new(),capacity:options.capacity};
 catalog.add_signed(&bytes,&trusted,&options,&resident::Config::default()).unwrap();catalog
}
fn identities()->(NodeIdentity,NodeIdentity){
 (NodeIdentity::new(NodeName::parse("a@localhost").unwrap(),NodeId([11;16]),11).unwrap(),
 NodeIdentity::new(NodeName::parse("b@localhost").unwrap(),NodeId([22;16]),22).unwrap())
}
fn leases(a:&NodeIdentity,b:&NodeIdentity)->(PeerLease,PeerLease){
 let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
 let options=PeerOptions{policy:TransportPolicy::Cookie,cookie:Some(Cookie::new(b"spawn-fixture-cookie").unwrap()),..Default::default()};
 let(local,peer,accept)=(b.clone(),a.clone(),options.clone());
 let accepted=thread::spawn(move||{let(stream,_)=listener.accept().unwrap();PeerConnection::accept(stream,local,peer,accept).unwrap()});
 let connected=PeerConnection::connect(TcpStream::connect_timeout(&address,TIME).unwrap(),a.clone(),b.clone(),options).unwrap();
 (PeerLease::from_connection(connected).unwrap(),PeerLease::from_connection(accepted.join().unwrap()).unwrap())
}
fn endpoints()->(Endpoint,Endpoint){
 let(a,b)=identities();let(la,lb)=leases(&a,&b);(Endpoint::start(a,vec![la]).unwrap(),Endpoint::start(b,vec![lb]).unwrap())
}
fn until(mut ready:impl FnMut()->bool){let at=Instant::now()+TIME;while !ready(){assert!(Instant::now()<at,"bounded spawn check timed out");thread::sleep(Duration::from_millis(2));}}
fn answer(mut pending:Pending)->Answer{
 let mut completed=None;until(||{completed=pending.poll().unwrap();completed.is_some()});completed.unwrap().into_result().unwrap()
}
fn create(host:&mut Host,a:&Endpoint,b:&Endpoint,key:&str,start:u64,release:Option<[u8;32]>)->Answer{
 let entry=&host.catalog().entries[key];let contract=entry.contract();
 let call=SpawnCall{entry:key.into(),release:release.unwrap_or(entry.release),actor:contract.actor_type_id,version:contract.version,directory:contract.directory_hash,
 initializer:Some((1,contract.encode_message(1,0,&[Value::U64(start)]).unwrap()))};
 let pending=a.handle().spawn_remote(&b.handle().local().name,call,TIME).unwrap();
 let incoming=b.receive_timeout(TIME).unwrap().unwrap();let outcome=host.spawn(&incoming,&b.handle());
 let receipt=match outcome.result{Ok(address)=>incoming.spawned(address),Err(reason)=>incoming.reject(reason)};
 receipt.map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();answer(pending)
}
fn found(answer:Answer)->Binding{match answer{Answer::Found(binding)=>binding,other=>panic!("expected binding: {other:?}")}}
fn members(a:&Endpoint,b:&Endpoint,host:&Host,group:&str)->Vec<Binding>{
 let contract=host.catalog().entries["worker"].contract();
 match answer(a.handle().remote_group_members(&b.handle().local().name,group,contract.actor_type_id,contract.version,contract.directory_hash,TIME).unwrap()){
  Answer::Members(members)=>members,other=>panic!("expected members: {other:?}")
 }
}
fn request(host:&mut Host,a:&Endpoint,b:&Endpoint,target:&Binding,handler:u32,args:&[Value])->Value{
 let contract=host.contract(target.address).unwrap();
 let reference=Reference::fresh().unwrap();let request_id=u128::from(reference.parts()[2]);
 let payload=contract.encode_message(handler,request_id,args).unwrap();
 let pending=a.handle().request(target,reference,handler,payload,TIME).unwrap();
 let incoming=b.receive_timeout(TIME).unwrap().unwrap();
 let(id,inner,arguments)=contract.decode_message(&incoming.payload).unwrap();assert_eq!(id,handler);assert_eq!(inner,request_id);
 let execution=host.request(target.address,handler,arguments,incoming.deadline).unwrap();assert!(execution.outcome.error.is_none(),"{:?}",execution.outcome.error);
 let value=execution.outcome.reply.unwrap();
 let contract=host.contract(target.address).unwrap();
 let payload=contract.encode_reply(handler,request_id,&celc_actor::nested_contract::TypedReply::Success(Some(value))).unwrap();
 incoming.reply(payload).map_err(|(e,_,_)|e).unwrap().wait(TIME).unwrap();
 match answer(pending){Answer::Reply(bytes)=>match contract.decode_reply(&bytes,handler,request_id).unwrap(){
  celc_actor::nested_contract::TypedReply::Success(Some(value))=>value,other=>panic!("expected value: {other:?}")
 },other=>panic!("expected reply: {other:?}")}
}
#[test]
fn signed_spawn_isolates_instances_and_vms_and_survives_peer_replacement(){
 let(mut a,b)=endpoints();let mut host=Host::new(catalog());
 // Init suspends on an automatic group query, exercising each VM's callback.
 let first=found(create(&mut host,&a,&b,"worker",10,None));
 let second=found(create(&mut host,&a,&b,"worker",20,None));
 let other=found(create(&mut host,&a,&b,"other",30,None));
 assert!(b.handle().bind_export_context(first.address,u64::MAX).is_err());
 assert_eq!(request(&mut host,&a,&b,&first,2,&[Value::U64(7)]),Value::U64(17));
 assert_eq!(request(&mut host,&a,&b,&second,3,&[]),Value::U64(20));
 assert_eq!(request(&mut host,&a,&b,&other,3,&[]),Value::U64(30));
 assert!(matches!(create(&mut host,&a,&b,"worker",40,None),Answer::Rejected(_)));
 assert!(matches!(create(&mut host,&a,&b,"other",50,Some([9;32])),Answer::Rejected(_)));
 assert!(matches!(create(&mut host,&a,&b,"other",999,None),Answer::Rejected(_)));
 let recovered_capacity=found(create(&mut host,&a,&b,"other",40,None));
 assert_eq!(request(&mut host,&a,&b,&recovered_capacity,3,&[]),Value::U64(40));
 host.sweep(&b.handle());assert_eq!(members(&a,&b,&host,"$spawn:worker").len(),2);
 assert_eq!(members(&a,&b,&host,"$spawn:other").len(),2);
 assert!(matches!(answer(a.handle().remote_group_change(&first,"workers",true,TIME).unwrap()),Answer::GroupChanged(true)));
 assert_eq!(members(&a,&b,&host,"workers"),vec![first.clone()]);
 assert!(matches!(answer(a.handle().remote_group_change(&first,"$spawn:worker",false,TIME).unwrap()),Answer::Rejected(_)));
 let forbidden=a.handle().request(&first,Reference::fresh().unwrap(),1,vec![0],TIME).unwrap();
 assert!(matches!(answer(forbidden),Answer::Rejected(_)));assert!(b.receive_timeout(Duration::from_millis(20)).unwrap().is_none());
 let monitor=a.handle().monitor_remote(&first,TIME).unwrap();until(||monitor.acknowledged());
 let pending=a.handle().stop_remote(&first,TIME).unwrap();let incoming=b.receive_timeout(TIME).unwrap().unwrap();
 assert!(host.stop(first.address,&b.handle()));incoming.stopped(true).map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();
 assert!(matches!(answer(pending),Answer::Stopped(true)));assert!(members(&a,&b,&host,"workers").is_empty());
 let mut notification=None;until(||{notification=monitor.try_claim().unwrap();notification.is_some()});
 let notification=notification.unwrap();assert_eq!(notification.event().target,Some(first.address));
 assert_eq!(notification.event().reason,cel_distributed::rpc::MonitorReason::Remote(cel_distributed::rpc::RemoteExit::Stopped));notification.commit();
 assert_eq!(request(&mut host,&a,&b,&second,3,&[]),Value::U64(20));
 let peer_name=a.handle().local().name.clone();a.shutdown();
 until(||b.handle().peer_info(&peer_name).unwrap().replace_ready);
 let(mut local,remote)=identities();local.incarnation+=1;
 let(la,lb)=leases(&local,&remote);a=Endpoint::start(local,vec![la]).unwrap();b.handle().replace_lease(lb).unwrap();
 let recovered=members(&a,&b,&host,"$spawn:worker");assert_eq!(recovered.len(),1);assert_eq!(recovered[0].address,second.address);
 assert_ne!(recovered[0].connection_id,second.connection_id);
 assert_eq!(request(&mut host,&a,&b,&recovered[0],3,&[]),Value::U64(20));
 host.shutdown(&b.handle());assert!(members(&a,&b,&host,"$spawn:worker").is_empty());
}
#[test]
fn signed_catalog_rejects_tampering_unknown_signer_and_counter_rollback(){
 let(bytes,trusted,mut options)=package();
 let load=|bytes:&[u8],keys:&HashMap<String,VerifyingKey>,options:&Options|{let mut catalog=Catalog::empty();catalog.add_signed(bytes,keys,options,&resident::Config::default())};
 let mut corrupt=bytes.clone();*corrupt.last_mut().unwrap()^=1;
 assert!(load(&corrupt,&trusted,&options).is_err());assert!(load(&bytes,&HashMap::new(),&options).is_err());
 options.minimum_counter=8;assert!(load(&bytes,&trusted,&options).is_err());
 let legacy_bundle=cel_arb::Bundle{manifest:vec![],target:"cel-source-v1".into(),abi_major:1,entries:BTreeMap::from([(DESCRIPTOR.into(),cel_arb::Entry{kind:2,bytes:b"CEL-SOURCE-SPAWN-1\nworker|src/worker.cer|Worker|2|Add,Total|no-io|Init\n".to_vec()}),("src/worker.cer".into(),cel_arb::Entry{kind:2,bytes:WORKER.as_bytes().to_vec()})])};
 let legacy_signed=cel_arb::sign(&legacy_bundle,&SigningKey::from_bytes(&[81;32]),"fixture",9).unwrap();
 options.minimum_counter=1;assert!(load(&legacy_signed,&trusted,&options).is_err());
}
#[test]
fn source_spawn_stop_and_group_operations_run_through_the_factory(){
 use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
 use cel_distributed::rpc::IncomingKind;
 let(a,b)=endpoints();let catalog=catalog();let release=release_hex(&catalog.entries["worker"].release);
 let source=format!(r#"{WORKER}
fn targets(result:Result<RemoteRef<Worker>,String>)->Vec<RemoteRef<Worker>> {{
 out:Vec<RemoteRef<Worker>>=vec_new();
 case result of Ok(target) -> begin vec_push(out,target); end; Err(reason) -> begin print(reason); end end
 return out;
}}
fn group(result:Result<Vec<RemoteRef<Worker>>,String>)->Vec<RemoteRef<Worker>> {{
 case result of Ok(members) -> begin return members; end; Err(reason) -> begin print(reason);return vec_new(); end end
}}
fn number(result:Result<Option<u64>,String>)->u64 {{
 case result of
  Ok(value) -> begin case value of Some(total) -> begin return total; end; None -> begin return 999; end end end;
  Err(reason) -> begin print(reason);return 999; end
 end
}}
actor Controller {{
 state {{ calls:u64=0 }}
 on Launch()->u64 {{
  created=remote_spawn_start(Worker::Init(17),"b@localhost","worker","{release}");
  found=targets(created);
  if len(found)==0  -> begin  return 999;  end end
  worker:RemoteRef<Worker>=found[0];
  joined=remote_group_join(worker,Worker,"source-workers");
  result=remote_group_members(Worker,"b@localhost","source-workers");
  listed=group(result);
  if len(listed)!=1  -> begin  return 998;  end end
  request=remote_request(listed[0],Worker::Add(5));
  received=receive(request,Worker::Add,1000);
  total=number(received);
  left=remote_group_leave(worker,Worker,"source-workers");
  stopped=remote_stop(worker,Worker);
  plain=remote_spawn(Worker,"b@localhost","plain","{release}");
  defaults=targets(plain);
  if len(defaults)!=1  -> begin  return 997;  end end
  plainStop=remote_stop(defaults[0],Worker);
  return total;
 }}
}}
"#);
 let config=resident::Config{attached_node:true,..Default::default()};
 let mut pool=resident::Plan::compile(&source,"Controller",config).unwrap().start_pool().unwrap();
 let id=pool.spawn().unwrap();pool.attach(a.handle()).unwrap();
 let done=Arc::new(AtomicBool::new(false));let stop=Arc::clone(&done);
 let server=thread::spawn(move||{
  let mut host=Host::new(catalog);
  while !stop.load(Ordering::Acquire){
   host.sweep(&b.handle());
   let Some(incoming)=b.receive_timeout(Duration::from_millis(10)).unwrap()else{continue};
   match incoming.operation{
    IncomingKind::Release{..}=>{incoming.reject("fixture has no release agent").map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();},
    IncomingKind::Spawn{..}=>{
     let outcome=host.spawn(&incoming,&b.handle());
     match outcome.result{Ok(address)=>incoming.spawned(address),Err(reason)=>incoming.reject(reason)}.map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();
    },
    IncomingKind::Stop=>{
     let changed=host.stop(incoming.binding.address,&b.handle());
     incoming.stopped(changed).map_err(|(e,_)|e).unwrap().wait(TIME).unwrap();
    },
    IncomingKind::Call=>{
     let contract=host.contract(incoming.binding.address).unwrap();
     let(handler,request,args)=contract.decode_message(&incoming.payload).unwrap();
     let execution=host.request(incoming.binding.address,handler,args,incoming.deadline).unwrap();
     let reply=celc_actor::nested_contract::TypedReply::Success(execution.outcome.reply);
     let bytes=host.contract(incoming.binding.address).unwrap().encode_reply(handler,request,&reply).unwrap();
     incoming.reply(bytes).map_err(|(e,_,_)|e).unwrap().wait(TIME).unwrap();
    }
   }
  }host.shutdown(&b.handle());
 });
 let result=pool.request_values(id,1,vec![],Instant::now()+TIME);
 done.store(true,Ordering::Release);server.join().unwrap();
 let result=result.unwrap();assert!(result.outcome.error.is_none(),"{:?}",result.outcome.error);assert_eq!(result.outcome.reply,Some(Value::U64(22)));
}
