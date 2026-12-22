//! Verified, preinstalled `cel-bytecode-v2` (`CCM2`) entries. No remote packet carries code.
use std::collections::{BTreeMap,BTreeSet,HashMap};
use std::path::{Path,PathBuf};
use std::io::Read;
use ed25519_dalek::VerifyingKey;
use crate::{resident,Diagnostic};
#[path="spawn_host.rs"] mod host;
pub use host::{Host,SpawnOutcome};
pub const TARGET:&str="cel-bytecode-v2";
pub const ABI_MAJOR:u32=2;
pub const DESCRIPTOR:&str="metadata/spawn-entries.txt";

/// Derive a canonical module name from a relative `.cer` / `.ccm` bundle entry path.
pub fn module_name_from_entry_path(rel_path:&str)->String{
 let trimmed=rel_path.strip_prefix("src/").or_else(||rel_path.strip_prefix("modules/")).unwrap_or(rel_path);
 let stem=trimmed.strip_suffix(".cer").or_else(||trimmed.strip_suffix(".ccm")).unwrap_or(trimmed);
 stem.replace(['/','\\'],".")
}

/// Compile a single `.cer` source into deterministic, `SRCT`-stripped `CCM2` bytes
/// (with default private symbol erasure) for `cel-bytecode-v2` signed bundles.
pub fn encode_source_ccm2(rel_path:&str,source:&str)->Result<(String,Vec<u8>),String>{
 crate::check_source(source).map_err(|errs|errs.into_iter().map(|e|format!("{}: {}",e.code,e.message)).collect::<Vec<_>>().join("; "))?;
 let module_name=module_name_from_entry_path(rel_path);
 let (prog,macros)=celc_parser::parse_module_file_with_macros(source,Path::new(rel_path),&Default::default())
  .map_err(|errs|errs.into_iter().map(|e|e.message).collect::<Vec<_>>().join("; "))?;
 let (anon_prog,_)=celc_parser::ccm_codec::anonymize_private_symbols(&prog,&module_name);
 let bytes=celc_parser::ccm_codec::encode_ccm2_prepared(
  &celc_parser::ccm_codec::Ccm2EncodeInput{
   module_name:&module_name,
   program:&prog,
   exported_macros:&macros,
   macro_refs:&[],
   referenced_modules:&[],
   artifact_info_json:"",
   source_digest64:celc_parser::ccm_codec::fnv1a64(source.as_bytes()),
   deterministic:true,
   include_line_table:true,
   include_debug_locals:false,
   strip_private_symbols:true,
   embedded_source:None,
  },
  &anon_prog,
 );
 Ok((module_name,bytes))
}

/// Compile `(relative_path, source_str)` pairs and optional `metadata/spawn-entries.txt`
/// into `cel-bytecode-v2` `cel_arb::Entry` records (`modules/<mod>.ccm`).
pub fn build_bytecode_bundle_entries(
 sources:&[(&str,&str)],
 descriptor:Option<&[u8]>,
)->Result<BTreeMap<String,cel_arb::Entry>,String>{
 let mut entries=BTreeMap::new();
 for &(rel_path,source) in sources{
  let (mod_name,ccm_bytes)=encode_source_ccm2(rel_path,source)?;
  entries.insert(format!("modules/{mod_name}.ccm"),cel_arb::Entry{kind:2,bytes:ccm_bytes});
 }
 if let Some(desc)=descriptor{
  entries.insert(DESCRIPTOR.into(),cel_arb::Entry{kind:2,bytes:desc.to_vec()});
 }
 Ok(entries)
}

