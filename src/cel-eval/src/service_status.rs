//! Opt-in service diagnostics and explicit print output. State/registers and
//! cookies are never copied into snapshots or failure events.
use std::{io::Write,time::{Duration,Instant}};
use cel_nested_vm::scheduled_actor::Service;
use crate::{Runtime,Diagnostic,Result,asynchronous::Prepared};
pub(crate) fn validate(runtime:&Runtime)->Result<()>{
 if let Some(interval)=runtime.service_status_interval{
  if runtime.service.is_none()||interval<Duration::from_millis(100)||interval>Duration::from_secs(60){return Err(vec![Diagnostic::new("arguments","E_SERVICE_STATUS","service status requires --service and an interval of 100..60000 ms")]);}
 }Ok(())
}
#[derive(Clone,Copy)]
pub(crate) struct View<'a>{pub catalog:Option<&'a cel_nested_vm::local_actor::Catalog>,pub image:&'a cel_code_lifetime::CodeImage,pub native:bool}
impl<'a> From<&'a Prepared> for View<'a>{fn from(prepared:&'a Prepared)->Self{Self{catalog:prepared.catalog.as_deref(),image:&prepared.image,native:false}}}
pub(crate) fn validate_resident(runtime:&Runtime)->Result<()>{
 if runtime.service_status_interval.is_some_and(|at|at<Duration::from_millis(100)||at>Duration::from_secs(60)){return Err(vec![Diagnostic::new("arguments","E_SERVICE_STATUS","service status interval must be 100..60000 ms")]);}Ok(())
}
pub(crate) struct Watch{interval:Duration,next:Instant,started:Instant,stopping:bool,disabled:bool,node:Option<crate::node_status::Source>}
impl Watch{
 pub(crate) fn new(interval:Duration)->Self{Self{interval,next:Instant::now()+interval,started:Instant::now(),stopping:false,disabled:false,node:None}}
 pub(crate) fn attach_node(&mut self,node:crate::node_status::Source){self.node=Some(node);self.emit_node();}
 pub(crate) fn emit_node(&mut self){if self.disabled{return;}
if let Some(node)=&self.node{self.disabled= !node.encode().is_ok_and(|line|writeln!(std::io::stderr().lock(),"{line}").is_ok());}}
 pub(crate) fn emit(&mut self,event:&str,service:&Service,prepared:View<'_>,error:Option<&cel_nested_vm::eval::Error>){
  if self.disabled{return;}
  let encoded=encode(event,self.started.elapsed(),service,prepared,error.map(|error|error.to_string()));
  self.disabled=match encoded{Ok(line)=>writeln!(std::io::stderr().lock(),"{line}").is_err(),Err(())=>true};
  self.emit_node();
 }
 pub(crate) fn poll(&mut self,service:&Service,prepared:View<'_>,stopping:bool){
  self.events(service,prepared);
  if stopping&&!self.stopping{self.stopping=true;self.emit("service_stopping",service,prepared,None);}
  if Instant::now()>=self.next{self.next=Instant::now()+self.interval;self.emit("service_status",service,prepared,None);}
 }
 pub(crate) fn events(&mut self,service:&Service,prepared:View<'_>){
  if self.disabled{service.disable_events();return;}
  let batch=service.take_events();
  if batch.lost_logs>0||batch.lost_failures>0{
   let line=format!("{{\"event\":\"service_events_lost\",\"logs\":{},\"failures\":{}}}",batch.lost_logs,batch.lost_failures);
   if writeln!(std::io::stderr().lock(),"{line}").is_err(){self.disabled=true;service.disable_events();return;}
  }
  for event in batch.events{
   let line=encode_event(&event,prepared);
   if !line.is_ok_and(|line|writeln!(std::io::stderr().lock(),"{line}").is_ok()){self.disabled=true;service.disable_events();return;}
  }
 }
}
fn stack_json(stack:&[cel_nested_vm::owned_async::FrameLocation])->std::result::Result<String,()>{
 let q=crate::cli::quote_json;let mut text=String::from("[");
 for(index,frame)in stack.iter().enumerate(){if index>0{text.push(',');}text.push_str(&format!("{{\"function\":{},\"segment\":{},\"waitingFor\":{},\"block\":{},\"operation\":{},\"precision\":{}}}",q(&frame.function)?,frame.segment,frame.waiting_for.as_deref().map(q).transpose()?.unwrap_or_else(||"null".into()),frame.block.map_or_else(||"null".into(),|n|n.to_string()),frame.operation.map_or_else(||"null".into(),|n|n.to_string()),q(frame.precision)?));}
 text.push(']');Ok(text)
}
fn encode_event(event:&cel_nested_vm::service_events::Event,prepared:View<'_>)->std::result::Result<String,()>{
 use cel_nested_vm::service_events::Kind;let q=crate::cli::quote_json;let turn=&event.turn;
 let actor=prepared.catalog.as_ref().and_then(|catalog|catalog.plans().iter().find(|(_,plan)|plan.contract().actor_type_id==turn.actor_type).map(|(name,_)|name.as_str())).unwrap_or("entry");
 let mut text=format!("{{\"event\":{},\"sequence\":\"{}\",\"actorId\":\"{}\",\"actor\":{},\"handlerId\":{},\"handler\":{},\"turnId\":{},\"backend\":{},\"version\":\"{}\",\"schemaVersion\":{},\"release\":{}",q(if matches!(event.kind,Kind::Log{..}){"service_log"}else{"service_turn_failed"})?,event.sequence,turn.actor_id,q(actor)?,turn.handler_id,q(&turn.handler)?,if turn.invocation==0{"null".into()}else{format!("\"{}\"",turn.invocation)},q(if turn.native{"native"}else{"managed"})?,turn.version,turn.schema,q(&crate::spawn::release_hex(&turn.release))?);
 match &event.kind{
  Kind::Log{offset,text:output}=>text.push_str(&format!(",\"offset\":{offset},\"text\":{}",q(output)?)),
  Kind::Failure{error,phase,stack}=>text.push_str(&format!(",\"error\":{},\"phase\":{},\"stack\":{}",q(error)?,q(phase)?,stack_json(stack)?)),
 }
 text.push('}');Ok(text)
}
pub(crate) fn encode(event:&str,elapsed:Duration,service:&Service,prepared:View<'_>,error:Option<String>)->std::result::Result<String,()>{
 let q=crate::cli::quote_json;let wait=service.wait_stats();let life=service.lifecycle_stats();
 let mut text=format!("{{\"event\":{},\"elapsedMs\":{},\"backend\":{},\"version\":\"{}\",\"schemaVersion\":{},\"release\":{},\"error\":{},\"waits\":{{\"pending\":{},\"ready\":{},\"registered\":{},\"deadlineEntries\":{},\"replyBytes\":{},\"replyBudget\":{},\"closed\":{}}},\"lifecycle\":{{\"actors\":{},\"children\":{},\"starting\":{},\"backoff\":{},\"restarts\":{},\"exits\":{}}},\"shared\":{{\"live\":0,\"roots\":0,\"collected\":0}},\"io\":",
  q(event)?,elapsed.as_millis(),q(if prepared.native{"native"}else{"managed"})?,prepared.image.version,prepared.image.state_schema,q(&crate::spawn::release_hex(&prepared.image.release_id))?,error.as_deref().map(q).transpose()?.unwrap_or_else(||"null".into()),wait.pending,wait.ready,wait.registered,wait.deadline_entries,wait.reply_bytes,wait.reply_budget,wait.closed,life.actors,life.children,life.starting,life.backoff,life.restarts,life.exits);
 if let Some(io)=service.io_stats(){text.push_str(&format!("{{\"sockets\":{},\"inflight\":{},\"businessInflight\":{},\"requestBytes\":{},\"submitted\":{},\"delivered\":{},\"discarded\":{}}}",io.sockets,io.inflight,io.business_inflight,io.request_bytes,io.submitted,io.delivered,io.discarded));}else{text.push_str("null");}
 text.push_str(",\"actors\":[");
 for(index,actor)in service.diagnostics().iter().enumerate(){
  if index>0{text.push(',');}
  let name=prepared.catalog.as_ref().and_then(|catalog|catalog.plans().iter().find(|(_,plan)|plan.contract().actor_type_id==actor.actor_type).map(|(name,_)|name.as_str())).unwrap_or("entry");
  text.push_str(&format!("{{\"id\":\"{}\",\"actor\":{},\"status\":{},\"pending\":{},\"handler\":{},\"version\":{},\"schemaVersion\":{},\"release\":{},\"deadlineMs\":{},\"stack\":[",actor.id,q(name)?,q(actor.status)?,actor.pending.map_or_else(||"null".into(),|n|n.to_string()),actor.handler.as_deref().map(q).transpose()?.unwrap_or_else(||"null".into()),actor.code_version.map_or_else(||"null".into(),|n|format!("\"{n}\"")),actor.schema_version.map_or_else(||"null".into(),|n|n.to_string()),actor.release.as_ref().map(|id|q(&crate::spawn::release_hex(id))).transpose()?.unwrap_or_else(||"null".into()),actor.deadline_ms.map_or_else(||"null".into(),|n|n.to_string())));
  let stack=stack_json(&actor.stack)?;text.push_str(&stack[1..stack.len()-1]);
  text.push_str(&format!("],\"turnId\":{},\"directory\":{}}}",actor.turn_id.map_or_else(||"null".into(),|id|format!("\"{id}\"")),actor.directory_hash.as_ref().map(|hash|q(&crate::spawn::release_hex(hash))).transpose()?.unwrap_or_else(||"null".into())));
 }
 text.push_str("]}");Ok(text)
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn frozen_service_status_validates_embedding_options_and_keeps_check_only_quiet(){
  let source="fn main()->u64{return 0;}";
  for (service,milliseconds)in [(false,100),(true,99),(true,60001)]{
   let runtime=Runtime{check_only:true,service:service.then(Default::default),service_status_interval:Some(Duration::from_millis(milliseconds)),..Default::default()};
   let errors=crate::evaluate_with_runtime(source,crate::Mode::Program,crate::Options::default(),runtime).err().unwrap();assert!(errors.iter().any(|e|e.code=="E_SERVICE_STATUS"));
  }
  let runtime=Runtime{check_only:true,service:Some(Default::default()),service_status_interval:Some(Duration::from_millis(100)),..Default::default()};
  let checked=crate::evaluate_with_runtime(source,crate::Mode::Program,crate::Options::default(),runtime).unwrap();assert!(checked.checked_only);assert!(checked.outcome.output.is_empty());
 }
}
