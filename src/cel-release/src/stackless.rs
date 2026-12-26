//! Signed ARB -> compiler-checked native stackless CodeImage.
//!
//! This intentionally bypasses GuestV1: stackless Handler entrypoints
//! have the (frame, fuel) ABI and never export a GuestV1 dispatch table.
//! The caller must protect the private ImageCache and authenticate the
//! complete OS native dependency closure before loading arbitrary code.
use std::collections::{BTreeMap,HashMap};
use std::sync::Arc;
use ed25519_dalek::VerifyingKey;
use sha2::{Digest,Sha256};
use cel_arb::{verify,VerifiedBundle};
use cel_cache::ImageCache;
use cel_code_lifetime::CodeImage;
use cel_nested_vm::actor::{ActorPlan,NativeHandlerDescriptor};

#[derive(Debug)]
pub enum StacklessReleaseError{
    Signature(cel_arb::Error),
    Cache(cel_cache::Error),
    Native(cel_loader::LoadError),
    Invalid(&'static str),
    Compiler(String),
}
impl From<cel_arb::Error> for StacklessReleaseError{
    fn from(v:cel_arb::Error)->Self{Self::Signature(v)}
}
impl From<cel_cache::Error> for StacklessReleaseError{
    fn from(v:cel_cache::Error)->Self{Self::Cache(v)}
}
impl From<cel_loader::LoadError> for StacklessReleaseError{
    fn from(v:cel_loader::LoadError)->Self{Self::Native(v)}
}
fn invalid<T>(reason:&'static str)->Result<T,StacklessReleaseError>{
    Err(StacklessReleaseError::Invalid(reason))
}
/// Fully checked metadata bound to the signed native image. Handles are
/// returned only after *every* expected symbol has been resolved.
pub struct PreparedStacklessRelease{
    image:Arc<CodeImage>,
    source_plan:Option<Arc<ActorPlan>>,
    descriptors:BTreeMap<u32,NativeHandlerDescriptor>,
    release_counter:u64,
    key_id:String,
}
impl PreparedStacklessRelease{
    pub fn image(&self)->Arc<CodeImage>{Arc::clone(&self.image)}
    pub fn descriptor(&self,handler_id:u32)->Option<&NativeHandlerDescriptor>{
        self.descriptors.get(&handler_id)
    }
    pub fn release_counter(&self)->u64{self.release_counter}
    pub fn key_id(&self)->&str{&self.key_id}
    /// Upgrade a paused group using only the requested signed Handler.
    /// Use upgrade_paused_group_all to install the complete directory.
    ///
    /// This is a process-local, sequential batch cutover, not a
    /// cross-process transaction. On partial failure the underlying
    /// coordinator attempts reverse MIR migration and keeps the group
    /// paused for explicit reconciliation.
    ///
    /// # Safety
    /// The signed DLL/SO's complete native dependency closure and the
    /// operating-system loader environment MUST be trusted.
    pub unsafe fn upgrade_paused_group(
        &self,
        batch:&mut cel_nested_vm::vm_actor_upgrade_batch::
            PausedCooperativeUpgradeBatch<'_>,
        next_plan:Arc<ActorPlan>,
        handler_id:u32,
    )->Result<Vec<(u64,cel_schema::Value)>,
              cel_nested_vm::vm_actor_upgrade_batch::CooperativeBatchError>{
        use cel_nested_vm::vm_actor_upgrade_batch::CooperativeBatchError;
        use cel_nested_vm::Fault;
        let descriptor=self.descriptor(handler_id).ok_or_else(||
            CooperativeBatchError::Partial{
                completed:0,
                cause:Fault::InvalidPlan(format!(
                    "signed Stackless ARB has no Handler ID {handler_id}"
                )),
            }
        )?;
        unsafe{self.apply_signed(batch,next_plan,std::slice::from_ref(descriptor),false)}
    }
    /// Install all authenticated Handlers without a compatibility ID.
    /// An authenticated code_change migrates every member before any
    /// dispatch table changes. Use acquire_preserving_mailboxes to
    /// retain work that has not yet begun when pausing the group.
    ///
    /// # Safety
    /// The operating-system loader and native dependency closure are trusted.
    pub unsafe fn upgrade_paused_group_all(
        &self,
        batch:&mut cel_nested_vm::vm_actor_upgrade_batch::
            PausedCooperativeUpgradeBatch<'_>,
        next_plan:Arc<ActorPlan>,
    )->Result<Vec<(u64,cel_schema::Value)>,
              cel_nested_vm::vm_actor_upgrade_batch::CooperativeBatchError>{
        let descriptors=self.descriptors.values().cloned().collect::<Vec<_>>();
        // Safety: the entire table and image originate in this one
        // authenticated release; the VM checks completeness against the plan.
        unsafe{self.apply_signed(batch,next_plan,&descriptors,true)}
    }
    unsafe fn apply_signed(
        &self,batch:&mut cel_nested_vm::vm_actor_upgrade_batch::PausedCooperativeUpgradeBatch<'_>,
        next_plan:Arc<ActorPlan>,descriptors:&[NativeHandlerDescriptor],complete:bool,
    )->Result<Vec<(u64,cel_schema::Value)>,cel_nested_vm::vm_actor_upgrade_batch::CooperativeBatchError>{
        match &self.source_plan{
            // SAFETY: the migration AST, ABI descriptors and native image
            // are bound together by the same verified bundle.
            Some(plan)=>unsafe{batch.upgrade_signed_code_change(
                Arc::clone(plan),Arc::clone(&self.image),descriptors,complete
            )},
            None if next_plan.has_code_change()=>Err(
                cel_nested_vm::vm_actor_upgrade_batch::CooperativeBatchError::Partial{
                    completed:0,cause:cel_nested_vm::Fault::InvalidPlan(
                        "code_change requires authenticated stackless source".into()
                    ),
                }
            ),
            None if complete=>unsafe{batch.upgrade_all_native_manifests_or_rollback(next_plan,Arc::clone(&self.image),descriptors)},
            None=>unsafe{batch.upgrade_all_native_manifest_or_rollback(next_plan,Arc::clone(&self.image),&descriptors[0])},
        }
    }
    /// Spawn only the requested signed Handler, preserving the original
    /// restricted binding. Use spawn_actor_all for the complete directory.
    ///
    /// # Safety
    /// The operating-system dynamic loader and full native dependency
    /// closure must be trusted. A signed release can still contain
    /// malicious native machine code from a compromised publisher.
    pub unsafe fn spawn_actor(
        &self,vm:&cel_runtime::Vm,capacity:usize,
        plan:Arc<ActorPlan>,initial:cel_schema::Value,
        quantum:usize,handler_id:u32,
    )->Result<cel_nested_vm::vm_actor_cooperative::CooperativeVmActor,
              StacklessSpawnError>{
        let descriptor=self.descriptor(handler_id).ok_or(
            StacklessSpawnError::UnknownHandler
        )?;
        unsafe{
            cel_nested_vm::vm_actor_cooperative::CooperativeVmActor::
                spawn_manifest_native(
                    vm,capacity,self.source_plan.clone().unwrap_or(plan),Arc::clone(&self.image),
                    initial,quantum,descriptor
                )
        }.map_err(StacklessSpawnError::Runtime)
    }
    /// Spawn a complete authenticated native Actor dispatch table.
    ///
    /// # Safety
    /// The immutable native library, all dependencies and the operating-
    /// system loader environment must be trusted.
    pub unsafe fn spawn_actor_all(
        &self,vm:&cel_runtime::Vm,capacity:usize,
        plan:Arc<ActorPlan>,initial:cel_schema::Value,quantum:usize,
    )->Result<cel_nested_vm::vm_actor_cooperative::CooperativeVmActor,
              StacklessSpawnError>{
        let descriptors=self.descriptors.values().cloned().collect::<Vec<_>>();
        unsafe{
            cel_nested_vm::vm_actor_cooperative::CooperativeVmActor::
                spawn_manifest_native_all(
                    vm,capacity,self.source_plan.clone().unwrap_or(plan),Arc::clone(&self.image),
                    initial,quantum,&descriptors
                )
        }.map_err(StacklessSpawnError::Runtime)
    }
}
#[derive(Debug)]
pub enum StacklessSpawnError{
    UnknownHandler,
    Runtime(cel_nested_vm::vm_actor_bridge::VmActorBridgeError),
}
fn signed_metadata<'a>(
    verified:&'a VerifiedBundle,path:&str
)->Result<&'a [u8],StacklessReleaseError>{
    let Some(entry)=verified.bundle().entries.get(path) else{
        return invalid("signed stackless metadata entry missing");
    };
    if entry.kind!=2{return invalid("invalid signed stackless metadata kind");}
    Ok(&entry.bytes)
}
fn signed_text<'a>(
    verified:&'a VerifiedBundle,path:&str
)->Result<&'a str,StacklessReleaseError>{
    std::str::from_utf8(signed_metadata(verified,path)?)
        .map_err(|_|StacklessReleaseError::Invalid("invalid UTF8 signed manifest"))
}
fn hex(bytes:&[u8])->String{
    bytes.iter().map(|b|format!("{b:02x}")).collect()
}
/// Parse a strict *subset* of the signed compiler manifest: all Actor
/// and per-Handler ABI identity fields must match compiled MIR. Extra
/// register-layout lines remain signed but are not consulted for code
/// execution; their full shape is recomputed from ActorPlan.
fn check_frame_manifest(
    text:&str,actor:&str,plan:&ActorPlan,image:&CodeImage
)->Result<BTreeMap<u32,NativeHandlerDescriptor>,StacklessReleaseError>{
    let mut header=BTreeMap::<String,String>::new();
    let mut handlers=BTreeMap::<u32,BTreeMap<String,String>>::new();
    let mut current=None;
    for line in text.lines(){
        let line=line.trim();
        if line.is_empty(){continue;}
        let Some((name,value))=line.split_once('=') else{
            return invalid("malformed stackless manifest line");
        };
        if name=="handler"{
            let id=value.parse::<u32>().map_err(|_|
                StacklessReleaseError::Invalid("invalid signed Handler ID")
            )?;
            if id==0||handlers.insert(id,BTreeMap::new()).is_some(){
                return invalid("duplicate or zero signed Handler ID");
            }
            current=Some(id);
            continue;
        }
        // The compiler's first Handler begins after all header fields.
        let table=match current{
            Some(id)=>handlers.get_mut(&id).expect("inserted"),
            None=>&mut header,
        };
        if table.insert(name.into(),value.into()).is_some(){
            return invalid("duplicate signed stackless manifest field");
        }
    }
    if header.len()!=8{
        return invalid("unexpected signed stackless header field");
    }
    for (name,value) in [
        ("profile","recursive-actor-stackless-native-v1"),
        ("frame_abi","ptr_frame_ptr_u32_fuel"),
        ("frame_magic","CELS0001"),
        ("frame_header_bytes","96"),
        ("codeimage","must_pin_original_signed_release"),
        ("actor",actor),
    ]{
        if header.get(name).map(String::as_str)!=Some(value){
            return invalid("stackless signed manifest header mismatch");
        }
    }
    if header.get("version").map(String::as_str)
        !=Some(image.state_schema.to_string().as_str())||
       header.get("type_id").map(String::as_str)
        !=Some(plan.contract().actor_type_id.to_string().as_str()){
        return invalid("stackless Actor schema identity mismatch");
    }
    if handlers.len()!=plan.contract().handlers.len(){
        return invalid("stackless signed Handler count mismatch");
    }
    let mut verified=BTreeMap::new();
    for handler in &plan.contract().handlers{
        let Some(fields)=handlers.get(&handler.id) else{
            return invalid("stackless signed Handler missing");
        };
        let desc=plan.native_descriptor(handler.id,image)
            .map_err(|e|StacklessReleaseError::Compiler(format!("{e:?}")))?;
        let machine=plan.native_machine(handler.id)
            .map_err(|e|StacklessReleaseError::Compiler(format!("{e:?}")))?;
        for (name,value) in [
            ("name",handler.name.clone()),
            ("entry",desc.symbol.clone()),
            ("entry_pc",machine.entry_pc.to_string()),
            ("step_count",machine.step_count.to_string()),
            ("frame_bytes",desc.frame_size.to_string()),
            ("frame_fingerprint",hex(&desc.frame_fingerprint)),
        ]{
            if fields.get(name).map(String::as_str)!=Some(value.as_str()){
                return invalid("signed Handler frame ABI differs from compiler");
            }
        }
        // Register and output-state slot offsets are part of the
        // canonical signed ABI, not optional display metadata. Verify
        // every slot against the compiler's actual native frame layout.
        let expected_count=6+machine.layout.registers.len()+
            machine.layout.output_state.len()+1;
        if fields.len()!=expected_count{
            return invalid("unexpected signed Handler frame layout field");
        }
        for (index,slot) in machine.layout.registers.iter().enumerate(){
            let key=format!("reg.{index}");
            let value=format!("offset:{},type:{:?}",slot.offset,slot.kind);
            if fields.get(&key)!=Some(&value){
                return invalid("signed Handler register slot mismatch");
            }
        }
        let reply=match &machine.layout.output_reply{
            Some(slot)=>format!("offset:{},type:{:?}",slot.offset,slot.kind),
            None=>"unit".into(),
        };
        if fields.get("reply")!=Some(&reply){
            return invalid("signed Handler reply slot mismatch");
        }
        for (index,slot) in machine.layout.output_state.iter().enumerate(){
            let key=format!("state.{index}");
            let value=format!(
                "id:{},offset:{},type:{:?}",
                plan.contract().state[index].id,slot.offset,slot.kind
            );
            if fields.get(&key)!=Some(&value){
                return invalid("signed Handler output state slot mismatch");
            }
        }
        verified.insert(handler.id,desc);
    }
    Ok(verified)
}
/// Authentication and trusted staging precede OS dynamic loading.
/// The returned CodeImage retains the native DLL/SO until all users
/// release their own Arc pins.
///
/// # Safety
/// The signers, private cache ownership, platform target, native
/// dependencies and compiler-produced machine-code ABI must be trusted.
/// OS dynamic library constructors may execute during loading.
pub unsafe fn prepare_signed_stackless(
    bytes:&[u8],keys:&HashMap<String,VerifyingKey>,
    minimum_counter:u64,expected_target:&str,
    module_path:&str,code_version:u64,
    actor_name:&str,plan:&ActorPlan,
    cache:&ImageCache,
)->Result<PreparedStacklessRelease,StacklessReleaseError>{
    let verified=verify(bytes,keys,minimum_counter)?;
    if verified.bundle().target!=expected_target||
       verified.bundle().abi_major!=1{
        return invalid("signed stackless release target or ABI mismatch");
    }
    let expected_manifest=format!(
        "actor={actor_name}\nversion={}\nprofile=stackless\n",
        plan.contract().version
    );
    if verified.bundle().manifest.as_slice()!=expected_manifest.as_bytes(){
        return invalid("signed stackless release profile or Actor identity mismatch");
    }
    if !module_path.starts_with("native/")||
       ![".so",".dll",".dylib"].iter().any(|s|module_path.ends_with(s)){
        return invalid("invalid signed native module name");
    }
    if verified.bundle().entries.iter().filter(|(path,entry)|
        path.starts_with("native/")&&entry.kind==1
    ).count()!=1{
        return invalid("signed stackless release must have one native image");
    }
    let directory=signed_metadata(&verified,"metadata/actor-type-directory.bin")?;
    if directory!=plan.contract().directory.as_slice(){
        return invalid("signed Actor type directory differs from MIR");
    }
    let hash=signed_text(&verified,"metadata/actor-type-directory.sha256")?;
    let actual: [u8;32]=Sha256::digest(directory).into();
    if hash!=hex(&actual){
        return invalid("signed Actor directory hash mismatch");
    }
    for (path,expected) in [
        ("metadata/message-catalog.bin",plan.contract().catalog_bytes()
            .map_err(|e|StacklessReleaseError::Compiler(format!("{e:?}")))?),
        ("metadata/initial-state.bin",plan.contract().initial_state_bytes()
            .map_err(|e|StacklessReleaseError::Compiler(format!("{e:?}")))?),
    ]{
        if signed_metadata(&verified,path)?!=expected.as_slice(){
            return invalid("signed Actor metadata differs from MIR");
        }
    }
    if code_version==0 || verified.release_counter()==0{
        return invalid("signed stackless release version or counter must be positive");
    }
    let provisional=CodeImage::new(
        code_version,verified.release_id(),plan.contract().version,()
    );
    let manifest=signed_text(&verified,"metadata/native-frame-layout.txt")?;
    let descriptors=check_frame_manifest(
        manifest,actor_name,plan,&provisional
    )?;
    let source_plan=if verified.bundle().entries.contains_key(cel_arb::STACKLESS_SOURCE){
        let source=signed_text(&verified,cel_arb::STACKLESS_SOURCE)?;
        let file=signed_text(&verified,cel_arb::STACKLESS_SOURCE_NAME)?;
        if source.is_empty()||file.is_empty(){
            return invalid("invalid signed stackless source size");
        }
        let signed_plan=ActorPlan::compile_source(source,file,actor_name,plan.contract().version)
            .map_err(|fault|StacklessReleaseError::Compiler(format!("{fault:?}")))?;
        if !signed_plan.has_code_change()||signed_plan.contract().directory!=directory||
            signed_plan.contract().state_initial!=plan.contract().state_initial{
            return invalid("signed migration source differs from Actor metadata");
        }
        check_frame_manifest(manifest,actor_name,&signed_plan,&provisional)?;
        Some(Arc::new(signed_plan))
    }else{
        if plan.has_code_change()||verified.bundle().entries.contains_key(cel_arb::STACKLESS_SOURCE_NAME){
            return invalid("code_change requires authenticated stackless source");
        }
        None
    };
    // Every ABI comparison and signature check happens BEFORE
    // executing any operating-system dynamic-loader constructors.
    let staged=cache.stage(&verified,module_path,expected_target)?;
    let image=unsafe{
        cel_loader::image_from_trusted_stackless_native(
            code_version,verified.release_id(),
            plan.contract().version,&staged.path,staged.sha256
        )
    }?;
    let native=image.resource::<cel_loader::NativeCode>()
        .ok_or(StacklessReleaseError::Invalid("loaded image lacks NativeCode"))?;
    for descriptor in descriptors.values(){
        unsafe{native.resolve_stackless_entry(&descriptor.symbol)}?;
    }
    Ok(PreparedStacklessRelease{
        image,descriptors,source_plan,
        release_counter:verified.release_counter(),
        key_id:verified.key_id().into(),
    })
}
#[cfg(test)]
mod tests{
    use super::*;
    use celc_parser::parse;
    #[test]
    fn verified_release_batch_rejects_handler_not_in_signed_directory(){
        use cel_nested_vm::vm_actor_cooperative::CooperativeVmActor;
        use cel_nested_vm::vm_actor_upgrade_batch::{
            CooperativeBatchError,PausedCooperativeUpgradeBatch
        };
        use cel_runtime::Vm;
        let old=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,
                return state.count
            .
        }"#).unwrap();
        let plan=Arc::new(ActorPlan::compile(&old,"Counter",1).unwrap());
        let mut vm=Vm::new(1,1).unwrap();
        let image=Arc::new(CodeImage::new(1,[1;32],1,()));
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&plan),image,
            plan.contract().state_initial.clone(),1
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(&[&actor])
            .unwrap();
        assert!(batch.all_quiescent());
        // A fixture of an already-prepared handle with no approved
        // Handler 999 proves that callers cannot inject another
        // Handler ID through the group upgrade wrapper.
        let verified=PreparedStacklessRelease{
            source_plan:None,
            image:Arc::new(CodeImage::new(2,[2;32],2,())),
            descriptors:BTreeMap::new(),
            release_counter:2,
            key_id:"fixture".into(),
        };
        // Safety: the unknown ID is refused before native lookup.
        let result=unsafe{verified.upgrade_paused_group(
            &mut batch,Arc::clone(&plan),999
        )};
        assert!(matches!(result,Err(CooperativeBatchError::Partial{
            completed:0,..
        })));
        assert_eq!(actor.current_code_image().version,1);
        assert_eq!(actor.store().snapshot().0,0);
        assert!(actor.actor().is_paused());
        assert_eq!(batch.cancel(),Ok(1));
        vm.shutdown();
    }
    #[test]
    fn valid_signature_does_not_authorize_a_mismatched_frame_layout(){
        use cel_arb::{Bundle,Entry,sign};
        use ed25519_dalek::SigningKey;
        use std::time::{SystemTime,UNIX_EPOCH};
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,
                return state.count
            .
        }"#).unwrap();
        let plan=ActorPlan::compile(&ast,"Counter",1).unwrap();
        let native=plan.native_machine(1).unwrap();
        let frame=format!(
            "profile=recursive-actor-stackless-native-v1\nactor=Counter\nversion=1\ntype_id={}\nframe_abi=ptr_frame_ptr_u32_fuel\nframe_magic=CELS0001\nframe_header_bytes=96\ncodeimage=must_pin_original_signed_release\nhandler=1\nname=Put\nentry={}\nentry_pc={}\nstep_count={}\nframe_bytes={}\nframe_fingerprint={}\n",
            plan.contract().actor_type_id,native.entry_symbol,
            native.entry_pc,native.step_count,native.layout.size+1,
            hex(&native.layout.fingerprint),
        );
        let mut entries=BTreeMap::new();
        for (name,bytes) in [
            ("metadata/actor-type-directory.bin",
                plan.contract().directory.clone()),
            ("metadata/actor-type-directory.sha256",
                hex(&plan.contract().directory_hash).into_bytes()),
            ("metadata/message-catalog.bin",
                plan.contract().catalog_bytes().unwrap()),
            ("metadata/initial-state.bin",
                plan.contract().initial_state_bytes().unwrap()),
            ("metadata/native-frame-layout.txt",frame.into_bytes()),
        ]{
            entries.insert(name.into(),Entry{kind:2,bytes});
        }
        // Deliberately not a DLL: negative verification must run
        // before either staging or executing library constructors.
        entries.insert("native/actor-stackless.so".into(),
            Entry{kind:1,bytes:b"not-an-executable".to_vec()});
        let bundle=Bundle{
            manifest:b"actor=Counter\nversion=1\nprofile=stackless\n".to_vec(),
            target:"unit-test-target".into(),abi_major:1,entries,
        };
        let signer=SigningKey::from_bytes(&[61;32]);
        let encoded=sign(&bundle,&signer,"unit-test",5).unwrap();
        let trusted=HashMap::from([(
            "unit-test".into(),signer.verifying_key()
        )]);
        let tick=SystemTime::now().duration_since(UNIX_EPOCH)
            .unwrap().as_nanos();
        let dir=std::env::temp_dir().join(format!(
            "cel-signed-stackless-{}-{tick}",std::process::id()
        ));
        let cache=ImageCache::open(&dir).unwrap();
        // Safety: the invalid frame metadata must be rejected
        // before a native image can be loaded.
        let result=unsafe{prepare_signed_stackless(
            &encoded,&trusted,5,"unit-test-target",
            "native/actor-stackless.so",2,"Counter",&plan,&cache,
        )};
        assert!(matches!(result,
            Err(StacklessReleaseError::Invalid(
                "signed Handler frame ABI differs from compiler"
            ))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signed_frame_manifest_rejects_missing_handler_duplicate_or_wrong_fingerprint(){
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,
                return state.count
            .
        }"#).unwrap();
        let plan=ActorPlan::compile(&ast,"Counter",1).unwrap();
        let image=CodeImage::new(1,[1;32],1,());
        let native=plan.native_machine(1).unwrap();
        let mut base=format!(
            "profile=recursive-actor-stackless-native-v1\nactor=Counter\nversion=1\ntype_id={}\nframe_abi=ptr_frame_ptr_u32_fuel\nframe_magic=CELS0001\nframe_header_bytes=96\ncodeimage=must_pin_original_signed_release\nhandler=1\nname=Put\nentry={}\nentry_pc={}\nstep_count={}\nframe_bytes={}\nframe_fingerprint={}\n",
            plan.contract().actor_type_id,native.entry_symbol,
            native.entry_pc,native.step_count,
            native.layout.size,hex(&native.layout.fingerprint),
        );
                for (index,slot) in native.layout.registers.iter().enumerate(){
            base.push_str(&format!(
                "reg.{index}=offset:{},type:{:?}\n",slot.offset,slot.kind
            ));
        }
        match &native.layout.output_reply{
            Some(slot)=>base.push_str(&format!(
                "reply=offset:{},type:{:?}\n",slot.offset,slot.kind
            )),
            None=>base.push_str("reply=unit\n"),
        }
        for (index,slot) in native.layout.output_state.iter().enumerate(){
            base.push_str(&format!(
                "state.{index}=id:{},offset:{},type:{:?}\n",
                plan.contract().state[index].id,slot.offset,slot.kind
            ));
        }
        assert_eq!(check_frame_manifest(&base,"Counter",&plan,&image)
            .unwrap().len(),1);
        assert!(check_frame_manifest(&base.replace("handler=1","handler=8"),
            "Counter",&plan,&image).is_err());
        assert!(check_frame_manifest(&base.replace("frame_bytes=","frame_bytes=0"),
            "Counter",&plan,&image).is_err());
        // The complete compiler manifest includes state/register/reply
        // offset entries; a signature over only the headline metadata
        // is deliberately insufficient for production admission.
        assert!(check_frame_manifest(&format!("{base}handler=1\n"),
            "Counter",&plan,&image).is_err());
    }
}
