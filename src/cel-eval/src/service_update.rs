//! Local signed-source watching for an already running service. Verification
//! and native compilation finish before the drain fence is installed.
use std::{collections::HashMap,sync::Arc,time::{Duration,Instant}};
use ed25519_dalek::VerifyingKey;
use cel_nested_vm::scheduled_actor::{Service,CatalogUpgrade,ReleasePhase};
use crate::{Runtime,Options,Diagnostic,Result,asynchronous::Prepared};
fn error(code:&str,message:impl Into<String>)->Vec<Diagnostic>{vec![Diagnostic::new("publish",code,message)]}
struct Pending{ticket:CatalogUpgrade,next:Prepared,key:String}
pub(crate) struct Watch{runtime:Runtime,options:Options,config:crate::spawn::Options,keys:HashMap<String,VerifyingKey>,last:Option<Vec<u8>>,last_error:Option<String>,at:Instant,pending:Option<Pending>}
impl Watch{
 pub(crate) fn new(runtime:&Runtime,options:&Options)->Result<Option<Self>>{
  let Some(config)=&runtime.service_update else{return Ok(None)};
  if runtime.service.is_none()||runtime.node.is_some()||runtime.actor.is_some(){return Err(error("E_SERVICE_UPDATE","signed service updates require a local service entry"));}
  config.validate()?;if config.bundles.len()!=1||config.allow.len()!=1{return Err(error("E_SERVICE_UPDATE","select one service bundle and entry"));}
  Ok(Some(Self{runtime:runtime.clone(),options:options.clone(),config:config.clone(),keys:crate::spawn::trusted_keys(&config.trusted)?,last:None,last_error:None,at:Instant::now(),pending:None}))
 }
 fn prepare(&self,current:&Prepared,bytes:&[u8])->Result<(Prepared,String)>{
  let mut runtime=self.runtime.clone();runtime.service_update=None;runtime.service=None;runtime.service_status_interval=None;
  let mut options=self.options.clone();options.deadline=None;
  let config=crate::resident::Config{options,runtime,..Default::default()};
  let mut catalog=crate::spawn::Catalog::empty();
  let mut selected=self.config.clone();selected.minimum_counter=selected.minimum_counter.max(current.image.version.checked_add(1).ok_or_else(||error("E_PUBLISH_VERSION","release counter exhausted"))?);
  let schema=current.image.state_schema.checked_add(1).ok_or_else(||error("E_PUBLISH_VERSION","schema exhausted"))?;
  catalog.add_signed_schema(bytes,&self.keys,&selected,&config,schema)?;
  let entry=catalog.take(self.config.allow.first().unwrap()).ok_or_else(||error("E_PUBLISH_ENTRY","signed service entry is missing"))?;
  crate::check_source(&entry.source)?;
  let context=celc_parser::SourceContext{file:&entry.source_file,synthetic_prefix_bytes:0,snippet:false};
  let (ast,_)=celc_parser::parse_source(&entry.source,context,&[],&Default::default())
    .map_err(|errors|error("E_PARSE",errors.into_iter().map(|e|e.message).collect::<Vec<_>>().join("; ")))?;
  let ast=celc_project::link_standard_imports(ast).map_err(|e|error("E_LINK",e.0))?;
  let image=Arc::new(cel_code_lifetime::CodeImage::new(entry.counter,entry.release,schema,()));
  let mut runtime=self.runtime.clone();
  if !entry.io{runtime.io=None;}
  let next=crate::asynchronous::prepare_image(ast,crate::Mode::Program,"main",&runtime,image)?;
  if current.result!=next.result{return Err(error("E_PUBLISH_COMPATIBILITY","service entry result changed"));}
  current.catalog.as_ref().unwrap().check_publication(next.catalog.as_ref().unwrap()).map_err(|e|error("E_PUBLISH_COMPATIBILITY",format!("{e:?}")))?;
  for(kind,handler)in current.service.as_ref().unwrap().control_handlers.iter().copied().chain(std::iter::once((current.plan.contract().actor_type_id,current.handler))){
   let old=current.catalog.as_ref().unwrap().plans().values().find(|plan|plan.contract().actor_type_id==kind).unwrap();
   let new=next.catalog.as_ref().unwrap().plans().values().find(|plan|plan.contract().actor_type_id==kind).unwrap();
   if !old.contract().state.is_empty()||!new.contract().state.is_empty()||old.handler_program(handler)!=new.handler_program(handler){return Err(error("E_PUBLISH_CONTROL","online control executable changed or is stateful; drain/restart that control flow"));}
  }
  Ok((next,entry.key_id))
 }
 pub(crate) fn check(&mut self,current:&Prepared)->Result<()>{let bytes=crate::spawn::bounded_file(&self.config.bundles[0],2*1024*1024)?;self.prepare(current,&bytes).map(|_|())}
 pub(crate) fn poll(&mut self,service:&Service,current:&mut Prepared)->Option<Result<crate::resident::Publication>>{
  if let Some(pending)=&mut self.pending{
   match pending.ticket.poll(){
    ReleasePhase::Released=>{
     let pending=self.pending.take().unwrap();
     let report=crate::resident::Publication{release_id:pending.next.image.release_id,release_counter:pending.next.image.version,schema_version:pending.next.image.state_schema,revision:pending.ticket.revisions().first().map_or(0,|(_,revision)|*revision),key_id:pending.key,binding:None,bindings:vec![],actors:pending.ticket.revisions().len()};
     *current=pending.next;return Some(Ok(report));
    },
    ReleasePhase::Failed(fault)=>{self.pending=None;return Some(Err(error("E_PUBLISH_APPLY",format!("{fault:?}"))));},_=>{},
   }return None;
  }
  if Instant::now()<self.at{return None;}self.at=Instant::now()+Duration::from_millis(100);
  let bytes=match crate::spawn::bounded_file(&self.config.bundles[0],2*1024*1024){Ok(bytes)=>bytes,Err(errors)=>{let text=format!("{errors:?}");if self.last_error.as_ref()!=Some(&text){self.last_error=Some(text);return Some(Err(errors));}return None;}};
  self.last_error=None;if self.last.as_ref()==Some(&bytes){return None;}self.last=Some(bytes.clone());
  let prepared=self.prepare(current,&bytes).and_then(|(next,key)|{
   let ticket=service.queue_catalog_upgrade(current.catalog.as_ref().unwrap().clone(),next.catalog.as_ref().unwrap().clone(),self.runtime.shutdown_grace).map_err(|e|error("E_PUBLISH_QUEUE",format!("{e:?}")))?;
   Ok(Pending{ticket,next,key})
  });
  match prepared{Ok(pending)=>{self.pending=Some(pending);None},Err(errors)=>Some(Err(errors))}
 }
}
#[cfg(test)]
#[path="service_update_tests.rs"] mod tests;
