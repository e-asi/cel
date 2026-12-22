//! Local administrator controls. No node packet carries a path or code.
use super::*;
use std::collections::{HashMap,BTreeSet};
use ed25519_dalek::VerifyingKey;
pub(super) struct Watch{
 options:crate::spawn::Options,keys:HashMap<String,VerifyingKey>,last:Option<Vec<u8>>,last_error:Option<String>,
}
impl Watch{
 pub(super) fn new(options:Option<crate::spawn::Options>)->crate::Result<Option<Self>>{
  options.map(|options|{
   let keys=crate::spawn::trusted_keys(&options.trusted)?;
   Ok(Self{options,keys,last:None,last_error:None})
  }).transpose()
 }
 fn bytes(&self)->crate::Result<Vec<u8>>{crate::spawn::bounded_file(&self.options.bundles[0],2*1024*1024)}
 pub(super) fn check(&self,plan:&crate::resident::Plan,handlers:Option<&BTreeSet<u32>>)->crate::Result<()>{
  let candidate=plan.prepare_signed_publication(&self.bytes()?,&self.keys,self.options.allow.first().unwrap(),self.options.minimum_counter)?;
  if handlers.is_some_and(|handlers|!candidate.matches_export_handlers(handlers)){
   return Err(vec![Diagnostic::new("publish","E_PUBLISH_HANDLERS","signed Handler exposure must match the configured export")]);
  }Ok(())
 }
 pub(super) fn prepare(&self,session:&crate::resident::Session)->crate::Result<crate::resident::PreparedPublication>{
  session.prepare_signed_publication(&self.bytes()?,&self.keys,self.options.allow.first().unwrap(),self.options.minimum_counter)
 }
 pub(super) fn poll(&mut self,session:&crate::resident::Session)->Option<crate::Result<crate::resident::PreparedPublication>>{
  self.poll_with(|bytes,keys,entry,floor|session.prepare_signed_publication(bytes,keys,entry,floor))
 }
 pub(super) fn poll_factory(&mut self,factory:&crate::spawn::Host)->Option<crate::Result<crate::resident::PreparedPublication>>{
  self.poll_with(|bytes,keys,entry,floor|factory.prepare_entry_publication(bytes,keys,entry,floor))
 }
 pub(super) fn check_factory(&self,catalog:&crate::spawn::Catalog)->crate::Result<()>{
  catalog.prepare_entry_publication(&self.bytes()?,&self.keys,self.options.allow.first().unwrap(),self.options.minimum_counter).map(|_|())
 }
 fn poll_with(&mut self,prepare:impl FnOnce(&[u8],&HashMap<String,VerifyingKey>,&str,u64)->crate::Result<crate::resident::PreparedPublication>)->Option<crate::Result<crate::resident::PreparedPublication>>{
  let bytes=match self.bytes(){Ok(bytes)=>bytes,Err(errors)=>{
   let message=errors.iter().map(|error|error.message.as_str()).collect::<Vec<_>>().join("; ");
   if self.last_error.as_ref()==Some(&message){return None;}self.last_error=Some(message);return Some(Err(errors));
  }};
  self.last_error=None;if self.last.as_ref()==Some(&bytes){return None;}
  let candidate=prepare(&bytes,&self.keys,self.options.allow.first().unwrap(),self.options.minimum_counter);
  self.last=Some(bytes);Some(candidate)
 }
}
pub(super) fn report(result:crate::Result<crate::resident::Publication>)->std::result::Result<String,()>{
 let mut json=Json::new();json.raw("{\"event\":\"publication\",")?;
 match result{
  Ok(report)=>{
   json.raw("\"ok\":true,\"release\":")?;json.string(&crate::spawn::release_hex(&report.release_id))?;
   json.raw(&format!(",\"counter\":\"{}\",\"schemaVersion\":{},\"revision\":\"{}\",\"actors\":{},\"keyId\":",report.release_counter,report.schema_version,report.revision,report.actors))?;json.string(&report.key_id)?;
   if let Some(binding)=report.binding{json.raw(&format!(",\"actorSlot\":\"{}\",\"generation\":\"{}\",\"directory\":",binding.address.slot,binding.address.generation))?;json.string(&crate::spawn::release_hex(&binding.directory))?;}
   json.raw(",\"bindings\":[")?;
   for(index,binding)in report.bindings.iter().enumerate(){if index>0{json.raw(",")?;}json.raw(&format!("{{\"actorSlot\":\"{}\",\"generation\":\"{}\",\"schemaVersion\":{},\"directory\":",binding.address.slot,binding.address.generation,binding.version))?;json.string(&crate::spawn::release_hex(&binding.directory))?;json.raw("}")?;}json.raw("]")?;
  },
  Err(errors)=>{
   json.raw("\"ok\":false,\"diagnostics\":[")?;
   for(index,error)in errors.iter().enumerate(){if index>0{json.raw(",")?;}json.raw("{\"code\":")?;json.string(&error.code)?;json.raw(",\"message\":")?;json.string(&error.message)?;json.raw("}")?;}json.raw("]")?;
  },
 }json.raw("}")?;Ok(json.text)
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn signed_publication_cli_requires_explicit_complete_admin_configuration(){
  let args=|items:&[&str]|items.iter().map(|item|item.to_string()).collect::<Vec<_>>();
  let valid=["serve","counter.cer","--actor","Counter","--upgrade-bundle","release.arb","--upgrade-trust","release=release.pub","--upgrade-entry","counter"];
  assert!(arguments(&args(&valid)).is_ok());
  for extra in [&["--upgrade-min-counter","0"][..],&["--upgrade-bundle","other.arb"][..],&["--upgrade-trust","release=other.pub"][..]]{
   let mut input=args(&valid);input.extend(args(extra));assert!(arguments(&input).is_err());
  }
  assert!(arguments(&args(&["serve","counter.cer","--actor","Counter","--upgrade-entry","counter"])).is_err());
  assert!(arguments(&args(&["run","counter.cer","--upgrade-bundle","release.arb","--upgrade-trust","release=release.pub","--upgrade-entry","counter"])).is_err());
  assert!(arguments(&args(&["serve","counter.cer","--actor","Counter","--schema-version","2"])).is_ok());
  assert!(arguments(&args(&["serve","counter.cer","--actor","Counter","--schema-version","0"])).is_err());
  // F4 permits a run client to select the remote Actor contract version.
  assert!(arguments(&args(&["run","counter.cer","--schema-version","2"])).is_ok());
  assert!(arguments(&args(&["run","counter.cer","--schema-version","0"])).is_err());
  assert!(arguments(&args(&["serve","counter.cer","--actor","Counter","--upgrade-spawn"])).is_err());
  let pool=["serve-node","factory.cer","--actor","Factory","--export","factory","--export-handler","Health","--node","beta@host-b","--accept","alpha@host-a","--local-dev","--spawn-bundle","old.arb","--spawn-trust","release=release.pub","--spawn-allow","worker","--upgrade-bundle","new.arb","--upgrade-trust","release=release.pub","--upgrade-entry","worker","--upgrade-spawn"];
  assert!(arguments(&args(&pool)).is_ok());
 }
 #[test]
 fn signed_publication_watch_deduplicates_failures_and_accepts_replaced_bytes(){
  use std::fs;
  let root=std::env::temp_dir().join(format!("cel-publish-watch-{}-{}",std::process::id(),cel_mailbox::Reference::fresh().unwrap().parts()[2]));
  fs::create_dir(&root).unwrap();let bundle_path=root.join("next.arb");let key_path=root.join("publisher.pub");
  let key=ed25519_dalek::SigningKey::from_bytes(&[84;32]);fs::write(&key_path,key.verifying_key().as_bytes()).unwrap();
  let source=include_str!("../../../examples/signed-hot-update/package/src/counter.cer");
  let entries=crate::spawn::build_bytecode_bundle_entries(&[("src/counter.cer",source)],Some(include_bytes!("../../../examples/signed-hot-update/package/metadata/spawn-entries.txt"))).unwrap();
  let bundle=cel_arb::Bundle{manifest:vec![],target:crate::spawn::TARGET.into(),abi_major:crate::spawn::ABI_MAJOR,entries};
  let options=crate::spawn::Options{bundles:vec![bundle_path.clone()],trusted:vec![("publisher".into(),key_path.clone())],allow:["counter".into()].into_iter().collect(),..Default::default()};
  let mut watch=Watch::new(Some(options)).unwrap().unwrap();
  let mut session=crate::resident::Plan::compile(include_str!("../../../examples/signed-hot-update/v1.cer"),"Counter",crate::resident::Config::default()).unwrap().start().unwrap();
  assert!(watch.poll(&session).unwrap().is_err());assert!(watch.poll(&session).is_none());
  fs::write(&bundle_path,b"invalid").unwrap();assert!(watch.poll(&session).unwrap().is_err());assert!(watch.poll(&session).is_none());
  fs::write(&bundle_path,cel_arb::sign(&bundle,&key,"publisher",7).unwrap()).unwrap();
  let candidate=watch.poll(&session).unwrap().unwrap();session.publish_signed(candidate).unwrap();assert!(watch.poll(&session).is_none());
  assert_eq!(session.request("Add(1)").unwrap().outcome.reply,Some(Value::I64(101)));
  session.shutdown();fs::remove_file(bundle_path).unwrap();fs::remove_file(key_path).unwrap();fs::remove_dir(root).unwrap();
 }
}
