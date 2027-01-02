#![recursion_limit = "256"]
//! Source-to-Typed-MIR evaluation without clang or executable artifacts.
//! Synchronous functions, async main, one-shot and resident Actor calls.
//! Execution limits are cooperative logical budgets, not an OS sandbox.
pub mod cli;
pub mod asynchronous;
mod service_update;
mod service_status;
mod node_status;
#[cfg(test)]
#[path="deployment_tests.rs"] mod deployment_tests;
pub mod resident;
mod observer;
mod code_server;
pub mod release_agent;
pub mod release_journal;
#[cfg(test)]
#[path="socket_service_tests.rs"] mod socket_service_tests;
#[cfg(test)]
#[path="service_codec_tests.rs"] mod service_codec_tests;
#[cfg(test)]
#[path="service_lifecycle_tests.rs"] mod service_lifecycle_tests;
#[cfg(test)]
#[path="operation_wait_tests.rs"] mod operation_wait_tests;
#[cfg(test)]
#[path="service_budget_tests.rs"] mod service_budget_tests;
#[cfg(test)]
#[path="service_recovery_tests.rs"] mod service_recovery_tests;
#[cfg(test)]
#[path="select_tests.rs"] mod select_tests;
#[cfg(test)]
#[path="suspending_expression_tests.rs"] mod suspending_expression_tests;
#[cfg(test)]
#[path="suspending_collection_tests.rs"] mod suspending_collection_tests;
#[cfg(test)]
#[path="closure_session_tests.rs"] mod closure_session_tests;
#[cfg(test)]
#[path="shared_disabled_tests.rs"] mod shared_disabled_tests;
#[cfg(test)]
#[path="generic_nominal_tests.rs"] mod generic_nominal_tests;
#[cfg(test)]
#[path="heap_trait_tests.rs"] mod heap_trait_tests;
#[cfg(test)]
#[path="owned_contract_tests.rs"] mod owned_contract_tests;
#[cfg(test)] #[path="associated_trait_tests.rs"] mod associated_trait_tests;
#[cfg(test)] #[path="where_trait_tests.rs"] mod where_trait_tests;
#[cfg(test)] #[path="super_trait_tests.rs"] mod super_trait_tests;
pub mod spawn;
mod shutdown_signals;
pub mod crash_dump;
pub mod shell;
#[cfg(test)]
#[path="ref_receive_tests.rs"]
mod ref_receive_tests;
#[cfg(test)]
mod primitive_tests;
#[cfg(test)]
mod macro_tests;
#[cfg(test)]
mod conditional_tests;
#[cfg(test)]
mod void_tests;
#[cfg(test)]
mod float_tests;
#[cfg(test)] mod syntax_parity_tests;
#[cfg(test)]
#[path="await_input_tests.rs"]
mod awaited_inputs;
use std::ops::Range;
use celc_parser::{Item,Program};
use celc_mir::sum_layout::ValueShape;
pub use cel_nested_vm::eval::{Options,Outcome};

pub const MAX_SOURCE_BYTES:usize=celc_lexer::MAX_SOURCE_BYTES;
const MAX_SOURCE_TOKENS:usize=celc_lexer::MAX_SOURCE_TOKENS;
const MAX_SOURCE_NESTING:usize=256;
const SNIPPET_ENTRY:&str=celc_project::EVAL_SNIPPET_ENTRY;
const SNIPPET_PREFIX:&str="__cel_eval_entry() ->\n";

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Mode{Program,Snippet}
#[derive(Clone,Debug)]
pub struct Location{
 pub start:usize,pub end:usize,pub line:usize,pub column:usize,
}
pub use celc_hir::Severity;

