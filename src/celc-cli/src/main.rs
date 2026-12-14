//! celc scalar LLVM AOT plus experimental native Actor and async codegen commands.
//! Scalar build/emit-llvm remain separate from GuestV1/GuestAsyncV1 generation.
use std::env;
use std::fs;
use std::path::{Path,PathBuf};
use std::io::Write;
use std::process::{self,Command};
use celc::{check_program, parse_program_text, parsed_program, program, project_program};
use celc::native_link::{self,clang_command};
use celc_llvm::emit_ir;

fn usage()->String{
 "Usage:
  celc check-project ROOT_DIR ENTRY_MODULE
  celc emit-project-mir ROOT_DIR ENTRY_MODULE [OUTPUT.mir]
  celc emit-project-llvm ROOT_DIR ENTRY_MODULE OUTPUT.ll
  celc build-project ROOT_DIR ENTRY_MODULE OUTPUT
  celc check input.cer
  celc tokens input.cer
  celc emit-llvm input.cer [output.ll]
  celc emit-mir input.cer
  celc emit-async input.cer
  celc emit-async-mir input.cer
  celc emit-async-llvm input.cer FN_OR_ACTOR_HANDLER OUTPUT.ll
  celc build input.cer [output]
  celc run input.cer
  celc run-native input.cer
  celc eval CODE [--json]
  celc eval --stdin [--program] [--json]
  celc run-project ROOT_DIR ENTRY_MODULE [--json]
  celc actor-type-contract input.cer ACTOR VERSION OUT_DIR
  celc actor-vm-check input.cer ACTOR VERSION
  celc actor-vm-mir input.cer ACTOR VERSION [OUTPUT.mir]
  celc actor-async-vm-check input.cer ACTOR VERSION
  celc actor-async-vm-mir input.cer ACTOR VERSION [OUTPUT.mir]
  celc owned-async-check input.cer FUNCTION
  celc emit-owned-async-mir input.cer FUNCTION [OUTPUT.mir]
  celc actor-stackless-llvm-generate input.cer ACTOR VERSION OUT_DIR
  celc actor-stackless-llvm-build input.cer ACTOR VERSION OUT_DIR
  celc actor-nested-llvm-generate input.cer ACTOR VERSION OUT_DIR
  celc actor-nested-llvm-build input.cer ACTOR VERSION OUT_DIR
  celc actor-generate input.cer ACTOR VERSION OUT_DIR
  celc actor-build input.cer ACTOR VERSION OUT_DIR
  celc actor-llvm-generate input.cer ACTOR VERSION OUT_DIR
  celc actor-llvm-build input.cer ACTOR VERSION OUT_DIR
  celc actor-hybrid-llvm-generate input.cer ACTOR VERSION OUT_DIR
  celc actor-hybrid-llvm-build input.cer ACTOR VERSION OUT_DIR
  celc async-generate input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc async-build input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc async-direct-generate input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc async-direct-build input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc async-llvm-generate input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc async-llvm-build input.cer FN_OR_ACTOR_HANDLER VERSION OUT_DIR
  celc actor-async-llvm-generate input.cer ACTOR.HANDLER VERSION OUT_DIR
  celc actor-async-llvm-build input.cer ACTOR.HANDLER VERSION OUT_DIR
  celc actor-arb-sign INPUT.cer ACTOR VERSION PROFILE PROJECT_DIR NATIVE_FILE TARGET KEY_ID PRIVATE_KEY_FILE COUNTER OUTPUT.arb
    PROFILE = sync | hybrid | stackless | async:HANDLER
  celc actor-check-upgrade OLD.cer NEW.cer ACTOR FROM_VERSION TO_VERSION

Build/run-native require clang on PATH. Source run/eval use Typed MIR for sync,
async main and one-shot Actors without clang. The LLVM async core supports a restricted
i64/u64/bool profile; it is not yet a Guest ABI library."
 .into()
}
fn checked_program(parsed:celc_parser::Program)->Result<celc_parser::Program,String>{
 if !parsed.imports.is_empty(){
  return Err("this source imports modules: use check-project / build-project / emit-project-llvm with ROOT_DIR and ENTRY_MODULE".into());
 }
 check_program(parsed)
}
fn guest_actor_program(
 mut parsed:celc_parser::Program,name:&str,version:u32,
)->Result<celc_parser::Program,String>{
 // The signed host runs code_change against the previous schema.
 // The native GuestV1/GuestAsyncV1 build only lowers business handlers.
 for item in &mut parsed.items{
  if let celc_parser::Item::Actor(actor)=item{
   if actor.name!=name{continue;}
   if actor.upgrades.iter().any(|hook|hook.to!=version){
    return Err("code_change target must match the native Actor schema version".into());
   }
   actor.upgrades.clear();
  }
 }
 checked_program(parsed)
}
/// Show the same typed synchronous compilation unit selected by LLVM.
/// Shared by single-file and fully linked project MIR inspection.
fn synchronous_mir(ast:&celc_parser::Program)->Result<String,String>{
 let scalar=celc_parser::Program{aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(),
  types:ast.types.clone(),module:ast.module.clone(),imports:ast.imports.clone(),
  items:ast.items.iter().filter(|item|
   matches!(item,celc_parser::Item::Function(f) if !f.is_async)
  ).cloned().collect(),
  spans:ast.spans.clone(),
 };
 if scalar.items.is_empty(){return Err("no synchronous functions".into());}
 if celc_mir::needs_recursive_values(&scalar){
  return celc_mir::nested::lower(&scalar).map_err(|e|e.0)
   .map(|functions|functions.iter().map(|f|format!("{f:#?}\n")).collect::<String>());
 }
 let tagged=scalar.items.iter().any(|item|matches!(item,
  celc_parser::Item::Function(f) if f.output.as_ref()
   .is_some_and(|t|matches!(t.name.as_str(),"Option"|"Result"))||
   f.params.iter().any(|p|matches!(p.ty.name.as_str(),"Option"|"Result"))
 ));
 if tagged{
  celc_mir::tagged::lower(&scalar).map_err(|e|e.0)
   .map(|functions|functions.iter().map(|f|format!("{f:#?}\n")).collect::<String>())
 }else{
  celc_mir::lower_functions(&scalar).map_err(|e|e.message)
   .map(|functions|functions.iter().map(|f|format!("{f:#?}\n")).collect::<String>())
 }
}
fn output_path(input:&Path,explicit:Option<&String>,extension:&str)->PathBuf{
 explicit.map(PathBuf::from).unwrap_or_else(||input.with_extension(extension))
}
fn build(input:&Path,output:&Path)->Result<(),String>{
 celc::build_file(input,output)?;
 println!("compiled {}",output.display());
 Ok(())
}
/// Export metadata for recursive Actor fields and typed messages.
/// This does NOT build Handler code or claim the current scalar-only
/// GuestV1 body compiler accepts recursive state/arguments.
/// Generate a single native GuestV1 cdylib project. Recursive
/// Handler IR is linked through a pointer-only C bridge. Each Handler
/// stages reply and all updated state fields for type-checked commit.
/// Emit one independently typechecked, native *resumable* SSA
/// machine per Actor Handler. The generated .ll files have the stable
/// pointer-only (frame, fuel) C ABI but require CodeImage-owned frame
/// initialization and a trusted release loader before execution.
/// Actor contract plus the handler units a native stackless build emits.
type StacklessArtifacts=(celc_actor::nested_contract::ActorTypeContract,
 Vec<(String,Vec<u8>)>);