#[derive(Clone,Debug)]
pub struct Options{pub bundles:Vec<PathBuf>,pub trusted:Vec<(String,PathBuf)>,pub allow:BTreeSet<String>,pub minimum_counter:u64,pub capacity:usize}
impl Default for Options{fn default()->Self{Self{bundles:vec![],trusted:vec![],allow:BTreeSet::new(),minimum_counter:1,capacity:32}}}
fn error(code:&'static str,message:impl Into<String>)->Vec<Diagnostic>{vec![Diagnostic::new("spawn",code,message)]}
fn identifier(value:&str)->bool{!value.is_empty()&&value.len()<=128&&value.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-'))}
pub(crate) fn bounded_file(path:&Path,max:usize)->Result<Vec<u8>,Vec<Diagnostic>>{
 let file=std::fs::File::open(path).map_err(|e|error("E_SPAWN_INPUT",e.to_string()))?;let mut bytes=vec![];
 file.take((max+1) as u64).read_to_end(&mut bytes).map_err(|e|error("E_SPAWN_INPUT",e.to_string()))?;
 if bytes.len()>max{return Err(error("E_SPAWN_LIMIT","spawn input exceeds size limit"));}Ok(bytes)
}
pub fn release_from_hex(text:&str)->Result<[u8;32],String>{
 if text.len()!=64{return Err("release ID requires 64 hexadecimal digits".into());}let mut bytes=[0;32];
 fn digit(b:u8)->Option<u8>{match b{b'0'..=b'9'=>Some(b-b'0'),b'a'..=b'f'=>Some(b-b'a'+10),b'A'..=b'F'=>Some(b-b'A'+10),_=>None}}
 for(index,pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate(){bytes[index]=digit(pair[0]).zip(digit(pair[1])).map(|(a,b)|a*16+b).ok_or("invalid release ID")?;}
 if bytes==[0;32]{return Err("release ID must be pinned".into());}Ok(bytes)
}
pub fn release_hex(bytes:&[u8;32])->String{bytes.iter().map(|b|format!("{b:02x}")).collect()}
impl Options{
 pub fn enabled(&self)->bool{!self.bundles.is_empty()}
 pub fn validate(&self)->Result<(),Vec<Diagnostic>>{
  if self.bundles.is_empty()||self.trusted.is_empty()||self.allow.is_empty()||self.minimum_counter==0||self.capacity==0{
   return Err(error("E_SPAWN_CONFIG","spawn requires non-empty bundles/trusted keys/allowed entries, positive counter floor and capacity"));
  }
  let mut keys=BTreeSet::new();for(id,_)in &self.trusted{if !identifier(id)||!keys.insert(id){return Err(error("E_SPAWN_CONFIG","invalid or duplicate spawn trust key ID"));}}
  if self.allow.iter().any(|name|!identifier(name)){return Err(error("E_SPAWN_CONFIG","invalid allowed spawn entry"));}Ok(())
 }
}
struct Descriptor{key:String,source:String,actor:String,limit:usize,handlers:Vec<String>,io:bool,initializer:Option<String>}
fn descriptors(bytes:&[u8])->Result<Vec<Descriptor>,Vec<Diagnostic>>{
 if !bytes.is_ascii(){return Err(error("E_SPAWN_DESCRIPTOR","invalid spawn descriptor"));}
 let text=std::str::from_utf8(bytes).unwrap();let mut lines=text.lines();
 if lines.next()!=Some("CEL-SOURCE-SPAWN-1"){return Err(error("E_SPAWN_DESCRIPTOR","unsupported spawn descriptor version"));}
 let mut entries=vec![];let mut names=BTreeSet::new();
 for line in lines{
  if line.is_empty(){continue;}let fields=line.split('|').collect::<Vec<_>>();
  if fields.len()!=7||!identifier(fields[0])||!identifier(fields[2])||!names.insert(fields[0].to_string()){return Err(error("E_SPAWN_DESCRIPTOR","invalid or duplicate entry descriptor"));}
  let limit=fields[3].parse::<usize>().map_err(|_|error("E_SPAWN_DESCRIPTOR","invalid entry capacity"))?;
  let handlers=fields[4].split(',').map(str::to_string).collect::<Vec<_>>();
  if limit==0||handlers.is_empty()||handlers.iter().any(|name|!identifier(name))
   ||!matches!(fields[5],"no-io"|"io")||!(fields[6]=="-"||identifier(fields[6])){return Err(error("E_SPAWN_DESCRIPTOR","invalid entry permissions/handlers/capacity"));}
  entries.push(Descriptor{key:fields[0].into(),source:fields[1].into(),actor:fields[2].into(),limit,handlers,io:fields[5]=="io",initializer:(fields[6]!="-").then(||fields[6].into())});
 }if entries.is_empty(){return Err(error("E_SPAWN_DESCRIPTOR","empty spawn descriptor"));}Ok(entries)
}
pub(crate) fn deployment_sources(bytes: &[u8]) -> Result<Vec<String>, Vec<Diagnostic>> {
    Ok(descriptors(bytes)?.into_iter().map(|entry| entry.source).collect())
}

#[derive(Clone)]
pub struct Entry{pub key:String,pub release:[u8;32],pub key_id:String,pub counter:u64,pub limit:usize,pub handlers:BTreeSet<u32>,pub initializer:Option<u32>,pub(crate) program:celc_parser::Program,pub(crate) ccm_modules:BTreeMap<String,Vec<u8>>,pub(crate) io:bool,plan:resident::Plan}
impl Entry{pub fn actor(&self)->&str{self.plan.actor_name()}pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{self.plan.contract()}}
pub struct Catalog{entries:BTreeMap<String,Entry>,pub capacity:usize}
impl Catalog{
 pub fn empty()->Self{Self{entries:BTreeMap::new(),capacity:0}}
 pub fn entries(&self)->impl Iterator<Item=&Entry>{self.entries.values()}
 pub fn load(options:&Options,config:resident::Config)->Result<Self,Vec<Diagnostic>>{
  options.validate()?;let trusted=trusted_keys(&options.trusted)?;
  let mut catalog=Self{entries:BTreeMap::new(),capacity:options.capacity};
  for path in &options.bundles{
   let bytes=std::fs::read(path).map_err(|e|error("E_SPAWN_INPUT",e.to_string()))?;catalog.add_signed(&bytes,&trusted,options,&config)?;
  }
  if options.allow.iter().any(|key|!catalog.entries.contains_key(key)){return Err(error("E_SPAWN_ALLOW","allowed entry was not found in verified packages"));}Ok(catalog)
 }
}
pub(crate) fn trusted_keys(paths:&[(String,PathBuf)])->Result<HashMap<String,VerifyingKey>,Vec<Diagnostic>>{
  let mut trusted=HashMap::new();
  for(id,path)in paths{
   let bytes=bounded_file(path,128)?;let raw:[u8;32]=if bytes.len()==32{bytes.try_into().unwrap()}else{
    let text=std::str::from_utf8(&bytes).map_err(|_|error("E_SPAWN_KEY","public key must be raw 32 bytes or hexadecimal"))?.trim();
    if text.len()!=64{return Err(error("E_SPAWN_KEY","public key requires 64 hexadecimal digits"));}
    let mut raw=[0;32];for(i,pair)in text.as_bytes().as_chunks::<2>().0.iter().enumerate(){raw[i]=u8::from_str_radix(std::str::from_utf8(pair).map_err(|_|error("E_SPAWN_KEY","invalid public key"))?,16).map_err(|_|error("E_SPAWN_KEY","invalid public key"))?;}raw
   };
   let key=VerifyingKey::from_bytes(&raw).map_err(|_|error("E_SPAWN_KEY","invalid Ed25519 public key"))?;trusted.insert(id.clone(),key);
  }
  Ok(trusted)
}
impl Catalog{
 fn add_signed(&mut self,bytes:&[u8],trusted:&HashMap<String,VerifyingKey>,options:&Options,config:&resident::Config)->Result<(),Vec<Diagnostic>>{
   self.add_signed_schema(bytes,trusted,options,config,1)
 }
 pub(crate) fn add_signed_schema(&mut self,bytes:&[u8],trusted:&HashMap<String,VerifyingKey>,options:&Options,config:&resident::Config,schema:u32)->Result<(),Vec<Diagnostic>>{
   self.add_signed_schema_aligned(bytes,trusted,options,config,schema,None)
 }
 /// Verify the signed descriptor against the final, aligned contract.
 /// Initial installs use the remote-spawn profile; publications retain
 /// the actual running host profile and its existing permissions.
 pub(crate) fn add_signed_schema_aligned(&mut self,bytes:&[u8],trusted:&HashMap<String,VerifyingKey>,options:&Options,config:&resident::Config,schema:u32,previous:Option<&cel_nested_vm::local_actor::Catalog>)->Result<(),Vec<Diagnostic>>{
   let verified=cel_arb::verify(bytes,trusted,options.minimum_counter).map_err(|e|error("E_SPAWN_SIGNATURE",format!("spawn package verification failed: {e:?}")))?;
   let bundle=verified.bundle();
   if bundle.target!=TARGET||bundle.abi_major!=ABI_MAJOR||bundle.entries.values().any(|entry|!matches!(entry.kind,1|2)){
    return Err(error("E_SPAWN_PROFILE","spawn requires a signed cel-bytecode-v2 bundle"));
   }
   let mut ccm_pool:BTreeMap<String,Vec<u8>>=BTreeMap::new();
   for (ename,e) in &bundle.entries{
    if e.kind==2&&celc_parser::ccm_codec::is_ccm2_bytes(&e.bytes){
     if let Ok((hdr,_))=celc_parser::ccm_codec::peek_ccm2_summary(&e.bytes,None){
      ccm_pool.insert(hdr.module_name,e.bytes.clone());
     }else if let Some(stem)=ename.strip_prefix("modules/").and_then(|s|s.strip_suffix(".ccm")){
      ccm_pool.insert(stem.to_owned(),e.bytes.clone());
     }
    }
   }
   let metadata=bundle.entries.get(DESCRIPTOR).ok_or_else(||error("E_SPAWN_DESCRIPTOR","signed spawn descriptor is missing"))?;
   for descriptor in descriptors(&metadata.bytes)?{
    if !options.allow.contains(&descriptor.key){continue;}
    if self.entries.contains_key(&descriptor.key){return Err(error("E_SPAWN_DESCRIPTOR","duplicate allowed entry across packages"));}
    let mod_stem=module_name_from_entry_path(&descriptor.source);
    let raw_entry=bundle.entries.get(&descriptor.source).filter(|entry|entry.kind==2)
     .or_else(||bundle.entries.get(&format!("modules/{mod_stem}.ccm")).filter(|entry|entry.kind==2))
     .ok_or_else(||error("E_SPAWN_SOURCE","signed CCM2 module entry is missing"))?;
    let mut entry_config=config.clone();
    if previous.is_none(){entry_config.attached_node=true;entry_config.runtime.node=None;}
    if descriptor.io&&entry_config.runtime.io.is_none(){return Err(error("E_SPAWN_IO","signed entry requests I/O but host did not authorize it"));}
    if !descriptor.io{entry_config.runtime.io=None;}
    let image=std::sync::Arc::new(cel_code_lifetime::CodeImage::new(verified.release_counter(),verified.release_id(),schema,()));
    let decoded=celc_parser::ccm_codec::decode_ccm2(&raw_entry.bytes,None).map_err(|e|error("E_SPAWN_SOURCE",format!("invalid signed CCM2 module: {e}")))?;
    let program_copy=decoded.program.clone();
    let plan=resident::Plan::compile_program_image_aligned(decoded.program,Some(&ccm_pool),&descriptor.actor,entry_config,image,previous)?;
    let contract=plan.contract();let mut handlers=BTreeSet::new();
    let resolve=|name:&str|contract.handlers.iter().find(|h|h.name==name||h.id.to_string()==name).map(|h|h.id).ok_or_else(||error("E_SPAWN_HANDLER","signed entry names an unknown Handler"));
    for name in descriptor.handlers{let id=resolve(&name)?;if !handlers.insert(id){return Err(error("E_SPAWN_HANDLER","duplicate signed Handler"));}
     crate::asynchronous::validate_remote_handler(contract,id)?;
    }
    let initializer=descriptor.initializer.as_deref().map(resolve).transpose()?;
    if let Some(id)=initializer{
     let handler=contract.handlers.iter().find(|handler|handler.id==id).unwrap();use celc_mir::sum_layout::ValueShape as S;
     if handlers.contains(&id)||!matches!(handler.output.as_ref(),Some(S::Result(ok,err)) if **ok==S::Bool&&**err==S::HeapText){return Err(error("E_SPAWN_INITIALIZER","initializer must return Result<bool,String> and be excluded from exported Handlers"));}
     crate::asynchronous::validate_remote_handler(contract,id)?;
    }
    let key=descriptor.key;self.entries.insert(key.clone(),Entry{key,release:verified.release_id(),key_id:verified.key_id().into(),counter:verified.release_counter(),limit:descriptor.limit,handlers,initializer,program:program_copy,ccm_modules:ccm_pool.clone(),io:descriptor.io,plan});
   }
   Ok(())
 }
 pub(crate) fn take(&mut self,key:&str)->Option<Entry>{self.entries.remove(key)}
}
impl Entry{
 pub(crate) fn into_plan(self)->resident::Plan{self.plan}
 pub(crate) fn replace_plan(&mut self,plan:resident::Plan){self.plan=plan;}
}
impl Catalog{
 /// Prepare a replacement for one installed entry. Keep the administrator's
 /// existing remote exposure and capacity ceiling; new code cannot widen it.
 pub fn prepare_entry_publication(&self,bytes:&[u8],trusted:&HashMap<String,VerifyingKey>,entry:&str,minimum_counter:u64)->Result<resident::PreparedPublication,Vec<Diagnostic>>{
  let old=self.entries.get(entry).ok_or_else(||error("E_PUBLISH_ENTRY","unknown installed spawn entry"))?;
  let candidate=old.plan.prepare_signed_publication(bytes,trusted,entry,minimum_counter)?;
  let next=candidate.verified_entry();
  if old.handlers!=next.handlers||old.initializer!=next.initializer||next.limit>old.limit{return Err(error("E_PUBLISH_POLICY","pool publication must preserve initializer/exposure and not widen capacity"));}
  Ok(candidate)
 }
}

#[cfg(test)]
#[path="spawn_tests.rs"]
mod tests;