#[derive(Clone,Debug)]
pub struct Diagnostic{
 pub stage:&'static str,pub severity:Severity,pub code:String,pub message:String,pub location:Option<Location>,
}
impl Diagnostic{
 pub fn new(stage:&'static str,code:impl Into<String>,message:impl Into<String>)->Self{
  Self{stage,severity:Severity::Error,code:code.into(),message:message.into(),location:None}
 }
 pub fn warning(stage:&'static str,code:impl Into<String>,message:impl Into<String>)->Self{
  Self{stage,severity:Severity::Warning,code:code.into(),message:message.into(),location:None}
 }
 pub(crate) fn from_hir(error:celc_hir::Diagnostic)->Self{
  let location=error.location.filter(|loc|loc.line>0).map(|loc|Location{
   start:loc.start as usize,end:loc.end as usize,line:loc.line as usize,column:loc.column as usize,
  });
  Self{stage:"type",severity:error.severity,code:error.code.into(),message:error.message,location}
 }
 fn source(stage:&'static str,code:&str,message:String,source:&str,span:Range<usize>)->Self{
  let mut start=span.start.min(source.len());
  while !source.is_char_boundary(start){start-=1;}
  let end=span.end.max(start).min(source.len());
  let prefix=&source[..start];
  let line=prefix.bytes().filter(|&byte|byte==b'\n').count()+1;
  let column=prefix.rsplit('\n').next().unwrap_or("").chars().count()+1;
  Self{stage,severity:Severity::Error,code:code.into(),message,location:Some(Location{start,end,line,column})}
 }
}
pub struct Execution{pub outcome:Outcome,pub result_type:Option<ValueShape>,pub checked_only:bool}
#[derive(Clone,Debug)]
pub struct ActorEntry{pub actor:String,pub handler:String,pub arguments:Vec<String>}
#[derive(Clone,Debug)]
pub struct Runtime{
 pub code_modules:std::sync::Arc<[String]>,
 pub application:Option<(String,String)>,
 pub package_modules:Option<std::sync::Arc<std::collections::BTreeMap<String,String>>>,
 pub package_ccm_modules:Option<std::sync::Arc<std::collections::BTreeMap<String,Vec<u8>>>>,
 pub code_path:celc_project::code_path::CodePath,
 pub code_root:Option<std::path::PathBuf>,
 pub observer:Option<std::net::SocketAddr>,
 /// Optional live JSON diagnostics on stderr for an explicit service entry.
 pub service_status_interval:Option<std::time::Duration>,
 /// Contract schema used by program entries importing remote Actors.
 pub schema_version:u32,
 pub service_update:Option<crate::spawn::Options>,
 pub service:Option<ServiceConfig>,
 /// Explicitly share the finite invocation's fuel across local Actors.
 pub async_snippet:bool,pub actor:Option<ActorEntry>,pub io:Option<cel_nested_vm::std_io::Config>,
 pub check_only:bool,
 pub warn_unused:bool,
 pub max_actors:usize,pub mailbox_capacity:usize,pub schedulers:usize,
 pub node:Option<cel_distributed::rpc_node::Config>,
 pub process:cel_nested_vm::process::Context,
 /// One-shot managed execution bounds draining after a shutdown request.
 /// Embedded/resident services retain their explicit host lifecycle.
 pub shutdown_grace:std::time::Duration,pub handle_signals:bool,
}
pub fn default_schedulers()->usize{std::thread::available_parallelism().map(usize::from).unwrap_or(1)}
impl Default for Runtime{fn default()->Self{Self{code_modules:Default::default(),package_modules:None,package_ccm_modules:None,application:None,code_path:Default::default(),code_root:None,observer:None,service_status_interval:None,schema_version:1,service_update:None,service:None,async_snippet:false,actor:None,io:None,check_only:false,warn_unused:false,max_actors:1_048_576,mailbox_capacity:0,schedulers:default_schedulers(),node:None,process:Default::default(),shutdown_grace:std::time::Duration::from_secs(5),handle_signals:false}}}
/// Trusted long-running entry with explicitly selected control handlers.
#[derive(Clone,Debug)]
pub struct ServiceConfig{pub control_handlers:Vec<String>,pub request_timeout:std::time::Duration}
impl Default for ServiceConfig{fn default()->Self{Self{control_handlers:vec![],request_timeout:std::time::Duration::from_secs(30)}}}
type Result<T>=std::result::Result<T,Vec<Diagnostic>>;

