//! One-CodeImage hybrid Actor profile (multiple LLVM async Handlers and
//! one or more LLVM synchronous Handlers), with both public C ABI
//! entry points living in the SAME signed native library.
//! Experimental: explicit Host dispatch is still required for async.
use std::path::Path;
use std::fmt::Write as _;
use std::collections::HashSet;
use cel_schema::{AsyncActorDirectory,AsyncStatePatchDirectory};
use celc_parser::{Item,Program};
use celc_native_async::actor_llvm;
use super::{CodegenError,GeneratedActor,llvm_guest};

pub struct HybridActor{
 pub generated:GeneratedActor,
 pub actor_llvm:String,
 pub async_llvm:String,
 pub build_script:String,
 pub async_contract:Vec<u8>,
 /// Canonical signed metadata for only handlers that mutate Actor
 /// state after await. Must be included in the SAME verified ARB as
 /// the multi-handler async snapshot directory and native CodeImage.
 pub async_patch_directory:Option<Vec<u8>>,
 pub async_handlers:Vec<String>,
}
pub fn generate(
 program:&Program,actor_name:&str,version:u32,root:&Path
)->Result<HybridActor,CodegenError>{
 let actor=program.items.iter().find_map(|item|match item{
  Item::Actor(a) if a.name==actor_name=>Some(a),_=>None
 }).ok_or_else(||CodegenError(format!("unknown Actor: {actor_name}")))?;
 let sync=actor.handlers.iter().filter(|h|!h.is_async).count();
 let async_names=actor.handlers.iter().filter(|h|h.is_async)
  .map(|h|h.name.clone()).collect::<Vec<_>>();
 if sync==0||async_names.is_empty(){
  return Err(CodegenError(
   "hybrid LLVM Actor requires >=1 sync and >=1 async Handler".into()
  ));
 }
 // The synchronous core only sees synchronous handlers. The async
 // core is built separately from the FULL original program to
 // validate Actor-wide Handler ID uniqueness and snapshot fields.
 let mut sync_program=program.clone();
 for item in &mut sync_program.items{
  if let Item::Actor(actor)=item{
   if actor.name==actor_name{
    actor.handlers.retain(|handler|!handler.is_async);
   }
  }
 }
 let mut sync=llvm_guest::generate(
  &sync_program,actor_name,version,root
 )?;
 // Each async Handler has its own signed frame fingerprint,
 // LLVM machine symbol and continuation-local state.
 let mut projects=Vec::new();
 let mut contracts=Vec::new();
 let mut patch_plans=Vec::new();
 let mut frame_ids=HashSet::new();
 let mut async_llvm=String::new();
 let mut native_dispatch=String::new();
 native_dispatch.push_str(r#"
mod __cel_native_async_handlers {
 use std::{collections::BTreeMap,ffi::c_void,panic::{catch_unwind,AssertUnwindSafe}};
 use cel_abi::{
  ActorHandle,ByteSpan,MutableByteSpan,NativeAsyncEvent,NativeAsyncOutcome,
  GuestStatus,GuestAsyncV1,
  CEL_ASYNC_MAGIC,CEL_ASYNC_MAJOR,CEL_ASYNC_MINOR,
  ASYNC_EVENT_START,ASYNC_EVENT_REPLY,ASYNC_EVENT_TIMEOUT,ASYNC_EVENT_CANCEL,
 };
 use cel_schema::{Value,encode,decode};
"#);
 for (index,name) in async_names.iter().enumerate(){
  let project=actor_llvm::generate(program,actor_name,name,version,root)
   .map_err(|error|CodegenError(error.0))?;
  if sync.generated.schema!=project.contract.schema||
     sync.generated.schema.type_id!=project.guest.generated.actor_type_id{
   return Err(CodegenError(
    "hybrid Actor native sync/async schema or type identity mismatch".into()
   ));
  }
  let mut async_source=project.guest.generated.source.clone();
  // Retired/awaiting handlers must return to their exact original
  // native machine, including after a new global default release.
  let frame_id=async_source.lines().find(|line|
   line.starts_with("const FRAME_ID:[u8;32]=")
  ).ok_or_else(||CodegenError("async handler has no stable frame ID".into()))?;
  if !frame_ids.insert(frame_id.to_owned()){
   return Err(CodegenError("duplicate native async frame identity".into()));
  }
  for (old,new) in [
   ("const FRAME_ID:[u8;32]=","pub(super) const FRAME_ID:[u8;32]="),
   ("unsafe extern \"C\" fn guest_resume(","pub(super) unsafe extern \"C\" fn guest_resume("),
   ("#[no_mangle]\\npub extern \"C\" fn cel_guest_v1",
    "pub(super) extern \"C\" fn private_sync_entry"),
   ("#[no_mangle]\\npub extern \"C\" fn cel_guest_async_v1",
    "pub(super) extern \"C\" fn private_async_entry")
  ]{
   let old=old.replace("\\n","\n");
   if !async_source.contains(&old){
    return Err(CodegenError(format!(
     "async GuestV1 bridge export changed: {old}"
    )));
   }
   async_source=async_source.replacen(&old,new,1);
  }
  writeln!(&mut native_dispatch,
   " mod handler_{index} {{\n{async_source}\n}}"
  ).unwrap();
  let llvm=&project.guest.llvm_ir;
  if index==0{
   async_llvm.push_str(llvm);
  }else{
   let def=llvm.find("define i32 @").ok_or_else(||CodegenError(
    "async LLVM module has no machine function".into()
   ))?;
   async_llvm.push('\n');
   async_llvm.push_str(&llvm[def..]);
  }
  contracts.push(project.contract.manifest()
   .map_err(|error|CodegenError(error.0))?);
  if let Some(patch)=project.state_patch.as_ref(){
   patch_plans.push(patch.clone());
  }
  projects.push(project);
 }
 // The directory is a SINGLE authenticated ARB metadata resource,
 // even when there are many asynchronous entry points. The Host
 // chooses the entry by MessageId, then creates a tagged START.
 let async_contract=AsyncActorDirectory{handlers:contracts}
  .encode(&sync.generated.schema)
  .map_err(|e|CodegenError(format!("invalid multi-async directory: {e:?}")))?;
 patch_plans.sort_by_key(|patch|patch.message_id);
 let async_patch_directory=if patch_plans.is_empty(){None}else{
  Some(AsyncStatePatchDirectory{patches:patch_plans}
   .encode(&sync.generated.schema)
   .map_err(|e|CodegenError(format!(
    "invalid signed hybrid Actor patch directory: {e:?}"
   )))?)
 };
 // Route START by signed MethodId. Awaiting frames instead carry an
 // exact frame fingerprint from their original Handler. Neither
 // routing decision depends on a mutable code pointer or Actor state.
 native_dispatch.push_str(r#"
 fn route(frame:ByteSpan,event:NativeAsyncEvent)->Result<(usize,Vec<u8>),()>{
  if frame.len==0||frame.ptr.is_null(){return Err(());}
  let bytes=unsafe{std::slice::from_raw_parts(frame.ptr,frame.len)};
  let Value::Record(mut fields)=decode(bytes).map_err(|_|())? else{return Err(());};
  match event.kind{
   ASYNC_EVENT_START=>{
    if fields.len()!=3{return Err(());}
    let Some(Value::U64(method))=fields.remove(&3) else{return Err(());};
    let selector=match method{
"#);
 for (i,contract) in projects.iter().enumerate(){
  writeln!(&mut native_dispatch,
   "     {} => {i},",contract.contract.message_id
  ).unwrap();
 }
 native_dispatch.push_str(r#"
     _=>return Err(()),
    };
    // Child GuestAsyncV1 remains ABI-compatible: remove only the
    // Hybrid MethodId before passing the canonical START Record.
    let inner=encode(&Value::Record(fields)).map_err(|_|())?;
    Ok((selector,inner))
   }
   ASYNC_EVENT_REPLY|ASYNC_EVENT_TIMEOUT|ASYNC_EVENT_CANCEL=>{
    if fields.len()!=5{return Err(());}
    let Some(Value::Bytes(frame_id))=fields.get(&5) else{return Err(());};
    let selector=if false{0}
"#);
 for (i,_) in projects.iter().enumerate(){
  writeln!(&mut native_dispatch,
   "    else if frame_id.as_slice()==handler_{i}::FRAME_ID.as_slice() {{ {i} }}"
  ).unwrap();
 }
 native_dispatch.push_str(r#"
    else{return Err(());};
    Ok((selector,bytes.to_vec()))
   }
   _=>Err(()),
  }
 }
 #[cfg(test)]
 mod route_tests{
  use super::*;
  fn event(kind:u32)->NativeAsyncEvent{
   NativeAsyncEvent{
    kind,reserved:0,request_id:0,
    payload:ByteSpan{ptr:std::ptr::null(),len:0}
   }
  }
  fn call_route(value:Value,kind:u32)->Result<(usize,Value),()>{
   let bytes=encode(&value).map_err(|_|())?;
   let frame=ByteSpan{ptr:bytes.as_ptr(),len:bytes.len()};
   let (selector,canonical)=route(frame,event(kind))?;
   Ok((selector,decode(&canonical).map_err(|_|())?))
  }
  #[test]
  fn signed_method_selector_is_removed_before_child_native_start(){
   for (method,index) in [
"#);
 for (i,contract) in projects.iter().enumerate(){
  writeln!(&mut native_dispatch,
   "    ({}u64,{i}usize),",contract.contract.message_id
  ).unwrap();
 }
 native_dispatch.push_str(r#"
   ]{
    let start=Value::Record(BTreeMap::from([
     (1,Value::U64(9)),(2,Value::Array(Vec::new())),
     (3,Value::U64(method))
    ]));
    let (selected,unwrapped)=call_route(start,ASYNC_EVENT_START).unwrap();
    assert_eq!(selected,index);
    let Value::Record(fields)=unwrapped else{panic!()};
    assert_eq!(fields.len(),2);
    assert!(!fields.contains_key(&3));
   }
   let invalid=Value::Record(BTreeMap::from([
    (1,Value::U64(9)),(2,Value::Array(Vec::new())),
    (3,Value::U64(u64::MAX))
   ]));
   assert!(call_route(invalid,ASYNC_EVENT_START).is_err());
  }
  #[test]
  fn restored_frame_fingerprint_never_selects_another_handler(){
   for (id,index) in [
"#);
 for (i,_) in projects.iter().enumerate(){
  writeln!(&mut native_dispatch,
   "    (handler_{i}::FRAME_ID,{i}usize),"
  ).unwrap();
 }
 native_dispatch.push_str(r#"
   ]{
    let state=Value::Record(BTreeMap::from([
     (1,Value::U64(9)),(2,Value::U64(1)),
     (3,Value::Record(BTreeMap::new())),
     (4,Value::U64(2)),(5,Value::Bytes(id.to_vec()))
    ]));
    let (selected,_) = call_route(state,ASYNC_EVENT_REPLY).unwrap();
    assert_eq!(selected,index);
   }
   let forged=Value::Record(BTreeMap::from([
    (1,Value::U64(9)),(2,Value::U64(1)),
    (3,Value::Record(BTreeMap::new())),
    (4,Value::U64(2)),(5,Value::Bytes(vec![255;32]))
   ]));
   assert!(call_route(forged,ASYNC_EVENT_REPLY).is_err());
  }
 }
 unsafe extern "C" fn dispatch(
  context:*mut c_void,actor:ActorHandle,frame:ByteSpan,event:NativeAsyncEvent,
  next:*mut MutableByteSpan,effect:*mut MutableByteSpan,
  result:*mut MutableByteSpan,outcome:*mut NativeAsyncOutcome
 )->i32{
  match catch_unwind(AssertUnwindSafe(||{
   let (selected,mut bytes)=if event.kind==ASYNC_EVENT_CANCEL{
    route(frame,event).unwrap_or((0,Vec::new()))
   }else{
    route(frame,event).map_err(|_|())?
   };
   let source=if bytes.is_empty(){frame}else{ByteSpan{ptr:bytes.as_ptr(),len:bytes.len()}};
   let status=unsafe{match selected{
"#);
 for (i,_) in projects.iter().enumerate(){
  writeln!(&mut native_dispatch,
   "    {i}=>handler_{i}::guest_resume(context,actor,source,event,next,effect,result,outcome),"
  ).unwrap();
 }
 native_dispatch.push_str(r#"
    _=>return Err(()),
   }};
   // Caller owns outputs. The temporary canonical START buffer is
   // zeroed before Drop only when the Host's threat model requires it.
   bytes.clear();
   Ok(status)
  })){
   Ok(Ok(status))=>status,
   _=>GuestStatus::Invalid as i32,
  }
 }
 struct Table(GuestAsyncV1);
 unsafe impl Sync for Table{}
 static TABLE:Table=Table(GuestAsyncV1{
  magic:CEL_ASYNC_MAGIC,abi_major:CEL_ASYNC_MAJOR,abi_minor:CEL_ASYNC_MINOR,
  state_schema:super::STATE_VERSION,reserved:0,
  state_type_lo:super::TYPE_ID as u64,
  state_type_hi:(super::TYPE_ID>>64) as u64,
  context:std::ptr::null_mut(),resume:Some(dispatch)
 });
 #[no_mangle]
 pub extern "C" fn cel_guest_async_v1()->*const GuestAsyncV1{&TABLE.0}
}
"#);
 sync.generated.source.push_str(&native_dispatch);
 sync.generated.schema_description.push_str(&format!(
  "profile=LLVM hybrid Actor GuestV1 and GuestAsyncV1\nasync_handlers={:?}\n",
  async_names
 ));
 let build_script=r###"
use std::{env,path::PathBuf,process::Command};
fn main(){
 println!("cargo:rerun-if-changed=actor.ll");
 println!("cargo:rerun-if-changed=machine.ll");
 println!("cargo:rerun-if-env-changed=CEL_CLANG");
 let root=PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest"));
 let out=PathBuf::from(env::var_os("OUT_DIR").expect("output"));
 let target=env::var("TARGET").expect("cargo target");
 let windows=target.contains("-windows-");
 let compiler=env::var("CEL_CLANG").unwrap_or_else(|_|"clang".into());
 // Both native objects are mandatory and tied to one CDylib. No
 // guest callback survives by loading another mutable DLL.
 for (source,name) in [("actor.ll","actor"),("machine.ll","machine")]{
  let object=out.join(format!("{name}.{}",if windows{"obj"}else{"o"}));
  let mut clang=Command::new(&compiler);
  clang.arg(format!("--target={target}")).arg("-O2");
  if !windows{clang.arg("-fPIC");}
  let status=clang.arg("-c").arg("-x").arg("ir")
   .arg(root.join(source)).arg("-o").arg(&object)
   .status().unwrap_or_else(|e|panic!("cannot run clang for {source}: {e}"));
  if !status.success(){panic!("failed to compile native {source}");}
  println!("cargo:rustc-link-arg-cdylib={}",object.display());
 }
}
"###.to_string();
 Ok(HybridActor{
  generated:sync.generated,
  actor_llvm:sync.llvm_ir,
  async_llvm,
  build_script,
  async_contract,async_patch_directory,
  async_handlers:async_names,
 })
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
  #[test]
 fn sync_and_async_actor_share_exact_type_identity_and_one_cdylib(){
  let code="module sample; actor Bank { state { funds:u64=7 } on Deposit(n:u64)->u64 { state.funds += n; return state.funds; } async on Quote(extra:u64)->u64 { n:u64=await pricing(state.funds+extra); return n; } }";
  let program=parse(code).unwrap();
  let output=generate(&program,"Bank",4,Path::new("/tmp/cel")).unwrap();
  let source=output.generated.source.lines().map(str::trim_start)
   .collect::<Vec<_>>().join("\n");
  assert!(output.generated.source.contains(
   "pub extern \"C\" fn cel_guest_v1"));
  assert!(output.generated.source.contains(
   "pub extern \"C\" fn cel_guest_async_v1"));
  assert_eq!(source.matches(
   "#[no_mangle]\npub extern \"C\" fn cel_guest_v1"
  ).count(),1);
  assert_eq!(source.matches(
   "#[no_mangle]\npub extern \"C\" fn cel_guest_async_v1"
  ).count(),1);
  assert!(output.actor_llvm.contains("define i32 @cel_actor_Bank_Deposit_core"));
  assert!(output.async_llvm.contains("define i32 @cel_async_Bank_Quote_snapshot_async_step"));
  let directory=cel_schema::AsyncActorDirectory::decode(&output.async_contract).unwrap();
  directory.validate(&output.generated.schema).unwrap();
  assert_eq!(directory.handlers.len(),1);
  let contract=&directory.handlers[0];
  assert_eq!(contract.actor_type_id,output.generated.schema.type_id);
  assert_eq!(contract.schema_version,4);
  assert_eq!(contract.message_id,2);
  assert_eq!(output.async_handlers,vec!["Quote".to_string()]);
  assert!(output.generated.source.contains("handler_0::FRAME_ID"));
  assert!(output.generated.source.contains("let Some(Value::U64(method))=fields.remove(&3)"));
  assert!(output.build_script.contains("actor.ll"));
  assert!(output.build_script.contains("machine.ll"));
 }
 #[test]
 fn multiple_llvm_async_handlers_share_one_dispatch_table_and_have_unique_frame_pins(){
  let code="actor Bank { state { funds:u64=7 } on Deposit(n:u64)->u64 { state.funds += n; return state.funds; } async on Quote(extra:u64)->u64 { n:u64=await pricing(state.funds+extra); return n; } async on Audit(flag:bool)->bool { ok:bool=await lookup(flag); return ok; } }";
  let program=parse(code).unwrap();
  let output=generate(&program,"Bank",4,Path::new("/tmp/cel")).unwrap();
  assert_eq!(output.async_handlers,vec!["Quote","Audit"]);
  let source=output.generated.source.lines().map(str::trim_start)
   .collect::<Vec<_>>().join("\n");
  assert_eq!(source.matches(
   "#[no_mangle]\npub extern \"C\" fn cel_guest_async_v1"
  ).count(),1);
  assert_eq!(source.matches(
   "#[no_mangle]\npub extern \"C\" fn cel_guest_v1"
  ).count(),1);
  assert!(output.generated.source.contains("handler_0::FRAME_ID"));
  assert!(output.generated.source.contains("handler_1::FRAME_ID"));
  assert!(output.generated.source.contains("2 => 0,"));
  assert!(output.generated.source.contains("3 => 1,"));
  assert_eq!(output.async_llvm.matches("define i32 @cel_async_").count(),2);
  assert_eq!(output.async_llvm.matches(
   "declare { i64, i1 } @llvm.uadd.with.overflow.i64"
  ).count(),1);
  let directory=cel_schema::AsyncActorDirectory::decode(&output.async_contract).unwrap();
  directory.validate(&output.generated.schema).unwrap();
  assert_eq!(directory.handlers.iter().map(|h|h.message_id).collect::<Vec<_>>(),
   vec![2,3]);
 }
 #[test]
 fn hybrid_collects_exact_signed_patches_from_multiple_async_handlers(){
  let code="actor Bank { state { balance:u64=10 } on Deposit(n:u64)->u64 { state.balance+=n; return state.balance; } async on Charge(n:u64)->u64 { paid:u64=await pay(n); state.balance+=paid; return paid; } async on Confirm(n:u64)->bool { accepted:bool=await check(n); if accepted  -> begin  state.balance+=5;  end;   _ -> begin  state.balance+=0;  end end  return accepted; } async on Quote(n:u64)->u64 { price:u64=await quote(n); return price; } }";
  let program=parse(code).unwrap();
  let output=generate(&program,"Bank",4,Path::new("/tmp/cel")).unwrap();
  let bytes=output.async_patch_directory.as_ref().expect("signed patch directory");
  let dir=cel_schema::AsyncStatePatchDirectory::decode(
   bytes,&output.generated.schema
  ).unwrap();
  assert_eq!(dir.patches.len(),2);
  assert_eq!(dir.patches[0].message_id,2);
  assert_eq!(dir.patches[1].message_id,3);
  assert!(dir.select(4).is_none(),"read-only handler must not need CAS patch");
  assert!(matches!(
   &dir.select(3).unwrap().changes[0].input,
   cel_schema::PatchInput::SelectBool{..}
  ));
  let contract=cel_schema::AsyncActorDirectory::decode(
   &output.async_contract
  ).unwrap();
  assert_eq!(contract.handlers.len(),3);
 }
 #[test]
 fn hybrid_rejects_ambiguous_or_incomplete_handler_profiles(){
  let code="actor A { state { n:u64=1 } async on Read()->u64 { n:u64=await fetch(state.n); return n; } }";
  let program=parse(code).unwrap();
  assert!(generate(&program,"A",1,Path::new("/tmp")).is_err());
  let code="actor A { state { n:u64=1 } on Read()->u64 { return state.n; } }";
  let program=parse(code).unwrap();
  assert!(generate(&program,"A",1,Path::new("/tmp")).is_err());
 }
}