fn stackless_artifacts(
 ast:&celc_parser::Program,actor:&str,version:u32
)->Result<StacklessArtifacts,String>{
 let (contract,functions)=celc_actor::nested_guest_llvm::lower_actor_plan(
  ast,actor,version
 ).map_err(|e|e.0)?;
 let mut files=Vec::<(String,Vec<u8>)>::new();
 let mut exports=String::from("LIBRARY actor-stackless\nEXPORTS\n");
 let mut manifest=format!(
  "profile=recursive-actor-stackless-native-v1\nactor={actor}\nversion={version}\n   type_id={}\nframe_abi=ptr_frame_ptr_u32_fuel\n   frame_magic=CELS0001\nframe_header_bytes=96\n   codeimage=must_pin_original_signed_release\n",
  contract.actor_type_id
 );
 for handler in &contract.handlers{
  let name=format!("__cel_actor_{}_{}",actor,handler.name);
  let function=functions.iter().find(|f|f.name==name)
   .ok_or_else(||format!("missing recursive Actor Handler native MIR: {name}"))?;
  let native=celc_llvm::nested_resume_llvm::emit_function(function)
   .map_err(|e|e.0)?;
  exports.push_str(&format!(" {}\n",native.entry_symbol));
  let fingerprint=native.layout.fingerprint.iter()
   .map(|b|format!("{b:02x}")).collect::<String>();
  manifest.push_str(&format!(
   "\nhandler={}\nname={}\nentry={}\nentry_pc={}\n    step_count={}\nframe_bytes={}\nframe_fingerprint={}\n",
   handler.id,handler.name,native.entry_symbol,native.entry_pc,
   native.step_count,native.layout.size,fingerprint
  ));
  for (i,slot) in native.layout.registers.iter().enumerate(){
   manifest.push_str(&format!(
    "reg.{i}=offset:{},type:{:?}\n",slot.offset,slot.kind
   ));
  }
  if let Some(slot)=&native.layout.output_reply{
   manifest.push_str(&format!(
    "reply=offset:{},type:{:?}\n",slot.offset,slot.kind
   ));
  }else{manifest.push_str("reply=unit\n");}
  for (i,slot) in native.layout.output_state.iter().enumerate(){
   manifest.push_str(&format!(
    "state.{i}=id:{},offset:{},type:{:?}\n",
    contract.state[i].id,slot.offset,slot.kind
   ));
  }
  files.push((format!("handler-{}.ll",handler.id),
   native.llvm_ir.into_bytes()));
 }
 let initial=contract.initial_state_bytes().map_err(|e|e.0)?;
 let catalog=contract.catalog_bytes().map_err(|e|e.0)?;
 let dir_hash=contract.directory_hash.iter().map(|b|
  format!("{b:02x}")
 ).collect::<String>();
 files.push(("initial-state.bin".into(),initial));
 files.push(("message-catalog.bin".into(),catalog));
 files.push(("actor-type-directory.bin".into(),contract.directory.clone()));
 files.push(("actor-type-directory.sha256".into(),dir_hash.into_bytes()));
 files.push(("native-frame-layout.txt".into(),manifest.into_bytes()));
 files.push(("actor-stackless.def".into(),exports.into_bytes()));
 Ok((contract,files))
}
fn actor_stackless_llvm_project(
 input:&Path,actor:&str,version:u32,output:&Path
)->Result<(),String>{
 let ast=parsed_program(input)?;
 let (_contract,files)=stackless_artifacts(&ast,actor,version)?;
 let parent=output.parent().filter(|p|!p.as_os_str().is_empty())
  .unwrap_or(Path::new("."));
 fs::create_dir_all(parent).map_err(|e|e.to_string())?;
 fs::create_dir(output).map_err(|e|format!(
  "new Actor stackless output directory {}: {e}",output.display()
 ))?;
 for (filename,bytes) in files{
  fs::write(output.join(&filename),bytes).map_err(|e|format!(
   "write {}: {e}",output.join(&filename).display()
  ))?;
 }
 println!("generated {actor} v{version} recursive stackless LLVM artifacts in {} (SRC only)",
  output.display());
 Ok(())
}
/// Compile the generated, verified LLVM Handler modules into ONE
/// dynamic library. The build never embeds runtime state or signing
/// secrets and never reuses an already existing publication directory.
///
/// A shared object here is only a compiler artifact: the signed release
/// loader still authenticates the binary and the exact frame manifest.
fn collect_stackless_units(output:&Path)->Result<Vec<(u32,PathBuf)>,String>{
 let mut units=Vec::new();
 for entry in fs::read_dir(output).map_err(|e|
  format!("read stackless build directory: {e}")
 )?{
  let entry=entry.map_err(|e|e.to_string())?;
  let path=entry.path();
  let basename=path.file_name().and_then(|s|s.to_str())
   .ok_or("non-UTF8 generated LLVM filename")?;
  if basename.starts_with("handler-")&&basename.ends_with(".ll"){
   let id=basename.strip_prefix("handler-")
    .and_then(|s|s.strip_suffix(".ll"))
    .ok_or("invalid generated LLVM Handler name")?;
   if id.is_empty()||!id.bytes().all(|b|b.is_ascii_digit()){
    return Err(format!("invalid generated Handler ID: {basename}"));
   }
   let id=id.parse::<u32>().map_err(|e|
    format!("invalid Handler ID in {basename}: {e}"))?;
   let meta=fs::symlink_metadata(&path).map_err(|e|e.to_string())?;
   if !meta.is_file()||meta.file_type().is_symlink()||
      meta.len()==0{
    return Err(format!("invalid generated LLVM Handler file: {basename}"));
   }
   units.push((id,path));
  }
 }
 units.sort_unstable_by_key(|unit|unit.0);
 if units.is_empty(){return Err("stackless library has no Handler IR".into());}
 if units.windows(2).any(|pair|pair[0].0==pair[1].0){
  return Err("duplicate Handler ID in stackless compilation".into());
 }
 Ok(units)
}
fn build_stackless_library(output:&Path)->Result<PathBuf,String>{
 let units=collect_stackless_units(output)?;
 let extension=std::env::consts::DLL_EXTENSION;
 let library=output.join(format!("actor-stackless.{extension}"));
 let mut command=clang_command();
 command.arg("-shared").arg("-O2");
 if cfg!(target_os="windows"){
  // LLVM entrypoints need explicit PE exports. A successfully linked
  // DLL with no export table cannot be loaded by the VM's symbol resolver.
  command.arg("-Xlinker").arg(format!(
   "/DEF:{}",output.join("actor-stackless.def").display()
  ));
 }
 if !cfg!(target_os="windows"){command.arg("-fPIC");}
 for (_,unit) in &units{command.arg("-x").arg("ir").arg(unit);}
 command.arg("-o").arg(&library);
 let status=command.status().map_err(|e|
  format!("cannot run clang to build Actor stackless image: {e}")
 )?;
 if !status.success(){
  // Never leave a misleading candidate for publication.
  let _=fs::remove_file(&library);
  return Err(format!("stackless Actor clang/link failed: {status}"));
 }
 let metadata=fs::metadata(&library).map_err(|e|e.to_string())?;
 if !metadata.is_file()||metadata.len()==0{
  return Err("clang produced no native Actor dynamic library".into());
 }
 println!("built {} Handler(s) into {}",units.len(),library.display());
 Ok(library)
}
fn actor_nested_llvm_project(
 input:&Path,actor:&str,version:u32,output:&Path
)->Result<(),String>{
 let ast=parsed_program(input)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
  .canonicalize().map_err(|e|format!("cel workspace root: {e}"))?;
 let generated=celc_actor::nested_guest_llvm::generate(
  &ast,actor,version,&root
 ).map_err(|e|e.0)?;
 // Reserve a fresh publication directory; never overwrite an older
 // code-image's schema/catalog/LLVM sources in place.
 let parent=output.parent().filter(|p|!p.as_os_str().is_empty())
  .unwrap_or(Path::new("."));
 fs::create_dir_all(parent).map_err(|e|e.to_string())?;
 fs::create_dir(output).map_err(|e|format!(
  "new recursive Actor project directory {}: {e}",output.display()
 ))?;
 fs::create_dir(output.join("src")).map_err(|e|e.to_string())?;
 let hash=generated.directory_hash.iter().map(|byte|
  format!("{byte:02x}")
 ).collect::<String>();
 let files=[
  ("Cargo.toml",generated.generated.cargo_toml.as_bytes()),
  ("src/lib.rs",generated.generated.source.as_bytes()),
  ("build.rs",generated.build_script.as_bytes()),
  ("actor.ll",generated.llvm_ir.as_bytes()),
  ("initial-state.bin",generated.generated.initial_state.as_slice()),
  ("message-catalog.bin",generated.generated.message_catalog.as_slice()),
  ("state-schema.txt",generated.generated.schema_description.as_bytes()),
  ("actor-type-directory.bin",generated.directory.as_slice()),
  ("actor-type-directory.sha256",hash.as_bytes()),
 ];
 for (name,bytes) in files{
  fs::write(output.join(name),bytes)
   .map_err(|e|format!("write {}: {e}",output.join(name).display()))?;
 }
 println!("generated recursive native transactional Actor {actor} v{version} in {}",
  output.display());
 Ok(())
}
fn actor_type_contract(
 input:&Path,actor:&str,version:u32,output:&Path
)->Result<(),String>{
 let ast=parsed_program(input)?;
 if !ast.imports.is_empty(){
  return Err("Actor type contract does not resolve imports; use a linked source".into());
 }
 let contract=celc_actor::nested_contract::ActorTypeContract::compile(
  &ast,actor,version
 ).map_err(|e|e.0)?;
 // Compute the complete byte artifacts BEFORE creating any output.
 let initial=contract.initial_state_bytes().map_err(|e|e.0)?;
 let catalog=contract.catalog_bytes().map_err(|e|e.0)?;
 let directory=contract.directory;
 let checksum=contract.directory_hash.iter().map(|byte|
  format!("{byte:02x}")
 ).collect::<String>();
 // Never overwrite a previously published version directory: doing
 // so could mix old message catalogs with new recursive type metadata.
 // Reserve the destination exclusively after preparing all artifacts.
 let parent=output.parent().filter(|p|!p.as_os_str().is_empty())
  .unwrap_or(Path::new("."));
 fs::create_dir_all(parent).map_err(|e|e.to_string())?;
 fs::create_dir(output).map_err(|e|
  format!("new Actor type-contract output directory {}: {e}",
   output.display())
 )?;
 for (filename,contents) in [
  ("initial-state.bin",initial.as_slice()),
  ("message-catalog.bin",catalog.as_slice()),
  ("actor-type-directory.bin",directory.as_slice()),
  ("actor-type-directory.sha256",checksum.as_bytes()),
 ]{
  fs::write(output.join(filename),contents)
   .map_err(|e|format!("{}: {e}",output.join(filename).display()))?;
 }
 println!("generated recursive Actor type contract {} v{} at {} (metadata only)",
  actor,version,output.display());
 Ok(())
}
fn actor_project(input:&Path,actor:&str,version:u32,output:&Path)->Result<(),String>{
 let ast=guest_actor_program(parsed_program(input)?,actor,version)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let generated=celc_actor::generate(&ast,actor,version,&root)
  .map_err(|e|e.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("initial-state.bin"),generated.initial_state)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("state-schema.txt"),generated.schema_description)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("message-catalog.bin"),generated.message_catalog)
  .map_err(|e|e.to_string())?;
 println!("generated {} guest ABI source for Actor {} v{}",
  output.display(),actor,version);
 Ok(())
}
/// Generate both the canonical GuestV1 Rust shim and native LLVM
/// handler machine code. All object files join the SAME cdylib;
/// CodeImage cannot unload one without the other.
fn actor_llvm_project(
 input:&Path,actor:&str,version:u32,output:&Path
)->Result<(),String>{
 let ast=guest_actor_program(parsed_program(input)?,actor,version)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let generated=celc_actor::llvm_guest::generate(&ast,actor,version,&root)
  .map_err(|error|error.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),generated.generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),generated.generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("actor.ll"),generated.llvm_ir)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("build.rs"),generated.build_script)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("initial-state.bin"),generated.generated.initial_state)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("state-schema.txt"),generated.generated.schema_description)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("message-catalog.bin"),generated.generated.message_catalog)
  .map_err(|e|e.to_string())?;
 println!("generated LLVM-native Actor {} v{} in {}",
  actor,version,output.display());
 Ok(())
}
fn async_project(input:&Path,qualified:&str,version:u32,output:&Path,direct:bool)->Result<(),String>{
 let source=fs::read_to_string(input).map_err(|e|format!("{}: {e}",input.display()))?;
 let ast=checked_program(parsed_program(input)?)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let generated=if direct{
  celc_native_async::generate_direct(&ast,qualified,version,&root)
 }else{
  celc_native_async::generate_named(&ast,&source,celc_parser::source_file_name(input),qualified,version,&root)
 }.map_err(|e|e.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("async-schema.txt"),generated.description)
  .map_err(|e|e.to_string())?;
 println!("generated async native guest {} v{} in {}",
  qualified,version,output.display());
 Ok(())
}
/// Emit a complete experimental native GuestAsyncV1 cdylib project: direct
/// LLVM native execution core, C ABI Rust bridge and clang link script.
fn llvm_guest_project(input:&Path,qualified:&str,version:u32,output:&Path)->Result<(),String>{
 let ast=checked_program(parsed_program(input)?)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let project=celc_native_async::generate_llvm_guest(&ast,qualified,version,&root)
  .map_err(|e|e.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),project.generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),project.generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("build.rs"),project.build_script)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("machine.ll"),project.llvm_ir)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("async-schema.txt"),project.generated.description)
  .map_err(|e|e.to_string())?;
 println!("generated direct LLVM asynchronous Guest project: {}",output.display());
 Ok(())
}
/// Generate the stable read-only Actor state snapshot contract AND
/// native LLVM GuestAsyncV1 machine. No native Actor state pointer crosses
/// the await; the Host must pin the specific signed CodeImage through
/// every continuation and pending reply.
/// One signed CodeImage with both GuestV1 and GuestAsyncV1 entry
/// points, a sync Actor LLVM core and one native async Handler core.
fn actor_hybrid_llvm_project(
 input:&Path,actor:&str,version:u32,output:&Path
)->Result<(),String>{
 let ast=guest_actor_program(parsed_program(input)?,actor,version)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let generated=celc_actor::hybrid_llvm::generate(&ast,actor,version,&root)
  .map_err(|e|e.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),generated.generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),generated.generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("actor.ll"),generated.actor_llvm)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("machine.ll"),generated.async_llvm)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("build.rs"),generated.build_script)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("initial-state.bin"),generated.generated.initial_state)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("state-schema.txt"),generated.generated.schema_description)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("message-catalog.bin"),generated.generated.message_catalog)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("actor-async-contract.bin"),generated.async_contract)
  .map_err(|e|e.to_string())?;
 if let Some(bytes)=generated.async_patch_directory{
  // Only a verified, signed ARB metadata entry authorizes CAS at Host:
  // metadata/actor-async-patches.bin
  fs::write(output.join("actor-async-patches.bin"),bytes)
   .map_err(|e|e.to_string())?;
 }
 println!("generated hybrid LLVM Actor with one async Handler in {}",
  output.display());
 Ok(())
}
fn actor_async_llvm_project(
 input:&Path,qualified:&str,version:u32,output:&Path
)->Result<(),String>{
 let (actor,handler)=qualified.split_once('.').ok_or_else(||
  "Actor async LLVM entry must be ACTOR.HANDLER".to_string()
 )?;
 let ast=guest_actor_program(parsed_program(input)?,actor,version)?;
 let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
  .map_err(|e|format!("cel workspace root: {e}"))?;
 let project=celc_native_async::actor_llvm::generate(
  &ast,actor,handler,version,&root
 ).map_err(|error|error.0)?;
 fs::create_dir_all(output.join("src")).map_err(|e|e.to_string())?;
 fs::write(output.join("Cargo.toml"),project.guest.generated.cargo_toml)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("src/lib.rs"),project.guest.generated.source)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("build.rs"),project.guest.build_script)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("machine.ll"),project.guest.llvm_ir)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("async-schema.txt"),project.guest.generated.description)
  .map_err(|e|e.to_string())?;
 fs::write(output.join("actor-async-contract.bin"),project.contract_bytes)
  .map_err(|e|e.to_string())?;
 if let Some(bytes)=project.state_patch_bytes{
  // The ARB packager MUST include these exact canonical bytes as
  // metadata/actor-async-patch.bin in the signed release entry set.
  // A generated sidecar by itself NEVER authorizes state mutation.
  fs::write(output.join("actor-async-patch.bin"),bytes)
   .map_err(|e|e.to_string())?;
 }
 println!("generated native LLVM Actor async snapshot: {}",
  output.display());
 Ok(())
}
/// Sign a compiler-generated project and its native binary as ONE
/// complete ARB including the exact verified async Handler directory
/// and optional conditional/multi-handler Actor state patches.
/// Never read signing keys from the generated project or print them.
fn actor_arb_sign(args:&[String])->Result<(),String>{
 if args.len()!=13{return Err(usage());}
 // Stackless recursive Actor lowering has its own type/profile checks.
 // Do not route it through the scalar-only HIR/ownership checker:
 // signing must recompute exactly the same artifacts as generation.
 let path=Path::new(&args[2]);
 let source=fs::read_to_string(path).map_err(|e|format!("{}: {e}",path.display()))?;
 let parsed=parse_program_text(&source,path)?;
 let actor=&args[3];
 let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
 if version==0{return Err("Actor version must be positive".into());}
 let has_migration=parsed.items.iter().any(|item|matches!(item,celc_parser::Item::Actor(definition)
  if definition.name==*actor&&!definition.upgrades.is_empty()));
 let ast=if args[5]=="stackless"{
  if !parsed.imports.is_empty(){
   return Err("stackless Actor signing requires a linked source without imports".into());
  }
  parsed
 }else{guest_actor_program(parsed,actor,version)?};
 let root=Path::new(env!("CARGO_MANIFEST_DIR"))
  .join("../..").canonicalize().map_err(|e|e.to_string())?;
 // Recompute the authoritative compiler metadata from EXACT source,
 // not from potentially stale or swapped generated sidecars.
 let (schema,expected)=match args[5].as_str(){
  "sync"=>{
   let result=celc_actor::llvm_guest::generate(
    &ast,actor,version,&root
   ).map_err(|e|e.0)?;
   let expected=celc_packager::ExpectedGeneratedMetadata{
    message_catalog:Some(result.generated.message_catalog),
    initial_state:Some(result.generated.initial_state),
    ..Default::default()
   };
   (result.generated.schema,expected)
  }
  "stackless"=>{
   let (contract,files)=stackless_artifacts(&ast,actor,version)?;
   let file=|name:&str|->Result<Vec<u8>,String>{
    files.iter().find(|(path,_)|path==name)
     .map(|(_,bytes)|bytes.clone())
     .ok_or_else(||format!("missing regenerated stackless artifact {name}"))
   };
   let expected=celc_packager::ExpectedGeneratedMetadata{
    message_catalog:Some(file("message-catalog.bin")?),
    initial_state:Some(file("initial-state.bin")?),
    actor_directory:Some(file("actor-type-directory.bin")?),
    actor_directory_hash:Some(file("actor-type-directory.sha256")?),
    native_frame_layout:Some(file("native-frame-layout.txt")?),
    ..Default::default()
   };
   (contract.state_schema,expected)
  }
  "hybrid"=>{
   let result=celc_actor::hybrid_llvm::generate(
    &ast,actor,version,&root
   ).map_err(|e|e.0)?;
   let expected=celc_packager::ExpectedGeneratedMetadata{
    message_catalog:Some(result.generated.message_catalog),
    initial_state:Some(result.generated.initial_state),
    async_contract:Some(result.async_contract),
    async_patches:result.async_patch_directory,
    ..Default::default()
   };
   (result.generated.schema,expected)
  }
  profile if profile.starts_with("async:")=>{
   let handler=profile.strip_prefix("async:").unwrap();
   if handler.is_empty(){return Err("missing async Handler".into());}
   let result=celc_native_async::actor_llvm::generate(
    &ast,actor,handler,version,&root
   ).map_err(|e|e.0)?;
   let expected=celc_packager::ExpectedGeneratedMetadata{
    async_contract:Some(result.contract_bytes),
    async_patch:result.state_patch_bytes,
    ..Default::default()
   };
   (result.contract.schema,expected)
  }
  _=>return Err("profile must be sync, hybrid, stackless or async:HANDLER".into())
 };
 let project=Path::new(&args[6]);
 let native=Path::new(&args[7]);
 let key_path=Path::new(&args[10]);
 let key_meta=fs::symlink_metadata(key_path).map_err(|e|e.to_string())?;
 if !key_meta.is_file()||key_meta.file_type().is_symlink(){
  return Err("signing key must be a regular non-symlink file".into());
 }
 if key_meta.len()!=32{
  return Err("signing key file must contain exactly 32 raw secret bytes".into());
 }
 #[cfg(unix)]
 {
  use std::os::unix::fs::PermissionsExt;
  if key_meta.permissions().mode()&0o077!=0{
   return Err("signing key file must not grant group/other access".into());
  }
 }
 let project_root=project.canonicalize().map_err(|e|e.to_string())?;
 let key_absolute=key_path.canonicalize().map_err(|e|e.to_string())?;
 if key_absolute.starts_with(&project_root){
  return Err("signing key cannot reside in generated project".into());
 }
 let secret=fs::read(key_path).map_err(|e|e.to_string())?;
 let seed:[u8;32]=secret.as_slice().try_into().map_err(|_|
  "signing key file changed during read"
 )?;
 let signer=ed25519_dalek::SigningKey::from_bytes(&seed);
 let counter=args[11].parse::<u64>().map_err(|e|e.to_string())?;
 let native_name=native.file_name().and_then(|s|s.to_str())
  .ok_or("native binary needs UTF-8 file name")?;
 let artifacts=celc_packager::NativeActorArtifacts{
  root:project_root,
  native_file:native.to_path_buf(),
  module_path:format!("native/{native_name}"),
  schema,manifest:format!("actor={actor}\nversion={version}\nprofile={}\n",args[5]).into_bytes(),
  target:args[8].clone()
 };
 let source=(&*source,celc_parser::source_file_name(path));
 let bundle=match args[5].as_str(){
  "stackless" if has_migration=>artifacts.sign_stackless_with_source(&expected,source,&signer,&args[9],counter),
  "stackless"=>artifacts.sign_with_expected(&expected,&signer,&args[9],counter),
  _=>artifacts.sign_guest_actor_with_source(&expected,source,&signer,&args[9],counter),
 }
  .map_err(|e|format!("signed ARB packaging: {e:?}"))?;
 // Never overwrite an already published signed release. Keep all
 // source errors before writing, then sync the immutable result.
 let output=Path::new(&args[12]);
 let mut file=fs::OpenOptions::new().write(true).create_new(true)
  .open(output).map_err(|e|format!("new ARB output: {e}"))?;
 file.write_all(&bundle).and_then(|_|file.sync_all())
  .map_err(|e|format!("write signed ARB: {e}"))?;
 #[cfg(unix)]
 if let Some(parent)=output.parent(){
  let dir=if parent.as_os_str().is_empty(){Path::new(".")}
   else{parent};
  fs::File::open(dir).and_then(|f|f.sync_all())
   .map_err(|e|format!("sync ARB directory: {e}"))?;
 }
 println!("wrote signed native Actor ARB {}",output.display());
 Ok(())
}
fn check_managed_code_change(previous:celc_parser::Program,next:celc_parser::Program,name:&str,from:u32,to:u32)->Result<(),String>{
 use cel_nested_vm::local_actor::Catalog;
 let compile=|mut source:celc_parser::Program,version,old|{
  let actor=source.items.iter_mut().find_map(|item|match item{
   celc_parser::Item::Actor(actor) if actor.name==name=>Some(actor),_=>None
  }).ok_or_else(||format!("Actor {name} does not exist"))?;
  if actor.state_version.is_some_and(|declared|declared!=version){
   return Err(format!("Actor {name} declares a different state version"));
  }
  actor.state_version=Some(version);
  Catalog::compile_code_change_source(source,old).map_err(|fault|format!("{fault:?}"))
 };
 if from==0||from>=to{return Err("code_change requires increasing positive Actor versions".into());}
 let previous=compile(previous,from,None)?;
 let next=compile(next,to,Some(&previous))?;
 previous.check_code_change(&next,name).map_err(|fault|format!("{fault:?}"))
}
fn go()->Result<(),String>{
 let args:Vec<String>=env::args().collect();
 if args[1..] == ["--version"] {
     println!("celc {}", env!("CARGO_PKG_VERSION"));
     return Ok(());
 }
 // Source-file AOT and explicit build-project use the shared compiler CLI.
 // Directory build remains the package/project toolchain command.
 if args.get(1).is_some_and(|command|command=="build-project" ||
    (command=="build" && args.get(2).is_some_and(|input|Path::new(input).extension().is_some_and(|ext|ext=="cer")))){
  return celc::build_cli(&args[1..]);
 }
 // Source-file `celc check FILE.cer` uses the native compiler check below so it
 // agrees with `celc build FILE.cer` on native entry contracts (e.g. MainFloatReturn).
 let is_native_file_check = args.len() == 3
  && args.get(1).is_some_and(|command| command == "check")
  && args.get(2).is_some_and(|input| Path::new(input).extension().is_some_and(|ext| ext == "cer"));
 if !is_native_file_check && args.get(1).is_some_and(|command|cel_eval::cli::recognizes(command)){
  process::exit(cel_eval::cli::run(&args[1..]));
 }
 if args.len()==2&&args[1]=="--help"{
  println!("{}\n\n{}",usage(),cel_eval::cli::USAGE);return Ok(());
 }
 if args.len()<3 {return Err(usage());}
 let op=args[1].as_str();
 let input=Path::new(&args[2]);
 match op{
  "actor-async-vm-check"|"actor-async-vm-mir"=>{
   if if op=="actor-async-vm-check"{args.len()!=5}else{!(5..=6).contains(&args.len())}{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|error|error.to_string())?;
   let ast=parsed_program(input)?;
   let local=celc_actor::local_actor::prepare(&ast).map_err(|error|error.0)?;
   let plan=cel_nested_vm::async_actor::Plan::compile(local.program(),&args[3],version)
    .map_err(|error|format!("async Actor VM profile: {error:?}"))?;
   if op=="actor-async-vm-check"{println!("async Actor {} v{}: {} Handlers lowered with async call programs",args[3],version,plan.contract().handlers.len());}
   else{
    let mut output=String::new();
    for handler in &plan.contract().handlers{
     let body=plan.handler_program(handler.id).ok_or("missing async Handler program")?;
     output.push_str(&format!("handler #{} {}\n{body:#?}\n",handler.id,handler.name));
    }
    if let Some(path)=args.get(5){fs::write(path,output).map_err(|error|error.to_string())?;}else{print!("{output}");}
   }
  }
  "actor-vm-check"|"actor-vm-mir"=>{
   if if op=="actor-vm-check"{args.len()!=5}else{!(5..=6).contains(&args.len())}{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|error|error.to_string())?;
   let ast=parsed_program(input)?;
   let plan=cel_nested_vm::actor::ActorPlan::compile_vm(&ast,&args[3],version)
    .map_err(|error|format!("Actor VM profile: {error:?}"))?;
   if op=="actor-vm-check"{
    println!("Actor {} v{}: {} state fields, {} typed Handlers lowered for interpreted VM",
     args[3],version,plan.contract().state.len(),plan.contract().handlers.len());
   }else{
    let mut output=String::new();
    for handler in &plan.contract().handlers{
     let function=plan.handler_mir(handler.id).ok_or("missing verified Handler MIR")?;
     output.push_str(&format!("handler #{} {}\n{function:#?}\n",handler.id,handler.name));
    }
    for function in plan.helper_functions(){output.push_str(&format!("helper {}\n{function:#?}\n",function.name));}
    if let Some(path)=args.get(5){fs::write(path,output).map_err(|error|error.to_string())?;}
    else{print!("{output}");}
   }
  }
  "owned-async-check"|"emit-owned-async-mir"=>{
   if if op=="owned-async-check"{args.len()!=4}else{!(4..=5).contains(&args.len())}{return Err(usage());}
   let ast=parsed_program(input)?;
   let plan=celc_async_mir::owned::lower_program(&ast,&args[3]).map_err(|error|format!("Owned async profile: {}",error.0))?;
   let output=format!("{plan:#?}\n");
   if op=="owned-async-check"{println!("async {}: {} reachable async functions lowered for interpreted VM",args[3],plan.functions().len());}
   else if let Some(path)=args.get(4){fs::write(path,output).map_err(|error|error.to_string())?;}
   else{print!("{output}");}
  }
  "check-project"=>{
   if args.len()!=4{return Err(usage());}
   let ast=project_program(input,&args[3])?;
   println!("project {}: {} linked functions and {} types passed source checks",
    args[3],ast.items.len(),ast.types.len());
  }
  "emit-project-mir"=>{
   if !(4..=5).contains(&args.len()){return Err(usage());}
   let ast=project_program(input,&args[3])?;
   let mir=synchronous_mir(&ast)?;
   if let Some(output)=args.get(4){fs::write(output,mir).map_err(|e|e.to_string())?;}
   else{print!("{mir}");}
  }
  "emit-project-llvm"|"build-project"=>{
   if args.len()!=5{return Err(usage());}
   let ast=project_program(input,&args[3])?;
   let output=Path::new(&args[4]);
   if op=="emit-project-llvm"{
    let ir=emit_ir(&ast).map_err(|e|e.0)?;
    fs::write(output,ir).map_err(|e|e.to_string())?;
   }else{
    native_link::build_program(&ast,output)?;
   }
   println!("linked {} -> {}",args[3],output.display());
  }
  "actor-stackless-llvm-generate"|"actor-stackless-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let out=Path::new(&args[5]);
   actor_stackless_llvm_project(input,&args[3],version,out)?;
   if op=="actor-stackless-llvm-build"{
    build_stackless_library(out)?;
   }
  }
  "actor-nested-llvm-generate"|"actor-nested-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   actor_nested_llvm_project(input,&args[3],version,output)?;
   if op=="actor-nested-llvm-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){
     return Err(format!("recursive native Actor cargo build failed: {status}"));
    }
   }
  }
  "actor-type-contract"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   actor_type_contract(input,&args[3],version,Path::new(&args[5]))?;
  }
  "actor-arb-sign"=>actor_arb_sign(&args)?,
  "actor-check-upgrade"=>{
   if args.len()!=7{return Err(usage());}
   let next_path=Path::new(&args[3]);
   let candidate=parsed_program(next_path)?;
   let from=args[5].parse::<u32>().map_err(|e|e.to_string())?;
   let to=args[6].parse::<u32>().map_err(|e|e.to_string())?;
   if candidate.items.iter().any(|item|matches!(item,celc_parser::Item::Actor(actor) if actor.name==args[4]&&!actor.upgrades.is_empty())){
    check_managed_code_change(parsed_program(input)?,candidate,&args[4],from,to)?;
    println!("compatible managed code_change {from} -> {to}");
    return Ok(());
   }
   let previous=program(input)?;
   let next=program(next_path)?;
   let root=Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
    .map_err(|e|e.to_string())?;
   let result=celc_compat::check(&previous,&next,&args[4],from,to,&root)
    .map_err(|errors|errors.into_iter()
     .map(|e|format!("{}: {}",e.code,e.message))
     .collect::<Vec<_>>().join("\n"))?;
   println!("compatible upgrade {} -> {}",result.old_version,result.new_version);
   for (id,name) in result.added_fields{println!("added field #{id}: {name}");}
   for name in result.added_handlers{println!("added handler: {name}");}
  }
  "actor-hybrid-llvm-generate"|"actor-hybrid-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   actor_hybrid_llvm_project(input,&args[3],version,output)?;
   if op=="actor-hybrid-llvm-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){
     return Err(format!("hybrid native Actor build failed: {status}"));
    }
   }
  }
  "actor-async-llvm-generate"|"actor-async-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   actor_async_llvm_project(input,&args[3],version,output)?;
   if op=="actor-async-llvm-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){
     return Err(format!("native async Actor LLVM build failed: {status}"));
    }
   }
  }
  "async-llvm-generate"|"async-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   llvm_guest_project(input,&args[3],version,output)?;
   if op=="async-llvm-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){return Err(format!("LLVM native Guest build failed: {status}"));}
    println!("LLVM native Guest built in {}/target/release",output.display());
   }
  }
  "async-generate"|"async-build"|"async-direct-generate"|"async-direct-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   let direct=op.starts_with("async-direct-");
   async_project(input,&args[3],version,output,direct)?;
   if op=="async-build"||op=="async-direct-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){return Err(format!("native async guest cargo failed: {status}"));}
    println!("async native guest built in {}/target/release",output.display());
   }
  }
  "actor-llvm-generate"|"actor-llvm-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   actor_llvm_project(input,&args[3],version,output)?;
   if op=="actor-llvm-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){
     return Err(format!("LLVM native Actor build failed: {status}"));
    }
    println!("native Actor GuestV1 built in {}/target/release",
     output.display());
   }
  }
  "actor-generate"|"actor-build"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   let output=Path::new(&args[5]);
   actor_project(input,&args[3],version,output)?;
   if op=="actor-build"{
    let status=Command::new("cargo").arg("build").arg("--release")
     .arg("--manifest-path").arg(output.join("Cargo.toml"))
     .status().map_err(|e|format!("cannot launch cargo: {e}"))?;
    if !status.success(){return Err(format!("guest cargo build failed: {status}"));}
    println!("native guest built under {}/target/release",output.display());
   }
  }
  "tokens"=>{
   let src=fs::read_to_string(input).map_err(|e|e.to_string())?;
   let tokens=celc_lexer::tokenize(&src).map_err(|diagnostics|
    diagnostics.iter().map(|d|format!("{:?}: {}",d.span,d.message)).collect::<Vec<_>>().join("\n"))?;
   for token in tokens{println!("{:?} @ {:?}",token.kind,token.span);}
  }
  "check"=>{
   let ast=program(input)?;
   println!("OK: {} items",ast.items.len());
  }
  "emit-async-llvm"=>{
   if args.len()!=5{return Err(usage());}
   let ast=program(input)?;
   let (actor_name,function_name)=match args[3].split_once('.'){
    Some((owner,name))=>(Some(owner),name),
    None=>(None,args[3].as_str()),
   };
   let function=match actor_name{
    Some(owner)=>ast.items.iter().find_map(|item|match item{
     celc_parser::Item::Actor(a) if a.name==owner=>
      a.handlers.iter().find(|f|f.name==function_name&&f.is_async),
     _=>None,
    }),
    None=>ast.items.iter().find_map(|item|match item{
     celc_parser::Item::Function(f) if f.name==function_name&&f.is_async=>Some(f),
     _=>None,
    }),
   }.ok_or_else(||format!("unknown async function {}",args[3]))?;
   let mir=celc_async_mir::lower(function).map_err(|e|e.0)?;
   let module=celc_async_llvm::emit(&mir).map_err(|e|e.0)?;
   let output=Path::new(&args[4]);
   fs::write(output,&module.llvm_ir).map_err(|e|e.to_string())?;
   let schema=format!(
    "symbol={}\nresult={:?}\nslots={:?}\neffects={:#?}\n",
    module.symbol,module.result,module.slots,module.effects
   );
   fs::write(output.with_extension("async-meta.txt"),schema)
    .map_err(|e|e.to_string())?;
   println!("emitted typed async LLVM core {}",output.display());
  }
  "emit-async-mir"=>{
   let ast=program(input)?;
   let mut count=0usize;
   for item in &ast.items{
    match item{
     celc_parser::Item::Function(f) if f.is_async=>{
      let ir=celc_async_mir::lower(f)
       .map_err(|e|format!("async fn {}: {}",f.name,e.0))?;
      println!("{ir:#?}");
      count+=1;
     }
     celc_parser::Item::Actor(actor)=>{
      for handler in &actor.handlers{
       if handler.is_async{
        let ir=celc_async_mir::lower(handler)
         .map_err(|e|format!("async {}.{}: {}",actor.name,handler.name,e.0))?;
        println!("{ir:#?}");
        count+=1;
       }
      }
     }
     _=>{},
    }
   }
   if count==0{return Err("no async functions or handlers".into());}
  }
  "emit-async"=>{
   let ast=program(input)?;
   let mut count=0usize;
   for item in &ast.items{
    match item{
     celc_parser::Item::Function(f) if f.is_async=>{
      let plan=celc_continuation::lower(f)
       .map_err(|e|format!("async fn {}: {}",f.name,e.0))?;
      println!("{plan:#?}");
      count+=1;
     }
     celc_parser::Item::Actor(actor)=>{
      for handler in &actor.handlers{
       if handler.is_async{
        let plan=celc_continuation::lower(handler)
         .map_err(|e|format!("async on {}.{}: {}",actor.name,handler.name,e.0))?;
        println!("{plan:#?}");
        count+=1;
       }
      }
     }
     _=>{},
    }
   }
   if count==0{return Err("no async functions or handlers in module".into());}
  }
  "emit-mir"=>{
   let ast=program(input)?;
   print!("{}",synchronous_mir(&ast)?);
  }
  "emit-llvm"=>{
   let output=output_path(input,args.get(3),"ll");
   fs::write(&output,emit_ir(&program(input)?).map_err(|e|e.0)?)
    .map_err(|e|e.to_string())?;
   println!("{}",output.display());
  }
  "build"=>{
   let ext=if cfg!(windows){"exe"}else{"out"};
   let output=output_path(input,args.get(3),ext);
   build(input,&output)?;
  }
  "run-native"=>{
   let mut output=env::temp_dir();
   let exe=if cfg!(windows){format!("cel-run-{}.exe",process::id())}
    else{format!("cel-run-{}",process::id())};
   output.push(exe);
   build(input,&output)?;
   let status=Command::new(&output).status().map_err(|e|e.to_string())?;
   let _=fs::remove_file(&output);
   let _=fs::remove_file(output.with_extension("ll"));
   if !status.success(){return Err(format!("program exited with {status}"));}
  }
  _=>return Err(usage()),
 }
 Ok(())
}
fn main(){if let Err(err)=go(){eprintln!("{err}");process::exit(1);}}
#[cfg(test)]
mod stackless_build_tests{
 #[test]
 fn checks_managed_code_change_against_the_previous_actor_source(){
  let old=celc_parser::parse("actor Counter { state { total: i64 = 0 } }").unwrap();
  let source=r#"
   adjust(n: i64): i64 -> n + 1.
   actor Counter version 2 {
    state { balance: Option<i64> = None() }
    code_change(1, old) -> Ok(State { balance: Some(adjust(old.total)) }).
   }
  "#;
  super::check_managed_code_change(old.clone(),celc_parser::parse(source).unwrap(),"Counter",1,2).unwrap();
  let bad=celc_parser::parse(&source.replace("old.total","old.missing")).unwrap();
  assert!(super::check_managed_code_change(old,bad,"Counter",1,2).is_err());
 }
 use super::*;
 use std::time::{SystemTime,UNIX_EPOCH};
 fn scratch()->PathBuf{
  static NEXT:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
  let serial=NEXT.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
  let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
   .as_nanos();
  let path=env::temp_dir().join(format!(
   "cel-stackless-collect-{}-{nonce}-{serial}",process::id()
  ));
  fs::create_dir(&path).unwrap();
  path
 }
 #[test]
 fn frontend_rejects_invalid_print_before_codegen(){
  let root=scratch();
  let path=root.join("print.cer");
  for (source,code) in [
   ("fn main(){print(1);}","TypeMismatch"),
   ("fn main(){print();}","ArgumentCount"),
   ("fn main(){print(\"a\",\"b\");}","ArgumentCount"),
  ]{
   fs::write(&path,source).unwrap();
   assert!(program(&path).unwrap_err().contains(code),"accepted {source}");
  }
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn callable_errors_agree_between_native_check_and_vm(){
  for (source,code) in [
   ("add(n: u64): u64 -> n + 1. main(): u64 -> f: Fn<bool, bool> = fn_ref(add), 0.","TypeMismatch"),
   ("main(): u64 -> f = fn_ref(missing), f(1).","E_SPECIALIZE"),
   (r#"main(): u64 -> label = "hello", f = fn[label: String](): u64 -> len(label) end, len(label) + f()."#,"UseAfterMove"),
  ]{
   let parsed=celc_parser::parse(source).unwrap();
   let native=check_program(parsed).unwrap_err();
   let Err(vm)=cel_eval::evaluate(source,cel_eval::Mode::Program,Default::default()) else{
    panic!("VM accepted {source}");
   };
   assert_eq!(vm.len(),1,"{source}");
   assert_eq!(vm[0].code,code,"{source}");
   let expected_vm=match &vm[0].location{
    Some(loc)=>format!("{}:{}: {}: {}",loc.line,loc.column,vm[0].code,vm[0].message),
    None=>format!("{}: {}",vm[0].code,vm[0].message),
   };
   assert_eq!(native,expected_vm,"{source}");
  }
 }
 #[test]
 fn frontend_nested_tail_expressions_reach_native_codegen(){
  let ast=program(Path::new(concat!(env!("CARGO_MANIFEST_DIR"),
   "/../../examples/native-checks/nested-tail.cer"))).unwrap();
  emit_ir(&ast).unwrap();
 }
 #[test]
 fn frontend_nominal_data_types_reach_native_codegen(){
  for source in ["/../../examples/native-checks/user-types.cer",
                 "/../../examples/user-types/main.cer",
                 "/../../examples/user-types/field-order.cer"]{
   let path=PathBuf::from(format!("{}{source}",env!("CARGO_MANIFEST_DIR")));
   let ast=program(&path).unwrap();
   assert!(!ast.types.is_empty());
   emit_ir(&ast).unwrap();
  }
 }
 #[test]
 fn frontend_sequences_and_text_share_the_recursive_native_abi(){
  for source in ["/../../examples/native-checks/sequences.cer",
                 "/../../examples/native-checks/strings.cer",
                 "/../../examples/collections/main.cer"]{
   let path=PathBuf::from(format!("{}{source}",env!("CARGO_MANIFEST_DIR")));
   let ast=program(&path).unwrap();
   assert!(celc_mir::needs_recursive_values(&ast));
   celc_mir::nested::lower(&ast).unwrap();
   emit_ir(&ast).unwrap();
  }
 }
 #[test]
 fn frontend_rejects_optional_owned_reinitialization_after_move(){
  let root=scratch();
  let path=root.join("ownership.cer");
  for operator in ["andalso","orelse"]{
   fs::write(&path,format!(r#"
    fn consume(value:String)->bool{{return true;}}
    fn evaluate(flag:bool)->bool{{
     value:String="old";consume(value);
     ready=flag {operator} ((value="new")=="new");
     consume(value);return ready;
    }}
   "#)).unwrap();
   let error=program(&path).unwrap_err();
   assert!(error.contains("UseAfterMove"),"{error}");
   assert!(!error.contains("TypeMismatch"),"{error}");
  }
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn frontend_scalar_generics_reach_llvm_after_validation(){
  let ast=program(Path::new(concat!(env!("CARGO_MANIFEST_DIR"),
   "/../../examples/generic-scalar/main.cer"))).unwrap();
  let ir=emit_ir(&ast).unwrap();
  assert!(ir.contains("@cel___cel_mono_"),"{ir}");
 }
 #[test]
 fn frontend_generic_sum_match_bindings_reach_llvm(){
  let ast=program(Path::new(concat!(env!("CARGO_MANIFEST_DIR"),
   "/../../examples/tagged-native/generic-sums.cer"))).unwrap();
  let ir=emit_ir(&ast).unwrap();
  assert!(ir.contains("@cel___cel_mono_preserve__u64_bool"),"{ir}");
 }
 #[test]
 fn frontend_emits_llvm_for_compact_nested_type_assignments(){
  let root=scratch();
  let path=root.join("nested.cer");
  fs::write(&path,"fn main()->Option<Result<u64,bool>>{
   value:Option<Result<u64,bool>>=Some(Ok(7));return value;}")
   .unwrap();
  let ast=program(&path).unwrap();
  let ir=emit_ir(&ast).unwrap();
  assert!(ir.contains("define [24 x i8] @cel_main("),"{ir}");
  assert!(ir.contains("define i32 @main()"),"{ir}");
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn stackless_compiler_artifacts_reproduce_exact_typed_actor_metadata(){
  let source=r#"actor Counter {
   state { count:u64=0 }
   on Put(next:u64)->u64 {
    state.count=next;
    return state.count;
   }
  }"#;
  let ast=celc_parser::parse(source).unwrap();
  let (contract,files)=stackless_artifacts(&ast,"Counter",1).unwrap();
  let get=|name:&str|files.iter()
   .find(|(filename,_)|filename==name).unwrap().1.clone();
  assert_eq!(get("actor-type-directory.bin"),contract.directory);
  assert_eq!(get("initial-state.bin"),
   contract.initial_state_bytes().unwrap());
  assert_eq!(get("message-catalog.bin"),
   contract.catalog_bytes().unwrap());
  let description=String::from_utf8(
   get("native-frame-layout.txt")
  ).unwrap();
  assert!(description.contains("handler=1"));
  assert!(description.contains("frame_abi=ptr_frame_ptr_u32_fuel"));
  let exports=String::from_utf8(get("actor-stackless.def")).unwrap();
  let entry=description.lines().find_map(|line|line.strip_prefix("entry="))
   .unwrap();
  assert_eq!(exports,format!("LIBRARY actor-stackless\nEXPORTS\n {entry}\n"));
  let (again,second)=stackless_artifacts(&ast,"Counter",1).unwrap();
  assert_eq!(contract.directory_hash,again.directory_hash);
  assert_eq!(files,second);
 }
 #[test]
 fn stackless_build_collects_handlers_in_numeric_id_order(){
  let root=scratch();
  fs::write(root.join("handler-22.ll"),b"define i32 @a(){ret i32 0}").unwrap();
  fs::write(root.join("handler-4.ll"),b"define i32 @b(){ret i32 0}").unwrap();
  fs::write(root.join("native-frame-layout.txt"),b"metadata").unwrap();
  let items=collect_stackless_units(&root).unwrap();
  assert_eq!(items.iter().map(|(id,_)|*id).collect::<Vec<_>>(),
   vec![4,22]);
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn stackless_build_rejects_empty_or_invalid_handler_source(){
  let root=scratch();
  assert!(collect_stackless_units(&root).is_err());
  fs::write(root.join("handler-1.ll"),b"").unwrap();
  assert!(collect_stackless_units(&root).is_err());
  fs::remove_dir_all(root).unwrap();
 }
}