fn source_tokens(source:&str)->Result<Vec<celc_lexer::Token>>{
 if source.len()>MAX_SOURCE_BYTES{
  return Err(vec![Diagnostic::new("input","E_SOURCE_LIMIT",format!("dynamic source exceeds {} bytes",MAX_SOURCE_BYTES))]);
 }
 let tokens=celc_lexer::tokenize(source).map_err(|errors|errors.into_iter().map(|error|
  Diagnostic::source("lex","E_LEX",error.message,source,error.span)).collect::<Vec<_>>())?;
 if tokens.len()>MAX_SOURCE_TOKENS{
  return Err(vec![Diagnostic::new("input","E_SOURCE_LIMIT",format!("dynamic source exceeds {} tokens",MAX_SOURCE_TOKENS))]);
 }
 Ok(tokens)
}
fn checked_conditionals<'a>(
 source:&str,tokens:&'a [celc_lexer::Token],macros:&celc_parser::MacroDefinitions,
)->Result<std::borrow::Cow<'a,[celc_lexer::Token]>>{
 let tokens=celc_parser::select_conditionals(tokens,macros,0).map_err(|error|vec![
  Diagnostic::source("parse","E_PARSE",error.diagnostic.message,source,error.diagnostic.span)])?;
 let mut delimiters=Vec::new();
 for (index,token) in tokens.iter().enumerate(){
  if matches!(&token.kind,celc_lexer::Kind::Ident(name) if name.starts_with(celc_actor::local_actor::PREFIX)){
   return Err(vec![Diagnostic::source("input","E_RESERVED", "reserved local Actor identifier".into(),source,token.span.clone())]);
  }
  if celc_parser::starts_receive_block(&tokens[index..]){delimiters.push("end");}
  if let celc_lexer::Kind::Symbol(symbol)|celc_lexer::Kind::Keyword(symbol)=token.kind{
   match symbol{
    "("=>delimiters.push(")"),"["=>delimiters.push("]"),
    "{"|"#{"=>delimiters.push("}"),"<<"=>delimiters.push(">>"),
    "begin"|"case"|"if"=>delimiters.push("end"),
    ")"|"]"|"}"|">>"|"end" if delimiters.last()==Some(&symbol)=>{delimiters.pop();},
    _=>{},
   }
  }
  if delimiters.len()>MAX_SOURCE_NESTING{
   return Err(vec![Diagnostic::source("input","E_SOURCE_LIMIT",
    "dynamic source exceeds nesting limit".into(),source,token.span.clone())]);
  }
 }
 Ok(tokens)
}
fn check_source(source:&str)->Result<()>{
 checked_conditionals(source,&source_tokens(source)?,&Default::default()).map(|_|())
}
/// Validate and lower callable values for the synchronous native executable
/// frontend. The native entry adds only its process-result ABI restrictions.
pub fn prepare_native_program(ast:Program)->Result<Program>{
 prepare(ast,Mode::Program,true)
}
fn prepare(ast:Program,mode:Mode,native_entry:bool)->Result<Program>{
 if !ast.imports.is_empty(){
  return Err(vec![Diagnostic::new("link","E_IMPORTS",
   "single-source evaluation does not resolve imports; use a linked project")]);
 }
 if ast.items.iter().any(|item|match item{
  Item::Actor(_)=>true,Item::Function(function)=>function.is_async,
 }){
  return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED",
   "synchronous entry cannot include Actor declarations; use Actor operations from main or --actor/--handler")]);
 }
 let mut ast=celc_async_mir::callables::prepare_synchronous(&ast).map_err(|error|vec![
  Diagnostic::new("specialize","E_SPECIALIZE",error.0)])?;
 if mode==Mode::Snippet{
  let output=celc_hir::infer_tail(&ast,SNIPPET_ENTRY).map_err(|errors|errors.into_iter().map(
   Diagnostic::from_hir).collect::<Vec<_>>())?;
  if let Some(Item::Function(entry))=ast.items.iter_mut().find(|item|
   matches!(item,Item::Function(function) if function.name==SNIPPET_ENTRY)){
   entry.output=output;
  }
 }
 check_specialized_profile(&ast,native_entry)?;
 Ok(ast)
}
/// Check an already-linked, synchronous AST with no generic templates left.
/// Shell inference adds its typed result and binding captures after that pass;
/// re-specializing would reject the compiler's own generated function names.
fn check_specialized(ast:&Program)->Result<()>{
 check_specialized_profile(ast,false)
}
fn check_specialized_profile(ast:&Program,native_entry:bool)->Result<()>{
 let types=if native_entry{celc_hir::check(ast)}else{celc_hir::check_dynamic(ast)};
 let mut errors:Vec<_>=types.into_iter().map(Diagnostic::from_hir).collect();
 errors.extend(celc_effects::check(ast).into_iter().map(|error|
  Diagnostic::new("effect",error.code,error.message)));
 errors.extend(celc_ownership::check(ast).into_iter().map(|error|
  Diagnostic::new("ownership",error.code,error.message)));
 if !errors.is_empty(){return Err(errors);}
 Ok(())
}
pub fn evaluate(source:&str,mode:Mode,options:Options)->Result<Execution>{
 evaluate_with_runtime(source,mode,options,Runtime::default())
}
pub fn evaluate_with_runtime(source:&str,mode:Mode,options:Options,runtime:Runtime)->Result<Execution>{
 evaluate_source(source,"<source>",mode,options,runtime)
}
fn evaluate_source(source:&str,file:&str,mode:Mode,options:Options,mut runtime:Runtime)->Result<Execution>{
 if mode==Mode::Program&&runtime.async_snippet{return Err(vec![Diagnostic::new("arguments","E_ARGUMENTS","async snippet mode requires a snippet")]);}
 let paths=if mode==Mode::Program{
  runtime.code_path.directories(runtime.code_root.as_deref()).map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?
 }else{
  celc_project::code_path::sdk_cbin_directories()
 };
 let external_macros=celc_project::load_source_macros(source,paths.clone())
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 let ast=if mode==Mode::Program{
  parse_checked_program_with_macros(source,file,&external_macros)?
 }else{
  checked_conditionals(source,&source_tokens(source)?,&external_macros)?;
  let prefix=if runtime.async_snippet{"async __cel_eval_entry() ->\n"}else{SNIPPET_PREFIX};
  let wrapped=format!("{prefix}{source}\n.");
  let offset=prefix.len();
  let context=celc_parser::SourceContext{file,synthetic_prefix_bytes:offset,snippet:true};
  let (ast,_)=celc_parser::parse_source(&wrapped,context,&[],&external_macros)
   .map_err(|errors|errors.into_iter().map(|error|{
    Diagnostic::source("parse","E_PARSE",error.message,source,
     error.span.start.saturating_sub(offset)..error.span.end.saturating_sub(offset))
   }).collect::<Vec<_>>())?;
  ast
 };
 let unused_warnings=if runtime.warn_unused{
  celc_hir::check_unused_vars(&ast).into_iter().map(Diagnostic::from_hir).collect::<Vec<_>>()
 }else{Vec::new()};
 let (ast,names)=if mode==Mode::Program{
  celc_project::link_code_image(ast,paths)
 }else{celc_project::link_standard_snippet(ast)}.map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.code_modules=names.into();
 let result=dispatch(ast,mode,options,runtime);
 if result.is_ok()&&!unused_warnings.is_empty(){
  for w in &unused_warnings{
   match &w.location{
    Some(loc)=>eprintln!("{file}:{}:{}: warning[{}]: {}",loc.line,loc.column,w.code,w.message),
    None=>eprintln!("{file}: warning[{}]: {}",w.code,w.message),
   }
  }
 }
 result
}
fn parse_checked_program_with_macros(source:&str,file:&str,external_macros:&celc_parser::MacroDefinitions)->Result<Program>{
 let tokens=source_tokens(source)?;
 checked_conditionals(source,&tokens,external_macros)?;
 let context=celc_parser::SourceContext{file,synthetic_prefix_bytes:0,snippet:false};
 celc_parser::parse_source(source,context,&[],external_macros).map(|(ast,_)|ast)
  .map_err(|errors|errors.into_iter().map(|e|Diagnostic::source("parse","E_PARSE",e.message,source,e.span)).collect())
}
fn parse_checked_program(source:&str,file:&str)->Result<Program>{
 let external_macros=celc_project::load_standard_source_macros(source)
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 parse_checked_program_with_macros(source,file,&external_macros)
}
/// Evaluate a bounded, linked synchronous or async-main project. Its loader
/// retains its own module/path limits; diagnostics without spans stay unlocated.
pub fn evaluate_project(root:&std::path::Path,entry_module:&str,options:Options)->Result<Execution>{
 evaluate_project_with_runtime(root,entry_module,options,Runtime::default())
}
pub fn evaluate_project_with_runtime(root:&std::path::Path,entry_module:&str,options:Options,mut runtime:Runtime)->Result<Execution>{
 if runtime.async_snippet||runtime.actor.is_some(){return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED","run-project accepts a parameterless main; start linked Actors from main")]);}
 if let Ok(cfg)=celc_project::config::ProjectConfig::load(root){
  runtime.application=Some((cfg.app.clone(),cfg.vsn.clone()));
  if !cfg.nifs.is_empty(){
   cel_nested_vm::nif::build_and_load_nifs(&cfg.root,&cfg.nifs,true)
    .map_err(|e|vec![Diagnostic::new("nif","E_NIF",e)])?;
  }
 }
 runtime.code_root=Some(root.to_owned());
 let (ast,names)=celc_project::load_path_image(root,entry_module,false,&runtime.code_path).map_err(|error|vec![
  Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.code_modules=names.into();dispatch(ast,Mode::Program,options,runtime)
}
pub fn evaluate_in_memory_project_with_runtime(modules:&std::collections::BTreeMap<String,String>,entry_module:&str,options:Options,runtime:Runtime)->Result<Execution>{
 if runtime.async_snippet||runtime.actor.is_some(){return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED","project execution accepts a parameterless main")]);}
 eval_package_modules(std::sync::Arc::new(modules.clone()),entry_module,options,runtime)
}
pub(crate) fn evaluate_entry_with_runtime(source:&str,entry:&str,options:Options,mut runtime:Runtime)->Result<Execution>{
 let paths=runtime.code_path.directories(runtime.code_root.as_deref())
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 let external_macros=celc_project::load_source_macros(source,paths.clone())
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 let ast=parse_checked_program_with_macros(source,"<input>",&external_macros)?;
 let (ast,names)=celc_project::link_code_image(ast,paths)
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.code_modules=names.into();
 dispatch_entry(ast,Mode::Program,entry,options,runtime)
}
pub(crate) fn evaluate_in_memory_entry_with_runtime(modules:&std::collections::BTreeMap<String,String>,entry_module:&str,entry:&str,options:Options,mut runtime:Runtime)->Result<Execution>{
 if runtime.async_snippet||runtime.actor.is_some(){return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED","project execution accepts a parameterless main")]);}
 let modules=std::sync::Arc::new(modules.clone());
 let (ast,names)=celc_project::load_memory_image(&modules,entry_module,false).map_err(|error|vec![
  Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.package_modules=Some(modules);runtime.code_modules=names.into();
 dispatch_entry(ast,Mode::Program,entry,options,runtime)
}
pub(crate) fn evaluate_in_memory_project_cached(modules:&std::collections::BTreeMap<String,String>,entry_module:&str,options:Options,mut runtime:Runtime,cache:&std::sync::Mutex<celc_project::ParsedModuleCache>)->Result<Execution>{
 if runtime.async_snippet||runtime.actor.is_some(){return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED","project execution accepts a parameterless main")]);}
 let modules=std::sync::Arc::new(modules.clone());
 let (ast,names)={
  let mut guard=cache.lock().unwrap();
  celc_project::load_memory_image_cached(&modules,entry_module,false,&mut guard)
 }.map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.package_modules=Some(modules);runtime.code_modules=names.into();
 dispatch(ast,Mode::Program,options,runtime)
}
fn eval_package_modules(modules:std::sync::Arc<std::collections::BTreeMap<String,String>>,entry_module:&str,options:Options,mut runtime:Runtime)->Result<Execution>{
 let (ast,names)=celc_project::load_memory_image(&modules,entry_module,false).map_err(|error|vec![
  Diagnostic::new("link","E_LINK",error.0)])?;
 runtime.package_modules=Some(modules);runtime.code_modules=names.into();dispatch(ast,Mode::Program,options,runtime)
}
/// Pre-compiled synchronous program that can invoke multiple 0-arity entry
/// functions (such as `test_*`) without re-parsing, re-linking, or re-lowering.
pub struct PreparedSyncProgram{
 program:cel_nested_vm::eval::Program,
 result_types:std::collections::HashMap<String,Option<ValueShape>>,
}
impl PreparedSyncProgram{
 pub fn compile_standalone(source:&str,file:&str)->Result<Option<Self>>{
   let ast=parse_checked_program(source,file)?;
  let ast=celc_project::link_standard_imports(ast).map_err(|e|vec![Diagnostic::new("link","E_LINK",e.0)])?;
  Self::from_linked(ast)
 }
 pub fn compile_in_memory(modules:&std::collections::BTreeMap<String,String>,entry_module:&str)->Result<Option<Self>>{
  let ast=celc_project::load_in_memory_dynamic(modules,entry_module).map_err(|e|vec![Diagnostic::new("link","E_LINK",e.0)])?;
  Self::from_linked(ast)
 }
 pub(crate) fn compile_in_memory_cached(modules:&std::collections::BTreeMap<String,String>,entry_module:&str,cache:&mut celc_project::ParsedModuleCache)->Result<Option<Self>>{
  let (ast,_)=celc_project::load_memory_image_cached(modules,entry_module,false,cache).map_err(|e|vec![Diagnostic::new("link","E_LINK",e.0)])?;
  Self::from_linked(ast)
 }
 fn from_linked(ast:Program)->Result<Option<Self>>{
  let has_async=ast.items.iter().any(|item|matches!(item,Item::Function(f) if f.is_async));
  if has_async||celc_actor::local_actor::uses_operations(&ast,false){return Ok(None);}
  let ast=prepare(ast,Mode::Program,false)?;
  let functions=celc_mir::nested::lower(&ast).map_err(|error|vec![Diagnostic::new("lower","E_MIR",error.0)])?;
  let result_types=functions.iter().map(|f|(f.name.clone(),f.signature.result.clone())).collect();
  let program=cel_nested_vm::eval::Program::new(functions).map_err(|error|vec![Diagnostic::new("verify",error.code(),error.to_string())])?;
  Ok(Some(Self{program,result_types}))
 }
 pub fn run_entry(&self,entry:&str,options:Options)->Result<Execution>{
  let target=if self.result_types.contains_key(entry){
   entry.to_owned()
  }else{
   let suffix=format!("__{entry}");
   self.result_types.keys().find(|k|k.ends_with(&suffix)).cloned().unwrap_or_else(||entry.to_owned())
  };
  let result_type=self.result_types.get(&target).cloned().flatten();
  let outcome=self.program.run(&target,&[],options);
  Ok(Execution{outcome,result_type,checked_only:false})
 }
}
/// Pre-compiled standalone program (synchronous, stackless C1M process, or async Actor)
/// so callers and benchmarks can amortize parsing, linking, MIR lowering, and JIT codegen.
pub struct PreparedProgram {
 inner: PreparedProgramKind,
}
enum PreparedProgramKind {
 Sync(PreparedSyncProgram),
 Managed(asynchronous::CompiledManaged),
}
impl PreparedProgram {
 pub fn compile_standalone(source: &str, file: &str) -> Result<Self> {
  Self::compile_standalone_with_runtime(source, file, &Runtime::default())
 }
 pub fn compile_standalone_with_runtime(source: &str, file: &str, runtime: &Runtime) -> Result<Self> {
  let ast = parse_checked_program(source, file)?;
  let ast = celc_project::link_standard_imports(ast).map_err(|e| vec![Diagnostic::new("link", "E_LINK", e.0)])?;
  if let Some(sync_prog) = PreparedSyncProgram::from_linked(ast.clone())? {
   return Ok(Self { inner: PreparedProgramKind::Sync(sync_prog) });
  }
  let managed = asynchronous::compile_managed_entry(ast, Mode::Program, "main", runtime)?;
  Ok(Self { inner: PreparedProgramKind::Managed(managed) })
 }
 pub fn run_main(&self, options: Options) -> Result<Execution> {
  self.run_main_with_runtime(options, Runtime::default())
 }
 pub fn run_main_with_runtime(&self, options: Options, runtime: Runtime) -> Result<Execution> {
  match &self.inner {
   PreparedProgramKind::Sync(s) => s.run_entry("main", options),
   PreparedProgramKind::Managed(m) => asynchronous::execute_compiled_managed(m, options, runtime),
  }
 }
}
/// Build the `CPL2` / `CPS2` / `CELX1` `EXEC` pre-linked fast-path image:
/// - Synchronous applications emit pre-lowered `CEXE` SSA MIR (`Vec<nested::Function>`).
/// - Async / Actor applications emit pre-linked `CLNK` binary `Program`.
pub fn build_prelinked_exec_image(
 linked: &Program,
 include_locations: bool,
) -> std::result::Result<Option<celc_project::bundle::PrelinkedImage>, String> {
 let managed = linked.items.iter().any(|item| {
  matches!(item, Item::Actor(_)) || matches!(item, Item::Function(f) if f.is_async)
 }) || celc_actor::local_actor::uses_operations(linked, false);
 if managed {
  let bytes = celc_parser::ccm_codec::encode_linked_program_blob(linked, include_locations, true);
  return Ok(Some(celc_project::bundle::PrelinkedImage::LinkedProgram(bytes)));
 }
 let prepared = prepare(linked.clone(), Mode::Program, false)
  .map_err(|errs| errs.into_iter().map(|e| format!("{}: {}", e.code, e.message)).collect::<Vec<_>>().join("\n"))?;
 let functions = celc_mir::nested::lower(&prepared).map_err(|e| e.0)?;
 let bytes = celc_mir::exec_wire::encode_sync_functions(&functions, include_locations)?;
 Ok(Some(celc_project::bundle::PrelinkedImage::SyncMir(bytes)))
}

/// Evaluate an already-loaded `.cpl` / `.cps` (`CPL2` / `CPS2` / `CELX1`) package.
pub fn evaluate_loaded_package_with_runtime(
 pkg: celc_project::bundle::LoadedPackage,
 options: Options,
 mut runtime: Runtime,
) -> Result<Execution> {
 if runtime.async_snippet || runtime.actor.is_some() {
  return Err(vec![Diagnostic::new("profile", "E_UNSUPPORTED", "package execution accepts a parameterless main")]);
 }
 runtime.application = Some((pkg.meta.app, pkg.meta.vsn));
 let needs_managed_host = runtime.observer.is_some() || runtime.service.is_some() || runtime.node.is_some();
 if let Some(exec_img) = pkg.exec_image {
  match exec_img {
   celc_project::bundle::PrelinkedImage::SyncMir(raw_cexe) if !needs_managed_host => {
    let _sched_guard = celc_mir::atom::enter_scheduler_count(runtime.schedulers);
    celc_parser::value_limits::validate_all().map_err(|e| vec![Diagnostic::new("arguments", "E_LIMIT_CONFIG", e)])?;
    service_status::validate(&runtime)?;
    let functions = celc_mir::exec_wire::decode_sync_functions(&raw_cexe)
     .map_err(|e| vec![Diagnostic::new("package", "E_PACKAGE_EXEC", e)])?;
    return execute_lowered_functions(functions, "main", options, runtime.check_only);
   }
   celc_project::bundle::PrelinkedImage::LinkedProgram(raw_clnk) => {
    let ast = celc_parser::ccm_codec::decode_linked_program_blob(&raw_clnk)
     .map_err(|e| vec![Diagnostic::new("package", "E_PACKAGE_EXEC", e)])?;
    runtime.code_modules = pkg.meta.module_names.into();
    if !pkg.ccm_modules.is_empty() {
     runtime.package_ccm_modules = Some(std::sync::Arc::new(pkg.ccm_modules));
    }
    return dispatch(ast, Mode::Program, options, runtime);
   }
   celc_project::bundle::PrelinkedImage::SyncMir(_) => {}
  }
 }
 let ccm_arc = std::sync::Arc::new(pkg.ccm_modules);
 let (ast, names) = celc_project::load_ccm_memory_image(&ccm_arc, &pkg.meta.entry, false)
  .map_err(|error| vec![Diagnostic::new("link", "E_LINK", error.0)])?;
 runtime.package_ccm_modules = Some(ccm_arc);
 runtime.code_modules = names.into();
 dispatch(ast, Mode::Program, options, runtime)
}

/// Evaluate a self-contained single-file `.cpl` / `.cps` package directly in the VM.
pub fn evaluate_package_with_runtime(path:&std::path::Path,options:Options,runtime:Runtime)->Result<Execution>{
 let pkg=celc_project::bundle::load_package(path).map_err(|error|vec![Diagnostic::new("package","E_PACKAGE",error)])?;
 evaluate_loaded_package_with_runtime(pkg,options,runtime)
}
pub(crate) fn check_linked_program(mut ast:Program)->Result<()>{
 let has_main=ast.items.iter().any(|item|matches!(item,Item::Function(f) if f.name=="main"));
 let managed=ast.items.iter().any(|item|matches!(item,Item::Actor(_))||matches!(item,Item::Function(f) if f.is_async))
  ||celc_actor::local_actor::uses_operations(&ast,false);
 if managed{
  if !has_main{
   ast.items.push(Item::Function(celc_parser::Function{
    name:"main".into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:Vec::new(),
    is_async:false,public:false,message_id:None,params:Vec::new(),output:None,body:Vec::new(),
   }));
  }
  asynchronous::check_linked_project(ast)
 }else if has_main{
  prepare(ast,Mode::Program,false).and_then(|ast|execute_ast(&ast,"main",Options::default(),true)).map(|_|())
 }else if ast.items.is_empty(){
  Ok(())
 }else{
  prepare(ast,Mode::Program,false).and_then(|ast|{
   let functions=celc_mir::nested::lower(&ast).map_err(|error|vec![Diagnostic::new("lower","E_MIR",error.0)])?;
   cel_nested_vm::eval::Program::new(functions).map_err(|error|vec![Diagnostic::new("verify",error.code(),error.to_string())])?;
   Ok(())
  })
 }
}
pub(crate) fn check_linked_jit(ast:Program)->std::result::Result<(),String>{
 check_linked_program(ast).map_err(|errors|errors.into_iter().map(|e|match e.location{
  Some(loc)=>format!("{}:{}: {}: {}",loc.line,loc.column,e.code,e.message),
  None=>format!("{}: {}",e.code,e.message),
 }).collect::<Vec<_>>().join("\n"))
}
pub fn explain_jit_source(source:&str,file:&str,runtime:Runtime)->Result<Vec<cel_nested_vm::eval::JitExplanation>>{
 let ast=parse_checked_program(source,file)?;
 let (ast,_names)=runtime.code_path.directories(runtime.code_root.as_deref())
  .and_then(|paths|celc_project::link_code_image(ast,paths))
  .map_err(|error|vec![Diagnostic::new("link","E_LINK",error.0)])?;
 let managed=ast.items.iter().any(|item|matches!(item,Item::Actor(_))||matches!(item,Item::Function(f) if f.is_async))
  ||celc_actor::local_actor::uses_operations(&ast,false);
 if managed{
  asynchronous::check_linked_project(ast.clone())?;
  let mut report=Vec::new();
  for item in &ast.items{
   match item{
    Item::Function(f)=>{
     let tier=if f.is_async{"resumable"}else{"native"};
     let reason=if f.is_async{Some("async function uses managed resumable/actor scheduler".into())}else{None};
     report.push(cel_nested_vm::eval::JitExplanation{name:f.name.clone(),tier,reason});
    }
    Item::Actor(a)=>{
     for h in &a.handlers{
      report.push(cel_nested_vm::eval::JitExplanation{
       name:format!("{}::{}",a.name,h.name),
       tier:"resumable",
       reason:Some("actor handler uses managed resumable/actor scheduler".into()),
      });
     }
    }
   }
  }
  return Ok(report);
 }
 let ast=prepare(ast,Mode::Program,false)?;
 let functions=celc_mir::nested::lower(&ast).map_err(|error|vec![Diagnostic::new("lower","E_MIR",error.0)])?;
 let program=cel_nested_vm::eval::Program::new(functions).map_err(|error|vec![Diagnostic::new("verify",error.code(),error.to_string())])?;
 Ok(program.explain_jit())
}
fn dispatch(ast:Program,mode:Mode,options:Options,runtime:Runtime)->Result<Execution>{
 let entry=if mode==Mode::Snippet{SNIPPET_ENTRY}else{"main"};
 dispatch_entry(ast,mode,entry,options,runtime)
}
fn dispatch_entry(ast:Program,mode:Mode,entry:&str,options:Options,runtime:Runtime)->Result<Execution>{
 let _sched_guard=celc_mir::atom::enter_scheduler_count(runtime.schedulers);
 celc_parser::value_limits::validate_all().map_err(|e|vec![Diagnostic::new("arguments","E_LIMIT_CONFIG",e)])?;
 service_status::validate(&runtime)?;
 if let Some(node)=&runtime.node{node.validate().map_err(|e|vec![Diagnostic::new("arguments","E_NODE_CONFIG",e)])?;}
 let has_entry=ast.items.iter().any(|item|matches!(item,Item::Function(function) if function.name==entry));
 if runtime.check_only&&mode==Mode::Program&&runtime.actor.is_none()&&!has_entry&&ast.module.is_some(){
  check_linked_program(ast)?;
  return Ok(Execution{outcome:asynchronous::empty_outcome(),result_type:None,checked_only:true});
 }
 let is_async=ast.items.iter().any(|item|matches!(item,Item::Function(function) if function.name==entry&&function.is_async));
 let configured_runtime=runtime.io.is_some()||runtime.node.is_some();
 if is_async||runtime.observer.is_some()||runtime.actor.is_some()||runtime.service.is_some()||celc_actor::local_actor::uses_operations(&ast,configured_runtime){return asynchronous::execute(ast,mode,entry,options,runtime);}
 if runtime.node.is_some(){return Err(vec![Diagnostic::new("profile","E_UNSUPPORTED","node effects require a managed main or Actor entry")]);}
 let check_only=runtime.check_only;
 let ast=prepare(ast,mode,false)?;execute_ast(&ast,entry,options,check_only)
}
fn execute_ast(ast:&Program,entry:&str,options:Options,check_only:bool)->Result<Execution>{
 let functions=celc_mir::nested::lower(ast).map_err(|error|vec![
  Diagnostic::new("lower","E_MIR",error.0)])?;
 execute_lowered_functions(functions,entry,options,check_only)
}
fn execute_lowered_functions(functions:Vec<celc_mir::nested::Function>,entry:&str,options:Options,check_only:bool)->Result<Execution>{
 let entry_function=functions.iter().find(|function|function.name==entry)
  .ok_or_else(||vec![Diagnostic::new("entry","E_ENTRY","missing parameterless main function")])?;
 if !entry_function.signature.parameters.is_empty(){return Err(vec![Diagnostic::new("entry","E_ENTRY","main must be parameterless")]);}
 let result_type=entry_function.signature.result.clone();
 let program=cel_nested_vm::eval::Program::new(functions).map_err(|error|vec![
  Diagnostic::new("verify",error.code(),error.to_string())])?;
 let outcome=if check_only{
  program.prepare_all(entry).map_err(|error|vec![Diagnostic::new("jit",error.code(),error.to_string())])?;
  asynchronous::empty_outcome()
 }else{program.run(entry,&[],options)};
 Ok(Execution{outcome,result_type,checked_only:check_only})
}

/// Self-contained `cel emit-mir FILE.cer` handler (decouples `cel` binary from `celc-cli`).
pub fn emit_mir_cli(args: &[String]) -> std::result::Result<(), String> {
 let [command, input] = args else {
  return Err("Usage:
  cel emit-mir FILE.cer".into());
 };
 if command != "emit-mir" {
  return Err("Usage:
  cel emit-mir FILE.cer".into());
 }
 let path = std::path::Path::new(input);
 let source = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
 let external_macros = celc_project::load_standard_source_macros(&source)
  .map_err(|error| format!("module macro load: {}", error.0))?;
 let (parsed, _) = celc_parser::parse_module_file_with_macros(&source, path, &external_macros).map_err(|errors| {
  errors
   .iter()
   .map(|error| {
    let mut start = error.span.start.min(source.len());
    while !source.is_char_boundary(start) { start -= 1; }
    let prefix = &source[..start];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    format!("{}:{}:{}: parse error: {}", path.display(), line, col, error.message)
   })
   .collect::<Vec<_>>()
   .join("\n")
 })?;
 let linked = celc_project::link_standard_imports(parsed)
  .map_err(|error| format!("module import/link: {}", error.0))?;
 let checked = if linked.items.iter().all(|item| matches!(item, Item::Function(f) if !f.is_async)) {
  prepare_native_program(linked).map_err(|diags| {
   diags
    .into_iter()
    .map(|d| match d.location {
     Some(loc) => format!("{}:{}: {}: {}", loc.line, loc.column, d.code, d.message),
     None => format!("{}: {}", d.code, d.message),
    })
    .collect::<Vec<_>>()
    .join("\n")
  })?
 } else {
  let ast = celc_mir::monomorphize::specialize(&linked)
   .map_err(|e| format!("generic specialization: {}", e.0))?;
  let mut diags: Vec<String> = celc_hir::check(&ast)
   .into_iter()
   .map(|d| match d.format_location() {
    Some(loc) => format!("{loc}: {}: {}", d.code, d.message),
    None => format!("{}: {}", d.code, d.message),
   })
   .collect();
  diags.extend(celc_effects::check(&ast).into_iter().map(|d| format!("{}: {}", d.code, d.message)));
  diags.extend(celc_ownership::check(&ast).into_iter().map(|d| format!("{}: {}", d.code, d.message)));
  if !diags.is_empty() {
   return Err(diags.join("\n"));
  }
  ast
 };
 let scalar = Program {
  aliases: Vec::new(),
  traits: Vec::new(),
  impls: Vec::new(),
  types: checked.types.clone(),
  module: checked.module.clone(),
  imports: checked.imports.clone(),
  items: checked
   .items
   .iter()
   .filter(|item| matches!(item, Item::Function(f) if !f.is_async))
   .cloned()
   .collect(),
  spans: checked.spans.clone(),
 };
 if scalar.items.is_empty() {
  return Err("no synchronous functions".into());
 }
 let text: String = if celc_mir::needs_recursive_values(&scalar) {
  celc_mir::nested::lower(&scalar)
   .map_err(|e| e.0)?
   .iter()
   .map(|f| format!("{f:#?}\n"))
   .collect()
 } else if scalar.items.iter().any(|item| matches!(item, Item::Function(f) if f.output.as_ref().is_some_and(|t| matches!(t.name.as_str(), "Option" | "Result")) || f.params.iter().any(|p| matches!(p.ty.name.as_str(), "Option" | "Result")))) {
  celc_mir::tagged::lower(&scalar)
   .map_err(|e| e.0)?
   .iter()
   .map(|f| format!("{f:#?}\n"))
   .collect()
 } else {
  celc_mir::lower_functions(&scalar)
   .map_err(|e| e.message)?
   .iter()
   .map(|f| format!("{f:#?}\n"))
   .collect()
 };
 print!("{text}");
 Ok(())
}
