//! Persistent per-peer logical producers and one shared socket reactor.
//! Every item and custody lease names a session; old work cannot use a new socket.
use super::*;
fn reject(shared:&Arc<Shared>,name:&NodeName,session:u64,mut packet:Packet,message:&str,credit:&ReceiveCredit)->Result<(),Error>{
 packet.kind=Kind::Error;packet.name.clear();packet.ttl=0;packet.body=message.as_bytes().to_vec();enqueue_credited(shared,name,session,&packet,None,None,Some(credit.clone()))
}
fn failed_write(shared:&Shared,name:&NodeName,job:Write,error:Error){
 if let Some(reference)=job.reference{
  let waiting=shared.waiting.remove_if(reference,|entry|entry.peer==*name&&entry.session==job.session&&job.alive.as_ref().is_some_and(|alive|Arc::ptr_eq(alive,&entry.alive)));
  if let Some(waiting)=waiting{finish(waiting,Err(error),None);}
 }
 if let Some(ack)=job.ack{let _=ack.try_send(Err(error));}
}
fn successful_write(job:Write){
 let Write{ack,message,alive,_bytes,_slot,_order,_credit,..}=job;
 drop((message,alive,_bytes,_slot,_order,_credit));
 if let Some(ack)=ack{let _=ack.try_send(Ok(()));}
}
/// Typed ownership, moved exactly once with the transport receipt. A rejected
/// admission can return the job without allocating an Arc<Mutex<Option<Write>>>.
pub(crate) struct WriteCompletion {
 owner:Weak<Shared>, peer:NodeName, lease:Arc<PeerLease>, job:Write, response:bool, bytes:u64,
}
impl WriteCompletion {
 pub(crate) fn success(self:Box<Self>){
  // A single completed frame needs no temporary Vec<SendReceipt>, peer lookup
  // or error-accounting setup. Custody still retires outside send/peer locks.
  let Some(_shared)=self.owner.upgrade() else{return};successful_write(self.job);
 }
 pub(crate) fn complete(self:Box<Self>,result:crate::transport::reactor::BatchResult){
  let Self{owner,peer,lease,job,response,bytes}=*self;
  let Some(shared)=owner.upgrade() else{return};
  complete_batch(&shared,&peer,&lease,[job],0,if response{[(0,0),(1,bytes)]}else{[(1,bytes),(0,0)]},result);
 }
 fn into_job(self:Box<Self>)->Write{self.job}
}
/// Called with peer.state held, after the common bounded admission. Only an
/// empty business pipeline can bypass its producer. The transport either
/// writes once on an idle connection or publishes its command before releasing
/// that lock, so later jobs cannot overtake it. Completions run after unlock.
#[expect(clippy::result_large_err)] // Return the original write allocation for queue fallback.
pub(super) fn try_direct(shared:&Arc<Shared>,name:&NodeName,state:&mut PeerState,mut job:Write)->Result<Option<crate::transport::reactor::Immediate>,Write>{
 if !state.initial_credit_sent{return Err(job);}
 let response=job.reference.is_none();let bytes=job.message.payload.len() as u64;
 let credit=if response{&mut state.responses}else{&mut state.credit};
 if !matches!(credit.take_tx(1,bytes),Ok(true)){return Err(job);}
 let payload=std::mem::take(&mut job.message.payload);let message=Message{payload,..job.message.clone()};
 job.queued_at.record(crate::perf::Stage::ProducerQueue);
 let ack=crate::transport::reactor::Ack::Actor(Box::new(WriteCompletion{owner:Arc::downgrade(shared),peer:name.clone(),lease:Arc::clone(&state.lease),job,response,bytes}));
 match state.lease.submit_idle_owned(vec![message],ack){
  Ok(done)=>Ok(done),
  Err(failure)=>{
   // No socket I/O occurred. Restore the exact allocation and completion
   // custody, refund this reservation, then use the ordinary bounded queue.
   let crate::transport::reactor::Ack::Actor(completion)=failure.ack else{unreachable!("direct write completion changed type")};
   let mut job=completion.into_job();
   job.message.payload=failure.messages.into_iter().next().unwrap().payload;
   let credit=if response{&mut state.responses}else{&mut state.credit};
   credit.refund_tx(1,bytes).expect("unpublished direct reservation is refundable under peer lock");
   Err(job)
  }
 }
}
fn complete_batch<I:IntoIterator<Item=Write>>(shared:&Arc<Shared>,name:&NodeName,lease:&PeerLease,batch:I,control_count:usize,reserved:[(u64,u64);2],result:crate::transport::reactor::BatchResult) where I::IntoIter:ExactSizeIterator{
 let batch=batch.into_iter();
 let peer=&shared.peers[name];let session=lease.connection_id();
 match result{
  Ok(receipts)=>{debug_assert_eq!(receipts.len(),batch.len()+control_count);for job in batch{successful_write(job);}},
  Err(failure)=>{
   let no_io=failure.completed.is_empty()&&!failure.partial&&lease.is_open()&&failure.error.transferred()==0&&matches!(failure.error,crate::transport::TransportError::Backpressure(_));
   if no_io{
    let refund=(||{let mut state=lock(&peer.state);if state.lease.connection_id()!=session||state.health.down.is_some(){return Ok(());}state.credit.refund_tx(reserved[0].0,reserved[0].1)?;state.responses.refund_tx(reserved[1].0,reserved[1].1)})();
    if refund.is_err(){health::close_peer(shared,name,session,DownReason::ProtocolError);}
   }
   let (complete,uncertain_end)=data_progress(failure.completed.len(),failure.partial,control_count);
   for(index,job)in batch.into_iter().enumerate(){
    if index<complete{successful_write(job);}
    else if index<uncertain_end{if let Some(ack)=job.ack{let _=ack.try_send(Err(Error::DeliveryUnknown));}}
    else{failed_write(shared,name,job,Error::NotSent);}
   }
   if !no_io||control_count!=0{health::close_peer(shared,name,session,health::transport_reason(&failure.error));}
  },
 }
}
pub(super) fn data_progress(written:usize,partial:bool,control_count:usize)->(usize,usize){
 let complete=written.saturating_sub(control_count);(complete,complete+usize::from(partial&&written>=control_count))
}
fn control_ref()->Result<Reference,Error>{Reference::fresh().map_err(|_|Error::Limit)}
struct PeerWriter{
 name:NodeName,
 controls:Receiver<health::Control>,
 drain_buf:VecDeque<Write>,
 jobs:[VecDeque<Write>;2],
 pending_control:Option<health::Control>,
 reply_burst:usize,
 receipt:crate::transport::receipt::Receipt,
 initial_credit_session:u64,
 next_expiry:Option<Instant>,
}
enum StepOutcome{MadeProgress,Idle(Instant)}
impl PeerWriter{
 fn new(name:NodeName,controls:Receiver<health::Control>)->Self{
  Self{
   name,controls,
   drain_buf:VecDeque::with_capacity(64),
   jobs:[VecDeque::new(),VecDeque::new()],
   pending_control:None,reply_burst:0,
   receipt:crate::transport::receipt::Receipt::new(),
   initial_credit_session:0,next_expiry:None,
  }
 }
 fn step(&mut self,shared:&Arc<Shared>)->StepOutcome{
  let peer=&shared.peers[&self.name];
  if peer.active.load(Ordering::Acquire)!=0&&self.next_expiry.is_none_or(|at|Instant::now()>=at){
   expire(shared,&self.name);
   self.next_expiry=None;
  }
  let(lease,live)={
   let mut state=lock(&peer.state);
   if !state.write_queue.is_empty(){
    std::mem::swap(&mut self.drain_buf,&mut state.write_queue);
   }
   (Arc::clone(&state.lease),state.health.down.is_none()&&state.lease.is_open())
  };
  for job in self.drain_buf.drain(..){
   if job.reference.is_some(){self.next_expiry=None;}
   self.jobs[usize::from(job.reference.is_none())].push_back(job);
  }
  let session=lease.connection_id();
  for lane in &mut self.jobs{
   while lane.front().is_some_and(|job|job.session!=session||job.alive.as_ref().is_some_and(|alive|!alive.load(Ordering::Acquire))){
    failed_write(shared,&self.name,lane.pop_front().unwrap(),Error::NotSent);
   }
  }
  if !live{
   health::close_peer(shared,&self.name,session,DownReason::TransportLost);
   for lane in &mut self.jobs{for job in lane.drain(..){failed_write(shared,&self.name,job,Error::NotSent);}}
   let mut state=lock(&peer.state);
   if state.lease.connection_id()==session&&state.health.down.is_some()&&!shared.closed.load(Ordering::Acquire){
    state.writer_parked=true;
    return StepOutcome::Idle(Instant::now()+Duration::from_millis(100));
   }
   return StepOutcome::MadeProgress;
  }
  let grants=(||{
   let mut state=lock(&peer.state);
   if state.lease.connection_id()!=session||state.health.down.is_some(){return Err(Error::StaleBinding);}
   let changed=state.credit.needs_announce()||state.responses.needs_announce();
   state.credit.announce()?;state.responses.announce()?;
   Ok(changed.then(||(state.credit.announced(),state.responses.announced())))
  })();
  let grant_message=match grants{
   Ok(Some((request,response)))=>{
    let reference=match control_ref(){Ok(value)=>value,Err(_)=>{health::close_peer(shared,&self.name,session,DownReason::ProtocolError);return StepOutcome::MadeProgress;}};
    let mut body=Vec::with_capacity(32);for part in [request.frames,request.bytes,response.frames,response.bytes]{body.extend_from_slice(&part.to_le_bytes());}
    match health::control_message(shared,&lease,Kind::Credit,reference,body){
     Ok(message)=>Some(message),Err(_)=>{health::close_peer(shared,&self.name,session,DownReason::ProtocolError);return StepOutcome::MadeProgress;}
    }
   },
   Err(_)=>{health::close_peer(shared,&self.name,session,DownReason::ProtocolError);return StepOutcome::MadeProgress;},
   _=>None,
  };
  if !health::tick(shared,&self.name,&lease){return StepOutcome::MadeProgress;}
  if !monitor::tick(shared,&self.name,&lease){return StepOutcome::MadeProgress;}
  for _ in 0..4{
   let command=self.pending_control.take().or_else(||self.controls.try_recv().ok());
   let Some(health::Control::Pong{session:id,reference})=command else{break};
   if id!=session&&lock(&peer.state).lease.connection_id()==id{self.pending_control=Some(health::Control::Pong{session:id,reference});break;}
   if id==session&&!health::send_control(shared,&self.name,&lease,Kind::Pong,reference,vec![]){break;}
  }
  let control_count=usize::from(grant_message.is_some());
  let mut batch=Vec::new();let mut total=grant_message.as_ref().map_or(0,|message|message.payload.len()+crate::transport::FRAME_OVERHEAD);
  if self.jobs.iter().any(|lane|!lane.is_empty()){
   let mut cancelled=Vec::new();
   let mut state=lock(&peer.state);
   while state.lease.connection_id()==session&&state.health.down.is_none()
    &&batch.len()<shared.batch.messages.min(crate::transport::MAX_BATCH_MESSAGES-control_count){
    for lane in &mut self.jobs{
     while lane.front().is_some_and(|job|job.alive.as_ref().is_some_and(|alive|!alive.load(Ordering::Acquire))){
      cancelled.push(lane.pop_front().unwrap());
     }
    }
    let order=if self.reply_burst>=4{[0,1]}else{[1,0]};
    let selected=order.into_iter().find(|index|self.jobs[*index].front().is_some_and(|job|{
     let credit=if *index==1{&state.responses}else{&state.credit};let available=credit.available();
     available.frames>0&&available.bytes>=job.message.payload.len() as u64
    }));
    let Some(index)=selected else{break};
    let job=self.jobs[index].front().unwrap();let size=job.message.payload.len()+crate::transport::FRAME_OVERHEAD;
    if !batch.is_empty()&&total+size>shared.batch.bytes{break;}
    let credit=if index==1{&mut state.responses}else{&mut state.credit};
    match credit.take_tx(1,job.message.payload.len() as u64){
     Ok(true)=>{self.reply_burst=if index==1{(self.reply_burst+1).min(4)}else{0};total+=size;batch.push(self.jobs[index].pop_front().unwrap());},
     _=>break,
    }
   }
   drop(state);
   for job in cancelled{failed_write(shared,&self.name,job,Error::NotSent);}
  }
  if !batch.is_empty()||grant_message.is_some(){
   for job in &batch{job.queued_at.record(crate::perf::Stage::ProducerQueue);}
   let mut reserved=[(0u64,0u64);2];
   for job in &batch{let lane=usize::from(job.reference.is_none());reserved[lane].0+=1;reserved[lane].1+=job.message.payload.len() as u64;}
   let messages=grant_message.into_iter().chain(batch.iter_mut().map(|job|{
    let payload=std::mem::take(&mut job.message.payload);Message{payload,..job.message.clone()}
   })).collect::<Vec<_>>();
   let result=lease.send_batch_reusing(messages,&mut self.receipt);
   let ok=result.is_ok();
   complete_batch(shared,&self.name,&lease,batch,control_count,reserved,result);
   if control_count!=0&&ok&&self.initial_credit_session!=session{
    let mut state=lock(&peer.state);
    if state.lease.connection_id()==session{state.initial_credit_sent=true;self.initial_credit_session=session;}
   }
   return StepOutcome::MadeProgress;
  }
  let next=if peer.active.load(Ordering::Acquire)==0{self.next_expiry=None;None}else{
   let earliest=shared.waiting.min_deadline_for_peer(&self.name);
   self.next_expiry=earliest;
   earliest
  };
  let mut state=lock(&peer.state);
  if shared.closed.load(Ordering::Acquire)||state.lease.connection_id()!=session||state.health.down.is_some()||state.credit.needs_announce()||state.responses.needs_announce()||monitor::has_work(shared,&self.name,session){
   return StepOutcome::MadeProgress;
  }
  if !state.write_queue.is_empty(){
   std::mem::swap(&mut self.drain_buf,&mut state.write_queue);
   drop(state);
   for job in self.drain_buf.drain(..){
    if job.reference.is_some(){self.next_expiry=None;}
    self.jobs[usize::from(job.reference.is_none())].push_back(job);
   }
   return StepOutcome::MadeProgress;
  }
  if self.pending_control.is_none(){if let Ok(command)=self.controls.try_recv(){self.pending_control=Some(command);return StepOutcome::MadeProgress;}}
  if [0,1].into_iter().any(|index|self.jobs[index].front().is_some_and(|job|{
   let credit=if index==1{&state.responses}else{&state.credit};let available=credit.available();
   job.session!=session||job.alive.as_ref().is_some_and(|a|!a.load(Ordering::Acquire))||(available.frames>0&&available.bytes>=job.message.payload.len() as u64)
  })){return StepOutcome::MadeProgress;}
  let mut at=Instant::now()+Duration::from_millis(100);
  if state.health.pending.is_none(){at=at.min(state.health.next_ping);}
  at=at.min(state.health.last_rx+shared.liveness.timeout);
  if let Some((_,sent))=state.health.pending{at=at.min(sent+shared.liveness.timeout);}
  if let Some(next)=next{at=at.min(next);}
  state.writer_parked=true;
  StepOutcome::Idle(at)
 }
 fn drain_on_close(self,shared:&Shared){
  for lane in self.jobs{for job in lane{failed_write(shared,&self.name,job,Error::NotSent);}}
  let remaining=if let Some(peer)=shared.peers.get(&self.name){
   std::mem::take(&mut lock(&peer.state).write_queue)
  }else{VecDeque::new()};
  for job in remaining{failed_write(shared,&self.name,job,Error::NotSent);}
 }
}
pub(super) fn writer_shard_loop(
 shared:Arc<Shared>,
 group:Vec<(NodeName,Receiver<health::Control>)>,
 wake:Arc<WriterShardWake>,
){
 let mut writers:Vec<PeerWriter>=group.into_iter().map(|(n,c)|PeerWriter::new(n,c)).collect();
 while !shared.closed.load(Ordering::Acquire){
  let epoch=wake.epoch.load(Ordering::Acquire);
  let mut any_progress=false;
  let mut earliest:Option<Instant>=None;
  for pw in &mut writers{
   match pw.step(&shared){
    StepOutcome::MadeProgress=>{any_progress=true;}
    StepOutcome::Idle(at)=>{
     earliest=Some(match earliest{Some(cur)=>cur.min(at),None=>at});
    }
   }
  }
  if any_progress||shared.closed.load(Ordering::Acquire){continue;}
  {
   let guard=lock(&wake.mu);
   if wake.epoch.load(Ordering::Acquire)==epoch&&!shared.closed.load(Ordering::Acquire){
    let wait=earliest.map_or(Duration::from_millis(100),|at|at.saturating_duration_since(Instant::now()));
    if !wait.is_zero(){
     let _=wake.cv.wait_timeout(guard,wait).unwrap_or_else(|e|e.into_inner());
    }
   }
  }
  for pw in &writers{
   lock(&shared.peers[&pw.name].state).writer_parked=false;
  }
 }
 for pw in writers{pw.drain_on_close(&shared);}
}
pub(super) fn poll_once(shared:&Arc<Shared>,reactor:&mut crate::transport::reactor::Reactor,timeout:Duration)->bool{
 poll_result(shared,reactor.poll_dispatch(timeout,|event|dispatch(shared,event)))
}
pub(super) fn poll_until(shared:&Arc<Shared>,reactor:&mut crate::transport::reactor::Reactor,timeout:Duration,ready:impl Fn()->bool)->bool{
 poll_result(shared,reactor.poll_dispatch_until(timeout,|event|dispatch(shared,event),ready))
}
fn dispatch(shared:&Arc<Shared>,event:crate::transport::reactor::Event){
 use crate::transport::reactor::Event;
  match event{
   Event::Actor{peer:name,id,frame,offset,..}=>{
     let Some(peer)=shared.peers.get(&name)else{return};
    let bytes=frame.len()-offset;
    let measured=crate::perf::Marker::new();let packet=wire::decode_owned(frame,offset);measured.record(crate::perf::Stage::PacketDecode);
     let measured=crate::perf::Marker::new();let result=packet.and_then(|packet|receive_packet(shared,&name,peer,id,packet,bytes));measured.record(crate::perf::Stage::ReceivePacket);
    if let Err(error)=result{
     health::close_peer(shared,&name,id,if error==Error::Protocol{DownReason::ProtocolError}else{DownReason::TransportLost});
    }
   },
   Event::Message{peer,id,message,..}=>{drop(message);health::close_peer(shared,&peer,id,DownReason::ProtocolError);},
   Event::Closed{peer,id,error}=>health::close_peer(shared,&peer,id,health::transport_reason(&error)),
  }
}
fn poll_result(shared:&Arc<Shared>,result:std::io::Result<()>)->bool{
  if result.is_err(){for(name,peer)in &shared.peers{let id=lock(&peer.state).lease.connection_id();health::close_peer(shared,name,id,DownReason::TransportLost);}return false;}true
}
fn receive_packet(shared:&Arc<Shared>,name:&NodeName,peer:&Peer,session:u64,packet:Packet,bytes:usize)->Result<(),Error>{
 if matches!(packet.kind,Kind::Ping|Kind::Pong|Kind::Credit)&&packet.route!=control(&shared.local){return Err(Error::Protocol);}
 let (lease,credit)={
  let measured=crate::perf::Marker::new();let mut state=lock(&peer.state);measured.record(crate::perf::Stage::PeerLock);
  if state.lease.connection_id()!=session||state.health.down.is_some(){return Err(Error::StaleBinding);}
  let lease=Arc::clone(&state.lease);
  if health::received(shared,name,&lease,&packet,&mut state)?{return Ok(());}
  if packet.kind.monitor(){drop(state);return monitor::receive(shared,name,&lease,packet);}
  let response=matches!(packet.kind,Kind::Found|Kind::Reply|Kind::Error|Kind::Spawned|Kind::Stopped|Kind::GroupChanged|Kind::GroupMembers|Kind::Released);
  let credit=if response{&mut state.responses}else{&mut state.credit};let was_pending=credit.needs_announce();credit.take_rx(bytes as u64)?;
  if !was_pending&&credit.needs_announce(){peer.changed.notify_all();}
  (lease,CreditCustody{shared:Arc::downgrade(shared),peer:name.clone(),session,bytes:bytes as u64,response})
 };
 if matches!(packet.kind,Kind::Found|Kind::Reply|Kind::Error|Kind::Spawned|Kind::Stopped|Kind::GroupChanged|Kind::GroupMembers|Kind::Released){
  let measured=crate::perf::Marker::new();let mut waiting=shared.waiting.lock_shard(packet.reference);let std::collections::hash_map::Entry::Occupied(entry)=waiting.map.entry(packet.reference) else{return Ok(());};
  let expected=entry.get();
  let found=matches!(packet.kind,Kind::Found|Kind::Spawned);
  let valid_kind=packet.kind==Kind::Error||match expected.packet.kind{
   Kind::Lookup=>packet.kind==Kind::Found,Kind::Spawn=>packet.kind==Kind::Spawned,Kind::Call|Kind::CallContinuation=>packet.kind==Kind::Reply,Kind::Stop=>packet.kind==Kind::Stopped,Kind::Release=>packet.kind==Kind::Released,
   Kind::GroupJoin|Kind::GroupLeave=>packet.kind==Kind::GroupChanged,Kind::GroupQuery=>packet.kind==Kind::GroupMembers,_=>false,
  };
  if expected.peer!=*name||expected.session!=session||packet.actor!=expected.packet.actor||packet.version!=expected.packet.version||packet.directory!=expected.packet.directory||packet.handler!=expected.packet.handler
   ||!valid_kind||(found&&(packet.route.owner!=lease.info().peer.id||packet.route.owner_epoch!=lease.info().peer.incarnation))
   ||(!found&&packet.route!=expected.packet.route){return Err(Error::Protocol);}
  if Instant::now()>=expected.at{
   let expected=entry.remove();drop(waiting);finish(expected,Err(Error::Timeout),None);return Ok(());
  }
  if packet.kind==Kind::Reply&&packet.body.len()>expected.reply_limit{
   let expected=entry.remove();drop(waiting);
   drop(packet);drop(credit);
   finish(expected,Err(Error::Limit),None);return Ok(());
  }
  // Decode before removing custody: a malformed response closes this peer
  // and completes every waiting operation through the usual failure path.
  let answer=match packet.kind{
   Kind::Found|Kind::Spawned=>Answer::Found(Binding{peer:name.clone(),connection_id:session,address:packet.route,actor_type:packet.actor,version:packet.version,directory:packet.directory}),
   Kind::Stopped=>Answer::Stopped(packet.body[0]!=0),Kind::GroupChanged=>Answer::GroupChanged(packet.body[0]!=0),
   Kind::GroupMembers=>Answer::Members(groups::decode_members(&packet,name,&lease)?),
   Kind::Released=>{
    let reply=crate::release::Reply::decode(&packet.body)?;let command=crate::release::Command::decode(&expected.packet.body)?;
    if reply.transaction!=command.transaction||reply.release!=command.release{return Err(Error::Protocol);}Answer::Release(reply)
   },
   Kind::Reply=>Answer::Reply(packet.body),Kind::Error=>Answer::Rejected(String::from_utf8(packet.body).map_err(|_|Error::Protocol)?),_=>return Err(Error::Protocol),
  };
  let mut expected=entry.remove();drop(waiting);measured.record(crate::perf::Stage::ReplyMatch);
  let actual_bytes=match &answer{Answer::Reply(body)=>body.len(),Answer::Rejected(msg)=>msg.len(),_=>0};
  if expected.bytes.settle(actual_bytes).is_err(){
   drop(answer);drop(credit);
   finish(expected,Err(Error::Full),None);return Ok(());
  }
  finish(expected,Ok(answer),Some(credit));return Ok(());
 }
 // Replies have one completion owner. Only incoming work that may share
 // custody with a retriable write needs a reference-counted allocation.
 let credit=ReceiveCredit{_custody:Arc::new(credit)};
 if packet.route.owner!=shared.local.id||packet.route.owner_epoch!=shared.local.incarnation{return Err(Error::Protocol);}
 if packet.kind==Kind::Release{
  if packet.route!=control(&shared.local){return Err(Error::Protocol);}
  if !lock(&shared.release_peers).contains(name){return reject(shared,name,session,packet,"release coordinator is not authorized",&credit);}
  let command=crate::release::Command::decode(&packet.body)?;
  let operation=IncomingKind::Release{scope:packet.name.clone(),command};
  let binding=Binding{peer:shared.local.name.clone(),connection_id:0,address:packet.route,actor_type:packet.actor,version:packet.version,directory:packet.directory};
  return admit(shared,&shared.incoming[peer.ingress],&lease,packet,credit,binding,operation);
 }
 if matches!(packet.kind,Kind::GroupJoin|Kind::GroupLeave|Kind::GroupQuery){return groups::receive(shared,name,session,packet,credit);}
 if packet.kind==Kind::Spawn{
  if packet.route!=control(&shared.local){return Err(Error::Protocol);}
  let operation=IncomingKind::Spawn{entry:packet.name.clone(),release:packet.body[..32].try_into().map_err(|_|Error::Protocol)?,initializer:(packet.handler!=0).then_some(packet.handler)};
  let binding=Binding{peer:shared.local.name.clone(),connection_id:0,address:packet.route,actor_type:packet.actor,version:packet.version,directory:packet.directory};
  return admit(shared,&shared.incoming[peer.ingress],&lease,packet,credit,binding,operation);
 }
 // The process group directory uses the normal authenticated, credited RPC
 // path. A peer without this read-only service returns its usual stale route.
 if packet.kind == Kind::Call && pg::is_directory(&packet, &shared.local) {
  let body = match pg::answer(shared,&packet.body) {
   Ok(bytes)=>bytes, Err(_)=>return reject(shared,name,session,packet,"invalid pg directory query",&credit),
  };
  let mut reply=packet.header();reply.kind=Kind::Reply;reply.ttl=0;reply.body=body;
  return enqueue_credited(shared,name,session,&reply,None,None,Some(credit));
 }
 let exports=read_lock(&shared.exports);
 if packet.kind==Kind::Lookup{
  if packet.route!=control(&shared.local){return Err(Error::Protocol);}
  if let Some(export)=exports.get(&packet.name){
   if export.binding.actor_type!=packet.actor||export.binding.version!=packet.version||export.binding.directory!=packet.directory{drop(exports);return reject(shared,name,session,packet,"remote schema mismatch",&credit);}
   let mut found=packet;found.kind=Kind::Found;found.ttl=0;found.name.clear();found.route=export.binding.address;drop(exports);return enqueue_credited(shared,name,session,&found,None,None,Some(credit.clone()));
  }drop(exports);return reject(shared,name,session,packet,"remote export not found",&credit);
 }
 let Some(export)=exports.get_by_addr(&packet.route) else{drop(exports);return reject(shared,name,session,packet,"remote route is stale",&credit);};
 if export.binding.actor_type!=packet.actor||export.binding.version!=packet.version||export.binding.directory!=packet.directory||(packet.kind!=Kind::Stop&&!export.handlers.contains(&packet.handler)){drop(exports);return reject(shared,name,session,packet,"remote handler rejected",&credit);}
 let binding=export.binding.clone();drop(exports);
 let operation=if packet.kind==Kind::Stop{IncomingKind::Stop}else{IncomingKind::Call};
 admit(shared,&shared.incoming[peer.ingress],&lease,packet,credit,binding,operation)
}
fn admit(shared:&Arc<Shared>,inbox:&inbox::Sender<Incoming>,lease:&PeerLease,packet:Packet,credit:ReceiveCredit,binding:Binding,operation:IncomingKind)->Result<(),Error>{
 let name=lease.info().peer.name.clone();let session=lease.connection_id();
 let bytes=match Bytes::reserve(&shared.incoming_bytes,packet.body.len(),shared.byte_budget){Ok(bytes)=>bytes,Err(_)=>return reject(shared,&name,session,packet,"remote mailbox full",&credit)};
 let mut packet=packet;let payload=std::mem::take(&mut packet.body);
 let incoming=Incoming{operation,peer:name,connection_id:session,reference:packet.reference,binding,handler:packet.handler,payload,deadline:Instant::now()+Duration::from_millis(u64::from(packet.ttl)),shared:Arc::clone(shared),session_live:lease.open_flag(),packet,_bytes:bytes,_credit:credit,queued_at:crate::perf::Marker::new()};
 // Lease/credit admission was validated together above. Publication need not
 // hold peer.state while waking the consumer: Endpoint revalidates the exact
 // session on dequeue, so replacement between validation and publication
 // only leaves a bounded stale item to discard, never an executable old call.
 let admitted=inbox.try_send(incoming);
 match admitted{
  Ok(())=>Ok(()),
  Err(TrySendError::Full(incoming))=>{let packet=incoming.packet.header();reject(shared,&incoming.peer,session,packet,"remote mailbox full",&incoming._credit)},
  Err(TrySendError::Disconnected(incoming))=>{let packet=incoming.packet.header();reject(shared,&incoming.peer,session,packet,"remote service closed",&incoming._credit)},
 }
}
