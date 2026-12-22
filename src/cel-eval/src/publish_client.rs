use super::*;
use std::net::TcpStream;
fn verified(config:&config::Common)->Result<[u8;32]>{
 let bytes=crate::spawn::bounded_file(&config.bundle,2*1024*1024).map_err(diagnostics)?;let keys=crate::spawn::trusted_keys(&config.trusted).map_err(diagnostics)?;
 let verified=cel_arb::verify(&bytes,&keys,config.minimum).map_err(|error|format!("publication signature verification failed: {error:?}"))?;
 let bundle=verified.bundle();if bundle.target!=crate::spawn::TARGET||bundle.abi_major!=crate::spawn::ABI_MAJOR||bundle.entries.values().any(|entry|!matches!(entry.kind,1|2))||!bundle.entries.contains_key(crate::spawn::DESCRIPTOR){return Err("publication requires a signed cel-bytecode-v2 package".into());}Ok(verified.release_id())
}
fn connect(batch:&config::Batch,selected:Option<&NodeName>)->Result<(NodeManager,rpc::Endpoint)>{
 let manager=manager(&batch.common,None)?;let mut leases=vec![];let until=Instant::now()+batch.common.setup;
 let options=cel_distributed::transport::PeerOptions{policy:cel_distributed::transport::TransportPolicy::Cookie,cookie:Some(cookie(&batch.common)?),..Default::default()};
 for participant in &batch.participants{
  if selected.is_some_and(|name|name!=&participant.node){continue;}
  let discovery=DiscoveryClient::for_queries(participant.discovery,batch.common.setup).map_err(|error|error.to_string())?;
  let entry=loop{match discovery.lookup_before(&participant.node,until).map_err(|error|error.to_string())?{Some(entry)=>break entry,None if Instant::now()<until=>std::thread::sleep(Duration::from_millis(10)),None=>return Err("participant is not registered".into())}};
  let remaining=until.saturating_duration_since(Instant::now());if remaining.is_zero(){return Err("batch connection deadline exceeded".into());}
  let stream=TcpStream::connect_timeout(&entry.address,remaining).map_err(|error|error.to_string())?;
  let connection=PeerConnection::connect_before(stream,manager.identity().clone(),entry.identity,options.clone(),until).map_err(|error|error.to_string())?;
  leases.push(PeerLease::from_connection(connection).map_err(|error|error.to_string())?);
 }
 let endpoint=rpc::Endpoint::start(manager.identity().clone(),leases).map_err(|error|error.to_string())?;Ok((manager,endpoint))
}
pub(super) fn apply(batch:config::Batch,check:bool,expected:Option<[u8;32]>)->Result<()>{
 let release=verified(&batch.common)?;
 if expected.is_some_and(|id|id!=release){return Err("signed batch artifact changed before publication".into());}
 if check{return emit("checked",&[("mode","publish-apply".into()),("participants",batch.participants.len().to_string()),("release",crate::spawn::release_hex(&release))]);}
 let(mut manager,mut endpoint)=connect(&batch,None)?;let node=endpoint.handle();
 for participant in &batch.participants{let identity=node.peer_info(&participant.node).ok_or("missing participant")?.peer;
  emit("participant",&[("node",identity.name.to_string()),("scope",participant.scope.clone()),("nodeId",identity.id.0.iter().map(|byte|format!("{byte:02x}")).collect()),("incarnation",identity.incarnation.to_string())])?;
 }
 let mut coordinator=release::Coordinator::new(node,batch.participants.iter().map(|participant|(participant.node.clone(),participant.scope.clone())).collect(),release,batch.drain,batch.request).map_err(|error|error.to_string())?;
 let transaction=format!("{:?}",coordinator.transaction().parts());let release_hex=crate::spawn::release_hex(&release);
 let participant_labels:Vec<String>=batch.participants.iter().map(|p|format!("{}@{}",p.node,p.scope)).collect();
 let mut journal=std::env::var_os("CEL_PUBLISH_STATE_DIR").map(|d|crate::release_journal::TxJournal::open(Path::new(&d))).transpose()?;
 if let Some(j)=&mut journal{j.record_transition(&transaction,&release_hex,batch.common.minimum,participant_labels.clone(),crate::release_journal::TxState::Prepared)?;}
 let until=Instant::now()+batch.total;let mut abort_until=None;let mut previous=None;let mut commit_logged=false;
 loop{
  let phase=coordinator.poll();
  if !commit_logged && coordinator.commit_decided(){
   if let Some(j)=&mut journal{let _=j.record_transition(&transaction,&release_hex,batch.common.minimum,participant_labels.clone(),crate::release_journal::TxState::CommitDecided);}
   commit_logged=true;
  }
  if previous.as_ref()!=Some(&phase){emit("publication",&[("transaction",transaction.clone()),("release",release_hex.clone()),("phase",format!("{phase:?}")),("participants",batch.participants.len().to_string())])?;previous=Some(phase.clone());}
  if phase==CoordinatorPhase::Released{
   if let Some(j)=&mut journal{let _=j.record_transition(&transaction,&release_hex,batch.common.minimum,participant_labels.clone(),crate::release_journal::TxState::Released);}
   endpoint.shutdown();let _=manager.shutdown();return emit("published",&[("transaction",transaction),("release",release_hex),("participants",batch.participants.len().to_string())]);
  }
  if phase==CoordinatorPhase::Aborted{
   if let Some(j)=&mut journal{let _=j.record_transition(&transaction,&release_hex,batch.common.minimum,participant_labels.clone(),crate::release_journal::TxState::Aborted);}
   return Err(format!("publication aborted before commit: {:?}",coordinator.errors()));
  }
  if Instant::now()>=until{
   if coordinator.commit_decided(){
    if let Some(j)=&mut journal{let _=j.record_transition(&transaction,&release_hex,batch.common.minimum,participant_labels.clone(),crate::release_journal::TxState::InDoubt);}
    emit("in_doubt",&[("transaction",transaction),("release",release_hex),("message","commit decided; participants may remain fenced; do not start another transaction as a retry".into())])?;return Err(format!("publication needs reconciliation: {:?}",coordinator.errors()));
   }
   coordinator.abort().map_err(|error|error.to_string())?;
   let deadline=*abort_until.get_or_insert_with(||Instant::now()+batch.request+Duration::from_secs(1));
   if Instant::now()>=deadline{emit("abort_pending",&[("transaction",transaction),("message","no commit decision; some participants have not acknowledged abort".into())])?;return Err(format!("publication abort unconfirmed: {:?}",coordinator.errors()));}
  }
  std::thread::sleep(Duration::from_millis(2));
 }
}
pub(super) fn request(args:&[String])->Result<()>{
 if args.len()!=10{return Err(super::HELP.into());}
 let batch=config::Batch::load(Path::new(&args[1]))?;let peer=NodeName::parse(&args[2]).map_err(|error|error.to_string())?;
 if !batch.participants.iter().any(|participant|participant.node==peer){return Err("request node is not a configured participant".into());}
 let mut bundle:Option<PathBuf>=None;let mut schema=None;
 for pair in args[6..].as_chunks::<2>().0{match pair[0].as_str(){"--bundle" if bundle.is_none()=>bundle=Some(PathBuf::from(&pair[1])),"--schema-version" if schema.is_none()=>schema=Some(pair[1].parse::<u32>().map_err(|_|"invalid schema version")?),_=>return Err(super::HELP.into())}}
 let schema=schema.filter(|value|*value!=0).ok_or("positive --schema-version required")?;let bundle=bundle.ok_or("--bundle required")?;
 // Explicit command paths use the current directory; config paths use its parent.
 let keys=crate::spawn::trusted_keys(&batch.common.trusted).map_err(diagnostics)?;let bytes=crate::spawn::bounded_file(&bundle,2*1024*1024).map_err(diagnostics)?;
 let options=crate::spawn::Options{allow:BTreeSet::from([args[4].clone()]),minimum_counter:batch.common.minimum,..Default::default()};
 let mut catalog=crate::spawn::Catalog::empty();catalog.add_signed_schema(&bytes,&keys,&options,&resident::Config{attached_node:true,..Default::default()},schema).map_err(diagnostics)?;
 let entry=catalog.take(&args[4]).ok_or("signed request entry missing")?;let allowed=entry.handlers.clone();let plan=entry.into_plan();
 let reference=release::Reference::fresh().map_err(|_|"reference allocation failed")?;let serial=u128::from(reference.parts()[2]);let(handler,payload)=plan.encode_request(&args[5],serial).map_err(diagnostics)?;
 if !allowed.contains(&handler){return Err("Handler is not exported by the signed entry".into());}
 let(mut manager,mut endpoint)=connect(&batch,Some(&peer))?;let node=endpoint.handle();let contract=plan.contract();let until=Instant::now()+batch.common.setup;
 let binding=loop{
  let pending=node.lookup(&peer,&args[3],contract.actor_type_id,contract.version,contract.directory_hash,batch.request).map_err(|error|error.to_string())?;
  match pending.wait(batch.request).map_err(|error|error.to_string())?.into_result().map_err(|error|error.to_string())?{
   Answer::Found(binding)=>break binding,Answer::Rejected(_)if Instant::now()<until=>std::thread::sleep(Duration::from_millis(10)),other=>return Err(format!("export lookup failed: {other:?}")),
  }
 };
 // A business request is submitted once. Only read-only lookup may retry.
 let limit=contract.fixed_reply_limit(handler).unwrap_or(rpc::MAX_BODY);
 let pending=node.request_with_reply_limit(&binding,reference,handler,payload,batch.request,limit).map_err(|error|error.to_string())?;
 let reply=match pending.wait(batch.request).map_err(|error|error.to_string())?.into_result().map_err(|error|error.to_string())?{Answer::Reply(bytes)=>bytes,other=>return Err(format!("request failed: {other:?}"))};
 let typed=contract.decode_reply(&reply,handler,serial).map_err(|error|error.0)?;
 let value=match typed{celc_actor::nested_contract::TypedReply::Success(value)=>value,other=>return Err(format!("remote execution failed: {other:?}"))};
 let shape=contract.handlers.iter().find(|signature|signature.id==handler).unwrap().output.clone();let mut outcome=crate::asynchronous::empty_outcome();outcome.reply=value;
 let report=super::super::encode_report(&Ok(crate::Execution{outcome,result_type:shape,checked_only:false})).map_err(|_|"JSON output failed")?;
 endpoint.shutdown();let _=manager.shutdown();let mut out=std::io::stdout().lock();writeln!(out,"{report}").and_then(|()|out.flush()).map_err(|error|error.to_string())
}
