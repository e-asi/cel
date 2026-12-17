//! Finite FUNCTIONAL demo: one coordinator, two TCP participants, three VMs.
//! All endpoints are ephemeral loopback; the fixed signer is TEST-ONLY.
use std::{collections::{BTreeMap,BTreeSet,HashMap},net::{TcpListener,TcpStream},sync::Arc,thread,time::{Duration,Instant}};
use ed25519_dalek::SigningKey;
use cel_distributed::{NodeId,node::{NodeIdentity,NodeName},manager::PeerLease,cookie::Cookie,transport::{PeerConnection,PeerOptions,TransportPolicy},rpc::{Endpoint,Handle,Incoming,IncomingKind,Answer,Binding},release::{Coordinator,CoordinatorPhase,Command,Action,Phase,Reference}};
use cel_eval::{resident::{self,CohortMember,PublicationGroup},release_agent::ReleaseAgent};
use cel_nested_vm::{scheduled_actor::{ScheduledActor,Call},owned_async::Options};
use celc_mir::sum_layout::Value;
const TIME:Duration=Duration::from_secs(4);
fn identity(name:&str,id:u8)->NodeIdentity{NodeIdentity::new(NodeName::parse(name).unwrap(),NodeId([id;16]),id as u64).unwrap()}
fn leases(a:&NodeIdentity,b:&NodeIdentity)->(PeerLease,PeerLease){
 let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
 let options=PeerOptions{policy:TransportPolicy::Cookie,cookie:Some(Cookie::new(b"release-fixture-cookie").unwrap()),..Default::default()};
 let(local,peer,accept)=(b.clone(),a.clone(),options.clone());
 let incoming=thread::spawn(move||{let(stream,_)=listener.accept().unwrap();PeerConnection::accept(stream,local,peer,accept).unwrap()});
 let outgoing=PeerConnection::connect(TcpStream::connect_timeout(&address,TIME).unwrap(),a.clone(),b.clone(),options).unwrap();
 (PeerLease::from_connection(outgoing).unwrap(),PeerLease::from_connection(incoming.join().unwrap()).unwrap())
}
fn member(plan:&resident::Plan,node:&Handle,name:&str,bytes:&[u8],keys:&HashMap<String,ed25519_dalek::VerifyingKey>)->(CohortMember,Arc<ScheduledActor>,Call){
 let contract=plan.contract();node.publish(name,contract.actor_type_id,contract.version,contract.directory_hash,BTreeSet::from([1,2])).unwrap();
 let mut session=plan.clone().start().unwrap();session.attach_node(node.clone()).unwrap();
 let candidate=session.prepare_signed_publication(bytes,keys,"manager",7).unwrap();let root=session.scheduled_root();
 let value=match name{"one"=>5,"two"=>10,_=>15};
 let waiting=root.try_call_inline_with_options(1,vec![Value::I64(value)],Options::default()).unwrap();
 (CohortMember{name:name.into(),group:PublicationGroup::Session(session),candidate},root,waiting)
}
fn answer(pending:cel_distributed::rpc::Pending)->Answer{pending.wait(TIME).unwrap().into_result().unwrap()}
fn send(incoming:Incoming,agent:&mut ReleaseAgent,pending:&mut Vec<(Incoming,resident::RemoteContinuation)>){
 if matches!(incoming.operation,IncomingKind::Release{..}){
  let result=agent.handle(&incoming);
  match result{Ok(reply)=>{incoming.release_reply(reply).map_err(|(error,_)|error).unwrap().wait(TIME).unwrap();},Err(reason)=>{incoming.reject(reason).map_err(|(error,_)|error).unwrap().wait(TIME).unwrap();}}
 }else{match agent.admit_continuation(&incoming){Ok(call)=>pending.push((incoming,call)),Err(_)=>{incoming.reject("causal request rejected").map_err(|(error,_)|error).unwrap().wait(TIME).unwrap();}}}
}
fn main(){
 let(a,b,c)=(identity("alpha@localhost",41),identity("beta@localhost",42),identity("gamma@localhost",43));
 let(ab,ba)=leases(&a,&b);let(ac,ca)=leases(&a,&c);
 let alpha=Endpoint::start(a.clone(),vec![ab,ac]).unwrap();let beta=Endpoint::start(b.clone(),vec![ba]).unwrap();let gamma=Endpoint::start(c.clone(),vec![ca]).unwrap();
 let(ah,bh,ch)=(alpha.handle(),beta.handle(),gamma.handle());
 let delayed=|source:&str|{
  let handler="Add(value:i64): i64 ->";
  assert!(source.contains(handler),"missing Add handler in release fixture");
  source.replace(handler,"Add(value:i64): i64 -> std::time::sleep_ms(150),")
 };
 let old=delayed(include_str!("../../../examples/group-hot-update/v1.cer"));
 let next=delayed(include_str!("../../../examples/group-hot-update/package/src/main.cer"));
 let key=SigningKey::from_bytes(&[86;32]);let keys=HashMap::from([("fixture-only".into(),key.verifying_key())]);
 let bundle=cel_arb::Bundle{manifest:b"functional release fixture".to_vec(),target:cel_eval::spawn::TARGET.into(),abi_major:1,entries:BTreeMap::from([
  (cel_eval::spawn::DESCRIPTOR.into(),cel_arb::Entry{kind:2,bytes:include_bytes!("../../../examples/group-hot-update/package/metadata/spawn-entries.txt").to_vec()}),
  ("src/main.cer".into(),cel_arb::Entry{kind:2,bytes:next.into_bytes()})])};
 let bytes=cel_arb::sign(&bundle,&key,"fixture-only",7).unwrap();let release=cel_arb::verify(&bytes,&keys,7).unwrap().release_id();
 // A valid Cookie peer has no release permission until separately authorized.
 let probe=Command{transaction:Reference::fresh().unwrap(),release,action:Action::Prepare,drain_ms:2000};
 assert!(matches!(answer(ah.release_command(&b.name,"demo",probe,TIME).unwrap()),Answer::Rejected(_)));
 bh.allow_release_coordinator(a.name.clone(),true).unwrap();ch.allow_release_coordinator(a.name.clone(),true).unwrap();
 let plan=resident::Plan::compile(&old,"Manager",resident::Config{attached_node:true,..Default::default()}).unwrap();
 let slower=resident::Plan::compile(&old.replace("sleep_ms(150)","sleep_ms(300)"),"Manager",resident::Config{attached_node:true,..Default::default()}).unwrap();
 let(m1,r1,w1)=member(&plan,&bh,"one",&bytes,&keys);let(m2,r2,w2)=member(&plan,&bh,"two",&bytes,&keys);let(m3,r3,w3)=member(&slower,&ch,"three",&bytes,&keys);
 let first=bh.owned_exports(&[r1.export_owner_id()].into_iter().collect()).pop().unwrap().0;
 let binding=Binding{connection_id:ah.peer_info(&b.name).unwrap().connection_id,..first};
 let mut beta_agent=ReleaseAgent::new("demo".into(),bh.clone(),a.clone(),vec![m1,m2]).ok().unwrap();
 let mut gamma_agent=ReleaseAgent::new("demo".into(),ch.clone(),a,vec![m3]).ok().unwrap();
 let mut coordinator=Coordinator::new(ah.clone(),vec![(b.name.clone(),"demo".into()),(c.name.clone(),"demo".into())],release,Duration::from_secs(3),Duration::from_secs(1)).unwrap();
 let mut calls=vec![];let mut causal=None;let mut causal_serial=0;let mut denied=false;let until=Instant::now()+TIME;
 loop{
  let phase=coordinator.poll();
  while let Some(incoming)=beta.try_receive().unwrap(){send(incoming,&mut beta_agent,&mut calls);}
  while let Some(incoming)=gamma.try_receive().unwrap(){send(incoming,&mut gamma_agent,&mut calls);}
  if !denied&&beta_agent.status().is_some_and(|reply|reply.phase==Phase::Draining){
   denied=r1.try_call(1,vec![Value::I64(999)]).is_err();assert!(denied);
  }
  // Beta has drained while Gamma still owns an old turn. Beta must continue
  // to accept its causal work until the whole participant set has drained.
  if causal.is_none()&&beta_agent.phase()==Phase::Drained&&gamma_agent.phase()==Phase::Draining{
   let reference=Reference::fresh().unwrap();causal_serial=u128::from(reference.parts()[2]);
   let payload=plan.contract().encode_message(1,causal_serial,&[Value::I64(2)]).unwrap();
   causal=Some(ah.request_continuation(&binding,reference,1,payload,TIME).unwrap());
  }
  for index in (0..calls.len()).rev(){if let Some(bytes)=calls[index].1.poll().unwrap(){let(incoming,_)=calls.swap_remove(index);incoming.reply(bytes).map_err(|(error,_,_)|error).unwrap().wait(TIME).unwrap();}}
  if phase==CoordinatorPhase::Released{break;}
  assert!(Instant::now()<until,"coordinator stalled: {phase:?}, {:?}",coordinator.errors());thread::sleep(Duration::from_millis(1));
 }
 for(call,expected)in [(w1,5),(w2,10),(w3,15)]{assert_eq!(call.receiver().recv_timeout(TIME).unwrap().unwrap(),celc_actor::nested_contract::encode_typed(&celc_mir::sum_layout::ValueShape::I64,&Value::I64(expected)).unwrap());}
 let reply=match answer(causal.unwrap()){Answer::Reply(bytes)=>bytes,other=>panic!("{other:?}")};
 assert!(matches!(plan.contract().decode_reply(&reply,1,causal_serial).unwrap(),celc_actor::nested_contract::TypedReply::Success(Some(Value::I64(7)))));
 assert!(coordinator.commit_decided());assert!(coordinator.abort().is_err());
 let mut groups=beta_agent.into_groups().ok().unwrap();groups.extend(gamma_agent.into_groups().ok().unwrap());
 let mut totals=vec![];
 for(_,group)in &mut groups{let PublicationGroup::Session(session)=group else{unreachable!()};let reply=session.request("Add(1)").unwrap();assert!(reply.outcome.error.is_none());totals.push(reply.outcome.reply);}
 assert_eq!(totals,vec![Some(Value::I64(108)),Some(Value::I64(111)),Some(Value::I64(116))]);
 drop((r1,r2,r3));
 println!("{{\"participants\":2,\"vms\":3,\"oldTurnsPreserved\":true,\"causalReply\":7,\"newReplies\":[108,111,116],\"externalAdmissionFenced\":true,\"released\":true}}");
}
