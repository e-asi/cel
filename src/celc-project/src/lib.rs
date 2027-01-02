//! Offline, closed-world multi-file .cer static-module linker.
//!
//! A bundled standard module resolves to embedded source. A user
//! module `game.math` maps to ROOT/game/math.cer. Imports form a DAG.
//! The linker rewrites every
//! cross-module function and nominal type to distinct LLVM-safe names,
//! respecting direct imports and AST visibility metadata, before HIR/MIR/LLVM.
//! Source declarations currently export by default; `pub` is compatibility syntax.
//!
//! Owned and inline values remain inside one synchronous LLVM image.
//! Dynamic projects also allow async main and known async std signatures.
//! Dynamic Actor projects link into one managed program and catalog. This does
//! not establish independently replaceable native CodeImage ABIs.
use std::borrow::Cow;
use std::collections::{BTreeMap,HashMap,HashSet};
#[cfg(test)]
use std::fs;
use std::path::{Path,PathBuf};
use celc_parser::{Actor,Program,Item,Function,ImplDecl,Statement,Expr,MatchArm,Pattern,Type,TypeAlias,TypeDecl,Parameter};
use celc_parser::list_patterns;
use celc_parser::type_aliases::{self,builtin_type};
pub const BUILD_TARGET: &str = env!("CEL_OBSERVER_TARGET");
pub const RUNTIME_VERSION:&str=env!("CARGO_PKG_VERSION");
pub mod bundle;
pub mod config;
pub mod deps;
pub mod registry;
mod discovery;
mod module_info;
pub mod code_path;
pub mod shell;

use list_patterns::MODULE as LIST_MODULE;
const LIST_TAIL_HELPER: &str = "read_pattern_tail";

// Source names follow the file stems. Keep the existing std.* linker keys so
// compiled symbols and retained nominal values keep their identities.
macro_rules! standard_modules {
    ($($name:literal $(=> $legacy:literal)?),* $(,)?) => {
        pub fn standard_module_names() -> &'static [&'static str] { &[$($name),*] }

        fn canonical_standard_name(name: &str) -> Option<&'static str> {
            match name {
                $($name | concat!("std.", $name) | concat!("std_", $name) $(| $legacy)? => Some(concat!("std.", $name)),)*
                "std.observer_assets" | "std_observer_assets" => Some(OBSERVER_ASSET_NAME),
                _ => None,
            }
        }

        pub(crate) fn standard_aliases(key: &str) -> &'static [&'static str] {
            match key {
                $(concat!("std.", $name) => &[$name, concat!("std.", $name), concat!("std_", $name) $(, $legacy)?],)*
                OBSERVER_ASSET_NAME => &[OBSERVER_ASSET_NAME, "std_observer_assets"],
                _ => &[],
            }
        }

        pub(crate) fn is_standard_module(key: &str) -> bool {
            standard_module_ccm2(key).is_some()
        }

        pub fn standard_module_ccm2(key: &str) -> Option<&'static [u8]> {
            match key {
                $(concat!("std.", $name) => Some(include_bytes!(concat!(env!("OUT_DIR"), "/std_ccm2/", $name, ".ccm"))),)*
                OBSERVER_ASSET_NAME => Some(include_bytes!(concat!(env!("OUT_DIR"), "/std_ccm2/observer_assets.ccm"))),
                _ => None,
            }
        }
    };
}

standard_modules! {
    "application", "atomic", "bag_table", "base64", "bigint", "binary", "cache_table",
    "calendar", "cel", "code", "compile", "config", "crypto", "csv", "debug", "decimal", "dets", "disk_log", "distributed", "dns", "erpc",
    "duplicate_bag_table", "ets", "exception", "file", "filelib", "filename", "fs", "fs_watch", "gb_trees", "gen_server", "gen_statem", "glock", "hex", "http",
    "http1", "http2", "http3", "http_client", "io", "io_lib", "json", "list", "lists", "logger", "maps", "math", "mutex",
    "node_message", "observer", "option", "ordered_set_table", "ordsets", "os", "persistent_term", "pg", "port", "process", "process_dict",
    "proplists", "queue", "rand", "re", "result", "sets", "stack", "string", "supervisor", "sys",
    "table", "tcp", "template", "term", "test", "time", "timer", "tls", "toml", "tree", "uri_string",
    "udp", "unicode", "utTc" => "std_ut_tc", "vec", "ws", "xml", "yaml", "zip", "zlib", "zset_table",
}

pub(crate) fn standard_module_decoded(key: &str) -> Option<&'static celc_parser::ccm_codec::DecodedCcm2> {
    static DECODED: std::sync::LazyLock<
        std::sync::Mutex<HashMap<&'static str, &'static celc_parser::ccm_codec::DecodedCcm2>>,
    > = std::sync::LazyLock::new(Default::default);
    let canonical = canonical_standard_name(key).filter(|&c| c == key)?;
    let mut cache = DECODED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&hit) = cache.get(canonical) {
        return Some(hit);
    }
    let raw = standard_module_ccm2(canonical)?;
    let decoded = celc_parser::ccm_codec::decode_ccm2(raw, Some(canonical))
        .expect("valid build-time precompiled std CCM2");
    let leaked: &'static celc_parser::ccm_codec::DecodedCcm2 = Box::leak(Box::new(decoded));
    cache.insert(canonical, leaked);
    Some(leaked)
}

pub(crate) fn standard_module_digest(key: &str) -> Option<u64> {
    let raw = standard_module_ccm2(key)?;
    (raw.len() >= 32).then(|| u64::from_le_bytes(raw[24..32].try_into().unwrap()))
}

/// Resolve the on-disk `.cer` source file for a bundled `std.*` module when
/// shipped alongside `cel(.exe)` under `lib/std/src/<name>.cer` (or in a dev workspace).
/// Used exclusively by `cel lsp` hover / Go-to-Definition and doc tools; runtime
/// execution loads precompiled `CCM2` directly without touching `.cer` files.
pub fn standard_module_source_path(key: &str) -> Option<PathBuf> {
    let canonical = canonical_standard_name(key)?;
    if canonical == OBSERVER_ASSET_NAME {
        return None;
    }
    let stem = canonical.strip_prefix("std.").unwrap_or(canonical);
    let rel_file = format!("{stem}.cer");
    if let Some(exe_dir) = code_path::exe_install_dir() {
        let pkg_cand = exe_dir.join("lib/std/src").join(&rel_file);
        if pkg_cand.is_file() {
            return pkg_cand.canonicalize().ok().or(Some(pkg_cand));
        }
        if !code_path::is_sealed_standalone_mode() {
            for anc in exe_dir.ancestors().take(7) {
                let cand = anc.join("stdlib/std").join(&rel_file);
                if cand.is_file() {
                    return cand.canonicalize().ok().or(Some(cand));
                }
            }
        }
    }
    if !code_path::is_sealed_standalone_mode() {
        if let Ok(cwd) = std::env::current_dir() {
            for anc in cwd.ancestors().take(6) {
                let cand = anc.join("stdlib/std").join(&rel_file);
                if cand.is_file() {
                    return cand.canonicalize().ok().or(Some(cand));
                }
            }
        }
    }
    None
}

pub fn standard_module_source(key: &str) -> Option<String> {
    let path = standard_module_source_path(key)?;
    std::fs::read_to_string(path).ok()
}

pub fn standard_module_exports(module: &str) -> Vec<String> {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<&'static str, Vec<String>>>> =
        std::sync::LazyLock::new(Default::default);
    let Some(module) = canonical_standard_name(module) else {
        return Vec::new();
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry(module)
        .or_insert_with(|| {
            standard_module_decoded(module)
                .map(|d| source_function_names(module, &d.program))
                .unwrap_or_default()
        })
        .clone()
}

fn source_function_names(module: &str, program: &Program) -> Vec<String> {
    let mut names = program.items.iter().filter_map(|item| match item {
        Item::Function(f) if public_function(module, f) && !reserved_linker(&f.name) =>
            Some(celc_parser::call_lowering::base_name(&f.name).to_owned()),
        _ => None,
    }).collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    names
}

pub const OBSERVER_ASSET_NAME:&str="std.observer_assets";
pub const OBSERVER_HTML:&str=include_str!("../assets/observer.html");
pub const OBSERVER_ASSET_SOURCE:&str=include_str!(concat!(env!("OUT_DIR"),"/observer_assets.cer"));
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error(pub String);
pub type Result<T>=std::result::Result<T,Error>;
fn fail<T>(reason:impl Into<String>)->Result<T>{Err(Error(reason.into()))}
const MAX_MODULE_NAME:usize=160;
fn valid_segment(segment:&str)->bool{
 let mut chars=segment.bytes();
 chars.next().is_some_and(|c|c.is_ascii_alphabetic()||c==b'_')&&
 chars.all(|c|c.is_ascii_alphanumeric()||c==b'_')
}
fn valid_module(module:&str)->bool{
 !module.is_empty()&&module.len()<=MAX_MODULE_NAME&&
 module.split('.').all(valid_segment)&&
 module.split('.').count()<=16
}
fn filename(root:&Path,module:&str)->Result<PathBuf>{
 if !valid_module(module){return fail("unsafe or invalid module name");}
 let mut path=root.to_path_buf();
 for segment in module.split('.'){path.push(segment);}
 path.set_extension("cer");
 Ok(path)
}
#[derive(Clone)]
struct Module{
 name:String,
 program:Program,
 artifact_info:Option<String>,
 module_info_attached:bool,
}
#[derive(Default)]
pub struct ParsedModuleCache{
 entries:HashMap<String,(Program,celc_parser::MacroDefinitions)>,
}

struct Loader<'a>{
 root:Option<PathBuf>,
 directories:Vec<PathBuf>,
 in_memory:Option<&'a BTreeMap<String,String>>,
 in_memory_ccm:Option<&'a BTreeMap<String,Vec<u8>>>,
 parse_cache:Option<&'a mut ParsedModuleCache>,
 visiting:HashSet<String>,
 loaded:HashSet<String>,
 modules:Vec<Module>,
 exported_macros:celc_parser::MacroDefinitions,
 needs_module_info:bool,
}
impl<'a> Loader<'a>{
 fn from_sources(sources:&'a BTreeMap<String,String>)->Self{
  Self{root:None,directories:code_path::sdk_cbin_directories(),in_memory:Some(sources),in_memory_ccm:None,parse_cache:None,visiting:HashSet::new(),loaded:HashSet::new(),modules:Vec::new(),exported_macros:Default::default(),needs_module_info:false}
 }
 fn from_sources_cached(sources:&'a BTreeMap<String,String>,cache:&'a mut ParsedModuleCache)->Self{
  Self{root:None,directories:code_path::sdk_cbin_directories(),in_memory:Some(sources),in_memory_ccm:None,parse_cache:Some(cache),visiting:HashSet::new(),loaded:HashSet::new(),modules:Vec::new(),exported_macros:Default::default(),needs_module_info:false}
 }
 fn from_ccm_modules(ccm:&'a BTreeMap<String,Vec<u8>>)->Self{
  Self{root:None,directories:code_path::CodePath::default().directories(None).unwrap_or_default(),in_memory:None,in_memory_ccm:Some(ccm),parse_cache:None,visiting:HashSet::new(),loaded:HashSet::new(),modules:Vec::new(),exported_macros:Default::default(),needs_module_info:false}
 }
 fn visit(&mut self,module:&str)->Result<()>{
  let module=self.resolve(module)?;
  if self.loaded.contains(module){return Ok(());}
  if self.visiting.contains(module){
   return fail(format!("cyclic .cer import detected at {module}"));
  }
  // 1. In-memory precompiled CCM2 package module (takes priority over std if shadowed locally)
  if let Some(raw) = self.in_memory_ccm.and_then(|m| m.get(module)) {
   let decoded = celc_parser::ccm_codec::decode_ccm2(raw, Some(module)).map_err(Error)?;
   self.exported_macros.import_exported(module, &decoded.sign.exported_macros);
   let info = (!decoded.sign.artifact_info_json.is_empty()).then_some(decoded.sign.artifact_info_json);
   return self.add_module(module, decoded.program, info.as_deref());
  }
  // 2. In-memory source module (if explicitly shadowing or regular)
  let has_in_mem_src = self.in_memory.is_some_and(|m| m.contains_key(module));
  // 3. Embedded precompiled core std/*.ccm (zero lexing, zero parsing!)
  if !has_in_mem_src {
   if let Some(decoded) = standard_module_decoded(module) {
    self.exported_macros.import_exported(module, &decoded.sign.exported_macros);
    return self.add_module(module, decoded.program.clone(), None);
   }
  }
  let mut target=filename(self.root.as_deref().unwrap_or_else(||Path::new("")),module)?;
  let source: Cow<'_, str> = if let Some(src) = self.in_memory.and_then(|m| m.get(module)) {
   target = PathBuf::from(format!("{module}.cer"));
   Cow::Borrowed(src.as_str())
  } else {
   if let Some(found)=code_path::which(&self.directories,module)? {target=found;}
   else if let Some(root)=&self.root {
    if let Some(found) = discovery::find_flat_module_file(root, module).map_err(Error)? {
     target = found;
    }
   } else {return fail(format!("module {module} is not in the bundled standard library or code path; use cel run-project for project imports"));}
   match code_path::read_loaded_module(&target,module,u64::MAX,&self.directories)? {
    code_path::LoadedDiskModule::Precompiled(decoded) => {
     self.exported_macros.import_exported(module, &decoded.sign.exported_macros);
     let info = (!decoded.sign.artifact_info_json.is_empty()).then_some(decoded.sign.artifact_info_json);
     return self.add_module(module, decoded.program, info.as_deref());
    }
    code_path::LoadedDiskModule::Source(source) => Cow::Owned(source),
   }
  };
  let is_std_mod = is_standard_module(module);
  self.visiting.insert(module.into());
  for macro_mod in discovery::scan_macro_module_refs(&source) {
   if macro_mod != module && (!is_std_mod || canonical_standard_name(&macro_mod).is_some()) && self.module_exists(&macro_mod)? {
    self.visit(&macro_mod)?;
   }
  }
  self.visiting.remove(module);
  let (parsed,module_macros)=if let Some(cached)=self.parse_cache.as_deref().and_then(|c|c.entries.get(module).cloned()){
   cached
  }else{
   let pair=celc_parser::parse_module_file_with_macros(&source,&target,&self.exported_macros).map_err(|errors|
    Error(errors.into_iter().map(|e|
     format!("{module}:{}..{}: {}",e.span.start,e.span.end,e.message)
    ).collect::<Vec<_>>().join("\n"))
   )?;
   if let Some(cache)=self.parse_cache.as_deref_mut(){
    cache.entries.insert(module.to_owned(),pair.clone());
   }
   pair
  };
  self.exported_macros.import_exported(module,&module_macros);
  if let Some(declared) = parsed.module.as_deref() {
   if declared != module && !(is_standard_module(module) && canonical_standard_name(declared)==Some(module)) {
    return fail(format!(
     "module declaration does not match path: expected {module}, found {:?}",
     parsed.module
    ));
   }
  }
  self.add_module(module,parsed,None)
 }
 fn resolve<'n>(&self, name: &'n str) -> Result<&'n str> {
  let in_pkg = self.in_memory.is_some_and(|sources|sources.contains_key(name))
   || self.in_memory_ccm.is_some_and(|ccm|ccm.contains_key(name));
  let key=code_path::resolve(name,&self.directories,in_pkg)?;
  if key!=name && code_path::source_name(key)==name {
   if let Some(root)=&self.root {
    if discovery::find_flat_module_file(root,name).map_err(Error)?.is_some(){return Ok(name);}
   }
  }
  Ok(key)
 }
 fn module_exists(&self, candidate: &str) -> Result<bool> {
  let candidate=self.resolve(candidate)?;
  if is_standard_module(candidate) { return Ok(true); }
  if self.in_memory.is_some_and(|m| m.contains_key(candidate)) { return Ok(true); }
  if self.in_memory_ccm.is_some_and(|m| m.contains_key(candidate)) { return Ok(true); }
  if !valid_module(candidate) { return Ok(false); }
  if code_path::which(&self.directories,candidate)?.is_some(){return Ok(true);}
  let Some(root) = self.root.as_ref() else { return Ok(false); };
  if !candidate.contains('.') {
   return Ok(discovery::find_flat_module_file(root, candidate).map_err(Error)?.is_some());
  }
  Ok(false)
 }
 fn attach_root_module_info(&mut self, root_module: &str) -> Result<()> {
  if self.needs_module_info {
   return self.finalize_module_info();
  }
  let term_already_used = self.loaded.contains("std.term");
  if !term_already_used && self.module_exists("std.term")? {
   self.visit("std.term")?;
   if root_module != "std.term" {
    if let Some(term_mod) = self.modules.iter_mut().find(|m| m.name == "std.term") {
     term_mod.program.items.clear();
    }
   }
  }
  let has_term = self.loaded.contains("std.term");
  if let Some(m) = self.modules.iter_mut().find(|m| m.name == root_module) {
   if valid_module(&m.name) && !m.module_info_attached {
    if has_term && m.name != "std.term" && !m.program.imports.iter().any(|i| i == "std.term") {
     m.program.imports.push("std.term".into());
    }
    module_info::attach(&m.name, &mut m.program, m.artifact_info.as_deref())?;
    m.module_info_attached = true;
   }
  }
  Ok(())
 }
 fn finalize_module_info(&mut self)->Result<()>{
  if !self.needs_module_info{return Ok(());}
  if !self.loaded.contains("std.term") && self.module_exists("std.term")? {
   self.visit("std.term")?;
  }
  let has_term=self.loaded.contains("std.term");
  for m in &mut self.modules{
   if valid_module(&m.name) && !m.module_info_attached {
    if has_term && m.name != "std.term" && !m.program.imports.iter().any(|i|i=="std.term") {
     m.program.imports.push("std.term".into());
    }
    module_info::attach(&m.name,&mut m.program,m.artifact_info.as_deref())?;
    m.module_info_attached=true;
   }
  }
  Ok(())
 }
 fn add_module(&mut self,module:&str,mut parsed:Program,artifact_info:Option<&str>)->Result<()>{
  let resolve = |name: &str| -> Result<String> {
   if is_standard_module(module) {
    if let Some(key)=canonical_standard_name(name){return Ok(key.into());}
   }
   Ok(self.resolve(name)?.into())
  };
  for imported in &mut parsed.imports{
   *imported=resolve(imported)?;
  }
  let mut seen=HashSet::new();
  parsed.imports.retain(|name|seen.insert(name.clone()));
  let is_std_mod = is_standard_module(module);
  for candidate in discovery::referenced_modules(&parsed) {
   let resolved=resolve(&candidate)?;
   if resolved != module && (!is_std_mod || is_standard_module(&resolved)) && !parsed.imports.contains(&resolved) && self.module_exists(&resolved)? {
    parsed.imports.push(resolved);
   }
  }
  import_statem_call_support(&mut parsed);
  self.visiting.insert(module.into());
  if !self.needs_module_info && module_info::references_module_info(&parsed) {
   self.needs_module_info = true;
  }
  if self.needs_module_info && valid_module(module) && module != "std.term" && !parsed.imports.iter().any(|m| m == "std.term") && self.module_exists("std.term")? {
   parsed.imports.push("std.term".into());
  }
  for dependency in &parsed.imports{
   if dependency==module{return fail("module cannot import itself");}
   self.visit(dependency)?;
  }
  if module != "std.cel" && discovery::references_auto_cel(&parsed) && self.module_exists("std.cel")? {
   self.visit("std.cel")?;
  }
  self.visiting.remove(module);
  let mut module_info_attached=false;
  if valid_module(module) {
   if self.needs_module_info {
    module_info::attach(module,&mut parsed,artifact_info)?;
    module_info_attached=true;
   } else {
    let _ = module_info::validate(module,&parsed,artifact_info)?;
   }
  }
  self.loaded.insert(module.into());
  self.modules.push(Module{
   name:module.into(),program:parsed,artifact_info:artifact_info.map(str::to_owned),module_info_attached
  });
  Ok(())
 }
}
#[derive(Clone)]
struct Export{symbol:String,public:bool,arity:usize,parameters:Vec<String>,defaults:Vec<bool>}
type Exports=HashMap<String,HashMap<String,Export>>;
#[derive(Clone)]
struct TypeExport{symbol:String,public:bool,variants:Option<HashSet<String>>,actor:bool,arity:usize,is_trait:bool}
type TypeExports=HashMap<String,HashMap<String,TypeExport>>;
fn reserved_linker(name:&str)->bool{name.starts_with("__cel_")}
fn builtin(name:&str)->bool{
 if matches!(name,"heap_new"|"heap_unbox"|"own_new"|"own_unbox"|"nif_call"|"std::debug::stacktrace"){return true;}
 if celc_async_mir::shared::operation(name){return true;}
 matches!(name,"fn_ref"|"select"|"make_ref"|"ref_eq"|"Some"|"None"|"Ok"|"Err"|"print"|"print_i64"|"print_u64"|"print_bool"|"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC|
  "clone"|"len"|"to_string"|"__cel_codec_to_json"|"__cel_codec_to_term"|"__cel_codec_uct_encode"|"__cel_codec_uct_decode"|"__cel_codec_uct_decode_default"|"__cel_codec_term_eq"|"__cel_codec_iolist_size"|"__cel_codec_iolist_to_binary"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
  "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
  "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
  "vec_new"|"vec_with_capacity"|"vec_from"|"vec_clone"|"vec_capacity"|
  "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
  "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|"vec_is_empty"|
  "map_new"|"map_put"|"map_get"|"map_at"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
  "binary_new"|"binary_push"|"binary_concat"|"binary_slice"|"binary_extend"|"binary_clear")
}
// Actor type operands are syntax, not ordinary variable arguments. Keep their
// positions explicit so a local value sharing a type name is never rewritten.
fn actor_operand(name:&str)->Option<usize>{Some(match name{
 "spawn"|"spawn_scoped"|"self"|"supervise"|"supervision"|"supervision_backoff"|"supervision_drain"|"stop_children"|"trap_exit"|"receive_exit"|"supervision_info"|
 "whereis"|"remote"|"remote_spawn"|"remote_group_members"|"receive_remote_exit"=>0,
 "stop"|"exit"|"monitor"|"down"|"demonitor"|"link"|"unlink"|"child"|"unsupervise"|
 "child_info"|"child_ready"|"child_status"|"set_child_shutdown"|"terminate_child"|"restart_child"|
 "register"|"unregister"|"controlling_process"|"remote_down"|"monitor_remote"|"demonitor_remote"|"link_remote"|
 "unlink_remote"|"remote_stop"|"remote_group_join"|"remote_group_leave"=>1,
 _=>return None,
})}
fn actor_operation(name:&str)->bool{
 actor_operand(name).is_some()||matches!(name,"spawn_link"|"spawn_monitor"|"try_request"|"wait_any"|"wait_any_or_shutdown"|"cancel_request"|"send"|"send_after"|"cancel_timer"|"call"|"request"|"receive"|"post"|"supervise_start"|
 "remote_request"|"remote_spawn_start"|"node_name"|"nodes"|"node_info"|"connect_node"|"disconnect_node"|"monitor_node"|"node_down"|"demonitor_node")
}
fn encoded_module(module:&str)->String{
 let mut encoded=String::new();
 for segment in module.split('.'){
  encoded.push_str(&segment.len().to_string());encoded.push('_');
  encoded.push_str(segment);encoded.push('_');
 }
 encoded
}
fn mangle(module:&str,function:&str,entry:&str)->Result<String>{
 if !valid_segment(function){return fail("module function needs ASCII LLVM-safe name");}
 if module==entry&&function=="main"{return Ok("main".into());}
 Ok(format!("__cel_mod_{}_{function}",encoded_module(module)))
}
fn mangle_type(module:&str,name:&str)->Result<String>{
 if !valid_segment(name){return fail("module type needs an ASCII identifier");}
 // The distinct type namespace length-prefixes the final component too.
 Ok(format!("__cel_type_{}{}_{name}",encoded_module(module),name.len()))
}
/// Resolve a qualified source-level Actor selector for a linked resident program.
/// Unqualified entries and generic selectors keep their existing spelling.
pub fn resident_actor_symbol(selector: &str, modules: &[String]) -> Result<String> {
 if selector.contains('<') { return Ok(selector.to_owned()); }
 if let Some((owner, name)) = selector.rsplit_once("::") {
  let owner=owner.replace("::", ".");
  if !valid_module(&owner) { return fail("invalid Actor module"); }
  let resolved = if modules.contains(&owner) { &owner } else { code_path::canonical(&owner) };
  return mangle_type(resolved, name);
 }
 Ok(selector.to_owned())
}
fn declaration_name(declaration:&TypeDecl)->(&str,bool){
 match declaration{
  TypeDecl::Struct(declaration)=>(&declaration.name,declaration.public),
  TypeDecl::Enum(declaration)=>(&declaration.name,declaration.public),
 }
}
#[derive(Clone)]
struct Resolver<'a>{module:&'a Module,functions:&'a Exports,types:&'a TypeExports,allow_async:bool,
 locals:HashSet<String>,
 parameters:Vec<String>,
 // Only the Shell's compiler-owned AST may carry an already-linked nominal
 // type from a retained binding. Ordinary source projects never enable this.
 trusted_types:Option<&'a HashMap<String,TypeExport>>,
 local_functions:Option<&'a HashMap<String,Export>>,
 local_types:Option<&'a HashMap<String,TypeExport>>,
}
impl Resolver<'_>{
 fn functions_of(&self,module:&str)->Option<&HashMap<String,Export>>{
  if module==self.module.name{if let Some(local)=self.local_functions{return Some(local);}}
  self.functions.get(module)
 }
 fn types_of(&self,module:&str)->Option<&HashMap<String,TypeExport>>{
  if module==self.module.name{if let Some(local)=self.local_types{return Some(local);}}
  self.types.get(module)
 }
 fn owner<'a>(&self, raw:&'a str)->&'a str{
  if raw==self.module.name||self.module.program.imports.iter().any(|name|name==raw){raw}
  else{code_path::canonical(raw)}
 }
 fn bounds(&self,values:&[Option<String>],params:&[String])->Result<Vec<Option<String>>>{values.iter().map(|v|v.as_ref().map(|v|{
  let mut parts=celc_parser::bounds::parse(v).map_err(Error)?;
  for part in &mut parts{if !matches!(part.name.as_str(),"Scalar"|"Integer"|"Bool"){let t=self.type_export(&part.name)?;if !t.is_trait{return fail("generic constraint must name a trait");}part.name=t.symbol.clone();}for eq in &mut part.equalities{eq.ty=self.ty(&eq.ty,params)?;}}
  Ok(celc_parser::bounds::format(&parts))
 }).transpose()).collect()}
 fn predicates(&self,values:&[celc_parser::WherePredicate],params:&[String])->Result<Vec<celc_parser::WherePredicate>>{
  values.iter().map(|p|Ok(celc_parser::WherePredicate{ty:self.ty(&p.ty,params)?,bound:self.bounds(&[Some(p.bound.clone())],params)?.pop().unwrap().unwrap()})).collect()
 }
 fn type_export(&self,name:&str)->Result<&TypeExport>{
  if let Some(found)=self.trusted_types.and_then(|types|types.get(name)){return Ok(found);}
  // Shell and standalone declarations can retain Unicode identifiers.
  // File-module names still follow the existing ASCII linker profile.
  if !reserved_linker(name){
   if let Some(found)=self.types_of(&self.module.name).and_then(|table|table.get(name)){return Ok(found);}
  }
  let parts=name.split("::").collect::<Vec<_>>();
  if parts.is_empty()||parts.iter().any(|part|!valid_segment(part)||reserved_linker(part)){
   return fail(format!("invalid or reserved type reference {name}"));
  }
  let short=*parts.last().expect("nonempty type reference");
  if parts.len()==1{
   if let Some(found)=self.types_of(&self.module.name).and_then(|table|table.get(short)){
    return Ok(found);
   }
   let mut matched=None;let mut private=None;
   for imported in &self.module.program.imports{
    if let Some(candidate)=self.types_of(imported).and_then(|table|table.get(short)){
     if !candidate.public{private=Some(imported);continue;}
     if matched.replace(candidate).is_some(){return fail(format!("ambiguous imported type: {short}"));}
    }
   }
   if let Some(found)=matched{return Ok(found);}
   if let Some(owner)=private{return fail(format!("private type {owner}::{short} is not importable"));}
   return fail(format!("unresolved type {short} in module {}",self.module.name));
  }
  let raw_owner=parts[..parts.len()-1].join(".");
  let owner=self.owner(&raw_owner).to_owned();
  let found=self.types_of(&owner).and_then(|table|table.get(short))
   .ok_or_else(||Error(format!("unknown qualified type {name}")))?;
  if owner!=self.module.name&&!found.public{return fail(format!("private type {name}"));}
  Ok(found)
 }
 fn ty(&self,ty:&Type,parameters:&[String])->Result<Type>{
  if ty.name.split_once("::").is_some_and(|(owner,item)|parameters.iter().any(|p|p==owner)&&valid_segment(item)){
   if !ty.arguments.is_empty(){return fail("associated types cannot have type arguments");}return Ok(ty.clone());
  }
  if parameters.contains(&ty.name)||ty.name==celc_parser::CODE_CHANGE_STATE{
   if !ty.arguments.is_empty(){return fail("generic type variable cannot have type arguments");}
   return Ok(ty.clone());
  }
  if builtin_type(&ty.name){
   let mut arguments=Vec::new();
   for (index,argument) in ty.arguments.iter().enumerate(){
    if ty.name=="Array"&&index==1{
     let length=argument.name.parse::<usize>().map_err(|_|Error("array length must be a decimal constant".into()))?;
     if !argument.arguments.is_empty()||length>isize::MAX as usize{return fail("invalid array length or unexpected type arguments");}
     arguments.push(Type{name:length.to_string(),arguments:Vec::new()});
    }else{arguments.push(self.ty(argument,parameters)?);}
   }
   return Ok(Type{name:ty.name.clone(),arguments});
  }
  let found=self.type_export(&ty.name)?;
  if found.is_trait{return fail("trait cannot be used as a stored value type");}
  if found.arity!=ty.arguments.len(){return fail(format!("type {} requires {} type arguments",ty.name,found.arity));}
  Ok(Type{name:found.symbol.clone(),arguments:ty.arguments.iter().map(|t|self.ty(t,parameters)).collect::<Result<_>>()?})
 }
 fn function(&self,name:&[String])->Result<String>{
  if name.len()==1&&(celc_parser::is_anonymous_name(&name[0])||celc_parser::is_default_helper_name(&name[0])||celc_parser::proc_syntax::is_gs_internal_fn(&name[0])){
    return self.functions_of(&self.module.name).and_then(|t|t.get(&name[0])).map(|e|e.symbol.clone())
     .ok_or_else(||Error("compiler helper is missing".into()));
   }
  let qualified=name.join("::");
  if qualified=="std::debug::stacktrace"||celc_parser::value_builtins::signature(&qualified).is_some(){return Ok(qualified);}
  if self.allow_async&&celc_async_mir::builtins::is_builtin(&qualified){return Ok(qualified);}
  if self.allow_async&&name.len()==1&&actor_operation(&qualified){return Ok(qualified);}
  if self.allow_async&&name.len()==1&&matches!(qualified.as_str(),"receive_call"|"call_error"){return Ok(qualified);}
  if self.allow_async&&name.len()==2&&name[0]=="__cel_infer_actor__"{return Ok(qualified);}
  if name.len()==1&&matches!(name[0].as_str(),"throw"|"raise"){return Ok(name[0].clone());}
  if name.len()==1&&!reserved_linker(&name[0]){
   if let Some(found)=self.functions_of(&self.module.name).and_then(|table|table.get(&name[0])){
    return Ok(found.symbol.clone());
   }
  }
  if name.len()==1&&builtin(&name[0]){return Ok(name[0].clone());}
  if name.is_empty()||name.iter().enumerate().any(|(index,part)|!valid_segment(part)||
   reserved_linker(part)&&(index+1!=name.len()||(
    celc_parser::constant_name(part).is_none()
    && !celc_parser::is_anonymous_name(part)
    && !celc_parser::is_default_helper_name(part)
    && !celc_parser::proc_syntax::is_gs_internal_fn(part)
   ))){
   return fail("empty, invalid or reserved function reference");
  }
  let function=name.last().expect("nonempty function reference");
  if name.len()==1{
   // Compiler builtins never participate in imported-name resolution.
   if builtin(function){return Ok(function.clone());}
   if let Some(found)=self.functions_of(&self.module.name).and_then(|table|table.get(function)){
    return Ok(found.symbol.clone());
   }
   let mut matched=None;let mut private=None;
   for imported in &self.module.program.imports{
    if let Some(candidate)=self.functions_of(imported).and_then(|table|table.get(function)){
     if !candidate.public{private=Some(imported);continue;}
     if matched.replace(candidate.symbol.clone()).is_some(){return fail(format!("ambiguous imported function: {function}"));}
    }
   }
   if let Some(symbol)=matched{return Ok(symbol);}
   if self.module.name != "std.cel" {
    if let Some(candidate)=self.functions_of("std.cel").and_then(|table|table.get(function)).filter(|c|c.public){
     return Ok(candidate.symbol.clone());
    }
   }
   if let Some(owner)=private{return fail(format!("private function {owner}.{function} is not importable"));}
   return fail(format!("unresolved function {function} in module {}",self.module.name));
  }
  let raw_owner=name[..name.len()-1].join(".");
  let owner=self.owner(&raw_owner).to_owned();
  let found=self.functions_of(&owner).and_then(|table|table.get(function))
   .ok_or_else(||Error(format!("unknown qualified function {owner}.{function}")))?;
  if owner!=self.module.name&&!found.public{return fail(format!("private function {owner}.{function}"));}
  Ok(found.symbol.clone())
 }
 /// Resolve calls using exact name/arity before a declaration-owned
 /// default adapter; preserve local visibility and imported ambiguity checks.
 fn function_call(&self,name:&[String],arguments:&[Expr])->Result<String>{
  let argc=arguments.len();
  let Some(short)=name.last()else{return self.function(name);};
  // System primitives must bypass std module wrappers, including wrappers
  // that invoke the same-named intrinsic. Otherwise the wrapper recurses.
  let qualified=name.join("::");
  if (name.len()==1&&matches!(short.as_str(),"throw"|"raise"))||qualified=="std::debug::stacktrace"||celc_parser::value_builtins::signature(&qualified).is_some()
   ||self.allow_async&&(celc_async_mir::builtins::is_builtin(&qualified)
    ||name.len()==1&&(actor_operation(short)||matches!(short.as_str(),"receive_call"|"call_error"))
    ||name.len()==2&&name[0]=="__cel_infer_actor__"){
   return self.function(name);
  }
  if reserved_linker(short)||short.contains("__cel_arity_")||short.contains(celc_parser::DEFAULT_ARITY_MARKER){
   return self.function(name);
  }
  let named=arguments.iter().any(|a|celc_parser::call_lowering::named_argument(a).is_some());
  let exact=format!("{short}__cel_arity_{argc}");
  let lookup=|owner:&str,external:bool|->Result<Option<&Export>>{
   let Some(table)=self.functions_of(owner)else{return Ok(None);};
   if !named{
    if let Some(e)=table.get(short).filter(|e|e.arity==argc).or_else(||table.get(&exact)){
     if external&&!e.public{return fail(format!("private function {owner}.{short}/{argc}"));}
     return Ok(Some(e));
    }
   }
   let mut best=None;let mut ambiguous=false;let mut best_exact=false;
   for (raw,e) in table{
    if celc_parser::call_lowering::base_name(raw)!=short||external&&!e.public{continue;}
    if celc_parser::call_lowering::bind_arguments(&e.parameters,&e.defaults,arguments).is_err(){continue;}
    let exact=e.arity==argc;
    if best.is_none()||exact&&!best_exact{best=Some(e);best_exact=exact;ambiguous=false;}
    else if exact==best_exact{ambiguous=true;}
   }
   if ambiguous{return fail(format!("ambiguous function overload: {owner}.{short}/{argc}"));}
   Ok(best)
  };
  if name.len()==1{
   if let Some(local)=lookup(&self.module.name,false)?{return Ok(local.symbol.clone());}
   if self.functions_of(&self.module.name).is_some_and(|table|table.contains_key(short)||table.keys().any(|n|celc_parser::call_lowering::base_name(n)==short)){
    return self.function(name);
   }
   if builtin(short)||actor_operation(short){return self.function(name);}
   let mut found=None;
   for owner in &self.module.program.imports{
    // Unqualified imports skip private declarations, as ordinary lookup does.
    if let Some(export)=lookup(owner,false)?.filter(|e|e.public){
     if found.replace(export.symbol.clone()).is_some(){return fail(format!("ambiguous imported function: {short}/{argc}"));}
    }
   }
   if let Some(symbol)=found{return Ok(symbol);}
   if self.module.name != "std.cel" {
    if let Some(export)=lookup("std.cel",false)?.filter(|e|e.public){
     return Ok(export.symbol.clone());
    }
   }
  }else{
   let raw=name[..name.len()-1].join(".");
   let owner=self.owner(&raw);
   if owner==self.module.name||self.module.program.imports.iter().any(|m|m==owner){
    if let Some(export)=lookup(owner,owner!=self.module.name)?{return Ok(export.symbol.clone());}
   }
  }

  self.function(name)
 }
 fn constructor(&self,name:&str)->Result<String>{
  let (owner,variant)=name.rsplit_once("::").ok_or_else(||Error("enum constructor must name its type".into()))?;
  if match owner {
   "ExitReason" => matches!(variant, "Normal" | "Shutdown" | "Kill" | "Killed" | "MailboxOverflow" | "Custom"),
   "Timeout" => matches!(variant, "Ms" | "Infinity"),
   "ActorExit" => matches!(variant, "Normal" | "Shutdown" | "Failed"),
   _ => false,
  } {
   return Ok(name.to_owned());
  }
  let found=self.type_export(owner)?;
  let variants=found.variants.as_ref().ok_or_else(||Error(format!("{owner} is not an enum or Actor")))?;
  if !found.is_trait&&!variants.contains(variant){return fail(format!("unknown enum variant or Actor Handler {name}"));}
  Ok(format!("{}::{variant}",found.symbol))
 }
 fn constructor_candidate(&self,name:&str)->bool{
  let Some((owner,_))=name.rsplit_once("::")else{return false;};
  if matches!(owner, "ExitReason" | "Timeout" | "ActorExit") { return true; }
  if self.trusted_types.is_some_and(|types|types.contains_key(owner)){return true;}
  if let Some((module,short))=owner.rsplit_once("::"){
   let dotted=module.replace("::",".");
   let canon=self.owner(&dotted);
   return self.types_of(canon).is_some_and(|table|table.contains_key(short));
  }
  self.types_of(&self.module.name).is_some_and(|table|table.contains_key(owner))||
   self.module.program.imports.iter().any(|imported|
    self.types_of(imported).is_some_and(|table|table.contains_key(owner)))
 }
}
fn segments(expr:&Expr)->Option<Vec<String>>{
 match expr{
  Expr::Variable(name)=>Some(name.split("::").map(str::to_owned).collect()),
  Expr::Field{base,name}=>{let mut parts=segments(base)?;parts.push(name.clone());Some(parts)},
  Expr::Group(inner)=>segments(inner),
  _=>None,
 }
}
fn qualified_callee(expr:&Expr)->bool{
 match expr{
  Expr::Group(inner)=>qualified_callee(inner),
  Expr::Variable(name)=>name.contains("::"),
  _=>false,
 }
}
fn rewrite_expr(expr:&Expr,resolver:&Resolver<'_>)->Result<Expr>{
 if let Expr::Typed{ty,expression}=expr{
  let mapped=resolver.ty(ty,&resolver.parameters)?;
  let expression=if matches!(expression.as_ref(),Expr::Variable(n)if n==&ty.name){Expr::Variable(mapped.name.clone())}else{rewrite_expr(expression,resolver)?};
  return Ok(Expr::Typed{ty:mapped,expression:Box::new(expression)});
 }
 if let Expr::Comprehension{output,qualifiers}=expr{
  use celc_parser::{Qualifier as Q,ComprehensionOutput as O};
  let mut scope=resolver.clone();let mut rewritten=Vec::new();
  for q in qualifiers{rewritten.push(match q{
   Q::Generate{name,iterable}=>{let iterable=rewrite_expr(iterable,&scope)?;scope.locals.insert(name.clone());Q::Generate{name:name.clone(),iterable}},
   Q::BinaryGenerate{name,iterable}=>{let iterable=rewrite_expr(iterable,&scope)?;scope.locals.insert(name.clone());Q::BinaryGenerate{name:name.clone(),iterable}},
   Q::MapGenerate{key,value,iterable}=>{let iterable=rewrite_expr(iterable,&scope)?;scope.locals.insert(key.clone());scope.locals.insert(value.clone());Q::MapGenerate{key:key.clone(),value:value.clone(),iterable}},
   Q::Filter(e)=>Q::Filter(rewrite_expr(e,&scope)?),
  });}
  let output=match output{O::List(e)=>O::List(Box::new(rewrite_expr(e,&scope)?)),O::Map{key,value}=>O::Map{key:Box::new(rewrite_expr(key,&scope)?),value:Box::new(rewrite_expr(value,&scope)?)},O::Binary(v)=>O::Binary(v.iter().map(|e|rewrite_expr(e,&scope)).collect::<Result<_>>()?)};
  return Ok(Expr::Comprehension{output,qualifiers:rewritten});
 }
 if let Some(rewritten)=celc_parser::comprehension::map_children(expr,&mut |child|rewrite_expr(child,resolver)){
  return rewritten;
 }
 Ok(match expr{
  Expr::Case{scrutinee,arms}=>Expr::Case{
   scrutinee:Box::new(rewrite_expr(scrutinee,resolver)?),
   arms:rewrite_arms(arms,resolver,&resolver.parameters)?,
  },
  Expr::Try(t)=>{
   let body=rewrite_body(&t.body,resolver,&resolver.parameters)?;
   let of_matcher=match &t.of_matcher{
    Some((scrut,e))=>{
     let mut p=resolver.parameters.clone();
     p.push(scrut.clone());
     let mut sub=resolver.clone();sub.parameters=p;
     Some((scrut.clone(),Box::new(rewrite_expr(e,&sub)?)))
    }
    None=>None,
   };
   let catch_matcher=match &t.catch_matcher{
    Some((scrut,has_tr,e))=>{
     let mut p=resolver.parameters.clone();
     p.push(scrut.clone());
     let mut sub=resolver.clone();sub.parameters=p;
     Some((scrut.clone(),*has_tr,Box::new(rewrite_expr(e,&sub)?)))
    }
    None=>None,
   };
   let after_body=rewrite_body(&t.after_body,resolver,&resolver.parameters)?;
   Expr::Try(Box::new(celc_parser::TryCatchExpr{body,of_matcher,catch_matcher,after_body}))
  },
  Expr::Array(values)=>Expr::Array(values.iter().map(|value|rewrite_expr(value,resolver)).collect::<Result<Vec<_>>>()?),
  Expr::Index{base,index}=>Expr::Index{
   base:Box::new(rewrite_expr(base,resolver)?),index:Box::new(rewrite_expr(index,resolver)?),
  },
  Expr::Slice{base,start,end}=>Expr::Slice{
   base:Box::new(rewrite_expr(base,resolver)?),
   start:start.as_deref().map(|value|rewrite_expr(value,resolver).map(Box::new)).transpose()?,
   end:end.as_deref().map(|value|rewrite_expr(value,resolver).map(Box::new)).transpose()?,
  },
  Expr::Call{callee,arguments}=>{
   let indirect=||Ok(Expr::Call{
    callee:Box::new(rewrite_expr(callee,resolver)?),
    arguments:arguments.iter().map(|value|rewrite_expr(value,resolver)).collect::<Result<_>>()?,
   });
   if let Expr::Variable(name)=callee.as_ref(){
    if (name=="__cel_format_values" && resolver.module.name=="std.io_lib") || celc_parser::proc_syntax::is_proc_intrinsic(name) || celc_parser::is_defer_marker_name(name)||celc_parser::call_lowering::is_named_marker(name)||matches!(name.as_str(),list_patterns::MATCH_EQUAL|list_patterns::MATCH_SHAPE|list_patterns::MATCH_UNWRAP|
      list_patterns::MATCH_SUBJECT|list_patterns::MATCH_INDEXED_ITEM|list_patterns::MATCH_INDEXED_TAIL|
      list_patterns::SCAN|list_patterns::SEQUENCE_INPUT|list_patterns::SEQUENCE_LEN|
      list_patterns::SEQUENCE_ITEM|list_patterns::SEQUENCE_TAIL|list_patterns::SEQUENCE_COVERAGE|
      list_patterns::VARIANT_PROBE|celc_parser::FIELD_INDEX_MARKER){
     return Ok(Expr::Call{callee:callee.clone(),arguments:arguments.iter()
      .map(|value|rewrite_expr(value,resolver)).collect::<Result<_>>()?});
    }
    let list_helper=match name.as_str(){
     list_patterns::CONSTRUCT=>Some(list_patterns::BUILD_HELPER),
     _=>None,
    };
    if let Some(name)=list_helper{
     let helper=resolver.functions.get(LIST_MODULE).and_then(|functions|functions.get(name))
      .ok_or_else(||Error("list construction and patterns require List<T> from std.list".into()))?;
     return Ok(Expr::Call{callee:Box::new(Expr::Variable(helper.symbol.clone())),
      arguments:arguments.iter().map(|value|rewrite_expr(value,resolver)).collect::<Result<Vec<_>>>()?});
    }
   }
   if matches!(callee.as_ref(),Expr::Typed{..}){return indirect();}
   let callee_path=segments(callee);
   if callee_path.as_ref().is_some_and(|path|path.len()==1&&path[0]=="fn_ref"){
    let Some((target,captures))=arguments.split_first()else{return fail("fn_ref expects a named function and optional captures");};
    let path=if let Some((mod_name, member, _, _))=celc_parser::call_lowering::named_argument(target) {
     let mut tail=segments(member).ok_or_else(||Error("fn_ref expects a named function".into()))?;
     let mut full=vec![mod_name.to_owned()];
     full.append(&mut tail);
     full
    } else {
     segments(target).ok_or_else(||Error("fn_ref expects a named function".into()))?
    };
    let mut arguments=vec![Expr::Variable(resolver.function(&path)?)];arguments.extend(captures.iter().map(|e|rewrite_expr(e,resolver)).collect::<Result<Vec<_>>>()?);
    return Ok(Expr::Call{callee:callee.clone(),arguments});
   }
   let Some(name)=callee_path.filter(|path|qualified_callee(callee)||!resolver.locals.contains(&path[0])) else{
    return indirect();
   };
   let mut name=name;
   if name.len()==2 && name[1]=="select" && resolver.owner(&name[0])=="std.ets" {name[1]="select_rows".into();}
   let is_actor_msg = |msg: &Expr| -> bool {
    fn inner(e: &Expr, resolver: &Resolver<'_>) -> bool {
     let target = match e {
      Expr::Group(g) | Expr::Typed { expression: g, .. } => return inner(g, resolver),
      Expr::Call { callee, .. } => callee.as_ref(),
      other => other,
     };
     let Some(parts) = segments(target) else { return false; };
     if parts.len() < 2 { return false; }
     let owner = parts[..parts.len() - 1].join("::");
     resolver.type_export(&owner).is_ok_and(|t| t.actor)
    }
    inner(msg, resolver)
   };
   if name.len() == 2 && resolver.owner(&name[0]) == "std.gen_server" && arguments.len() == 2 {
    if name[1] == "reply" && !resolver.module.program.items.iter().any(|it| matches!(it, celc_parser::Item::Function(f) if f.name == "__cel_gs_loop")) {
     let target = resolver.function(&[name[0].clone(), "legacy_reply".into()])?;
     return Ok(Expr::Call {
      callee: Box::new(Expr::Variable(target)),
      arguments: vec![rewrite_expr(&arguments[0], resolver)?, rewrite_expr(&arguments[1], resolver)?],
     });
    }
    if name[1] == "receive_response" {
     let pending = rewrite_expr(&arguments[0], resolver)?;
     let timeout = rewrite_expr(&arguments[1], resolver)?;
     let finish = resolver.function(&[name[0].clone(),"unwrap_call_result".into()])?;
     return Ok(Expr::Call { callee: Box::new(Expr::Variable(finish)), arguments: vec![celc_parser::linked_response(pending,timeout)] });
    }
    if name[1] == "cast" && !is_actor_msg(&arguments[1]) {
     return Ok(Expr::Call {
      callee: Box::new(Expr::Variable(celc_parser::proc_syntax::PROC_GS_CAST.into())),
      arguments: vec![rewrite_expr(&arguments[0], resolver)?, rewrite_expr(&arguments[1], resolver)?],
     });
    }
    let action = match name[1].as_str() { "cast" => Some("send"), "send_request" => Some("request"), _ => None };
    if let Some(action) = action {
     return rewrite_expr(&Expr::Call { callee: Box::new(Expr::Variable(action.into())), arguments: arguments.clone() }, resolver);
    }
   }
   if name.len()==2 && resolver.owner(&name[0])=="std.gen_statem" && name[1]=="cast" && arguments.len()==2 {
    return rewrite_expr(&Expr::Call { callee: Box::new(Expr::Variable("send".into())), arguments: arguments.clone() },resolver);
   }
   if name.len()==2 && name[1]=="call" && matches!(resolver.owner(&name[0]),"std.gen_server"|"std.gen_statem") {
    if resolver.owner(&name[0]) == "std.gen_server" && matches!(arguments.len(), 2 | 3) && !is_actor_msg(&arguments[1]) {
     let srv = rewrite_expr(&arguments[0], resolver)?;
     let req = rewrite_expr(&arguments[1], resolver)?;
     let t_expr = if arguments.len() == 3 {
      Expr::Call {
       callee: Box::new(Expr::Variable(celc_parser::proc_syntax::PROC_TIMEOUT_MS.into())),
       arguments: vec![rewrite_expr(&arguments[2], resolver)?],
      }
     } else {
      Expr::UnsignedInteger(5000)
     };
     return Ok(Expr::Call {
      callee: Box::new(Expr::Variable(celc_parser::proc_syntax::PROC_GS_CALL.into())),
      arguments: vec![srv, req, t_expr],
     });
    }
    let request = celc_parser::expand_gen_server_call(arguments.clone()).map_err(|e| Error(e.into()))?;
    return rewrite_expr(&request, resolver);
   }
   if name.len()==2 && resolver.owner(&name[0])=="std.supervisor"
       && matches!(name[1].as_str(),"configure"|"start_child"|"start"|"stop"|"info") {
    let expanded = celc_parser::expand_supervisor_call(&name[0],&name[1],arguments.clone()).map_err(|e| Error(e.into()))?;
    return rewrite_expr(&expanded, resolver);
   }
   if name.len()>=2 && matches!(name.last().map(String::as_str),Some("from_json"|"from_term")){
    let type_ref=name[..name.len()-1].join("::");
    if let Ok(export)=resolver.type_export(&type_ref){
     let target=format!("{}::{}",export.symbol,name.last().unwrap());
     return Ok(Expr::Call{
      callee:Box::new(Expr::Variable(target)),
      arguments:arguments.iter().map(|e|rewrite_expr(e,resolver)).collect::<Result<Vec<_>>>()?,
     });
    }
   }
   let qualified=name.join("::");
   // The no-argument overload supplies a typed empty vector.
   let format_call = name.len() == 2 && (
    name[1] == "format" && matches!(resolver.owner(&name[0]), "std.io" | "std.io_lib")
    || resolver.owner(&name[0]) == "std.logger" && matches!(name[1].as_str(), "debug" | "info" | "notice" | "warning" | "error")
   );
   let arguments = if format_call
     && matches!(arguments.as_slice(), [_, Expr::Array(items)] if items.is_empty()) {
     &arguments[..1]
   } else { arguments.as_slice() };
   let function=resolver.function_call(&name,arguments);
   let symbol=match function{
    Ok(symbol)=>symbol,
    Err(_) if qualified_callee(callee)&&resolver.constructor_candidate(&qualified)=>resolver.constructor(&qualified)?,
    Err(_) if !qualified_callee(callee)&&name.len()>2&&
     resolver.constructor_candidate(&name[..name.len()-1].join("::"))=>return indirect(),
    Err(error)=>return Err(error),
   };
   Expr::Call{callee:Box::new(Expr::Variable(symbol)),
    arguments:arguments.iter().enumerate().map(|(index,value)|{
     // Format argument literals may contain heterogeneous values. Preserve the
     // individual types in a tuple before homogeneous array inference.
     if index + 1 == arguments.len() && arguments.len() >= 2 && name.len() == 2 && (
       (name[1] == "format" && matches!(resolver.owner(&name[0]), "std.io" | "std.io_lib"))
       || (arguments.len() == 2 && resolver.owner(&name[0]) == "std.logger"
           && matches!(name[1].as_str(),"debug" | "info" | "notice" | "warning" | "error"))
      ) {
      if let Expr::Array(items) = value {
       // A zero-length slice carries a concrete element type on every backend.
       if items.is_empty() {
        return Ok(Expr::Slice { base: Box::new(Expr::Array(vec![Expr::Integer(0)])),
         start: None, end: Some(Box::new(Expr::Integer(0))) });
       }
       let fields = items.iter().enumerate().map(|(i, item)|
        Ok((celc_parser::tuple_field(items.len(), i), rewrite_expr(item, resolver)?))).collect::<Result<_>>()?;
       return Ok(Expr::Record { name: celc_parser::TUPLE_TYPE.into(), fields });
      }
     }
     if resolver.allow_async&&name.len()==1&&actor_operand(&qualified)==Some(index){
      let c1m_value_call = match (qualified.as_str(), arguments.len()) {
       ("trap_exit" | "whereis", 1) | ("exit" | "register", 2) => true,
       ("demonitor", 2) => !matches!(value, Expr::Variable(v) if !resolver.locals.contains(v) && resolver.type_export(v).is_ok()),
       ("spawn", 1) => match value {
        Expr::Typed { .. } => false,
        Expr::Variable(v) => resolver.locals.contains(v)
         || celc_parser::is_anonymous_name(v)
         || resolver.functions_of(&resolver.module.name).is_some_and(|t| t.contains_key(v))
         || (resolver.type_export(v).is_err() && resolver.function(std::slice::from_ref(v)).is_ok()),
        _ => true,
       },
       _ => false,
      };
      if !c1m_value_call {
       if let Expr::Typed{ty,..}=value{if !resolver.type_export(&ty.name)?.actor{return fail("Actor operand requires an Actor type");}return rewrite_expr(value,resolver);}
       let Expr::Variable(actor)=value else{return fail(format!("Actor operand for {qualified} must be a type name"));};
       let found=resolver.type_export(actor)?;
       if !found.actor{return fail(format!("{actor} is not an Actor"));}
       return Ok(Expr::Variable(found.symbol.clone()));
      }
     }
     rewrite_expr(value,resolver)
    }).collect::<Result<Vec<_>>>()?}
  }
  Expr::Binary{operator,left,right}=>Expr::Binary{
   operator:operator.clone(),left:Box::new(rewrite_expr(left,resolver)?),right:Box::new(rewrite_expr(right,resolver)?),
  },
  Expr::Unary{operator,operand}=>Expr::Unary{operator:operator.clone(),operand:Box::new(rewrite_expr(operand,resolver)?)},
  Expr::Group(inner)=>Expr::Group(Box::new(rewrite_expr(inner,resolver)?)),
  Expr::Field{base,name}=>{
   if let Some(mut path)=segments(base){
    let owner=path.join(".");
    let constant=format!("{}{name}",celc_parser::CONSTANT_PREFIX);
    if !resolver.locals.contains(&path[0])&&resolver.functions_of(resolver.owner(&owner)).is_some_and(|exports|exports.contains_key(&constant)){
     path.push(constant);
     return Ok(Expr::Call{callee:Box::new(Expr::Variable(resolver.function(&path)?)),arguments:vec![]});
    }
   }
   Expr::Field{base:Box::new(rewrite_expr(base,resolver)?),name:name.clone()}
  },
  Expr::Record{name,fields}=>{
   if matches!(name.as_str(),celc_parser::TUPLE_TYPE|celc_parser::CODE_CHANGE_STATE|"ProcessInfo"){
    return Ok(Expr::Record{name:name.clone(),fields:fields.iter().map(|(name,value)|
     Ok((name.clone(),rewrite_expr(value,resolver)?))).collect::<Result<Vec<_>>>()?});
   }
   let found=resolver.type_export(name)?;
   if found.variants.is_some(){return fail("record literal requires a struct type");}
   Expr::Record{name:found.symbol.clone(),fields:fields.iter().map(|(name,value)|
    Ok((name.clone(),rewrite_expr(value,resolver)?))).collect::<Result<Vec<_>>>()?}
  }
  Expr::Variable(name) if name.contains("::")=>Expr::Variable(resolver.constructor(name)?),
  other=>other.clone(),
 })
}
fn rewrite_body(body:&[Statement],resolver:&Resolver<'_>,parameters:&[String])->Result<Vec<Statement>>{
 let mut scope=resolver.clone();
 body.iter().map(|statement|{let resolver=&scope;let result=match statement{
  Statement::Let{name,ty,value}=>Statement::Let{
   name:name.clone(),ty:ty.as_ref().map(|ty|resolver.ty(ty,parameters)).transpose()?,value:rewrite_expr(value,resolver)?,
  },
  Statement::Return(value)=>Statement::Return(value.as_ref().map(|value|rewrite_expr(value,resolver)).transpose()?),
  Statement::Expr(value)=>Statement::Expr(rewrite_expr(value,resolver)?),
  Statement::Block(body)=>Statement::Block(rewrite_body(body,resolver,parameters)?),
  Statement::If{condition,then_body,else_body}=>Statement::If{
   condition:rewrite_expr(condition,resolver)?,then_body:rewrite_body(then_body,resolver,parameters)?,
   else_body:rewrite_body(else_body,resolver,parameters)?,
  },
  Statement::While{condition,body}=>Statement::While{
   condition:rewrite_expr(condition,resolver)?,body:rewrite_body(body,resolver,parameters)?,
  },
  Statement::For{name,iterable,body}=>Statement::For{
   name:name.clone(),iterable:rewrite_expr(iterable,resolver)?,
   body:{let mut scope=resolver.clone();scope.locals.insert(name.clone());rewrite_body(body,&scope,parameters)?},
  },
  Statement::Break=>Statement::Break,Statement::Continue=>Statement::Continue,
  Statement::Match{scrutinee,arms}=>Statement::Match{
   scrutinee:rewrite_expr(scrutinee,resolver)?,arms:rewrite_arms(arms,resolver,parameters)?,
  },
 };if let Statement::Let{name,..}=statement{scope.locals.insert(name.clone());}Ok(result)}).collect()
}
fn rewrite_arms(arms:&[MatchArm],resolver:&Resolver<'_>,parameters:&[String])->Result<Vec<MatchArm>>{
 arms.iter().map(|arm|Ok(MatchArm{
    pattern:match &arm.pattern{
     Pattern::Variant{name,binding} if name.contains("::") && !name.starts_with("ActorExit::") && !name.starts_with("ExitReason::") && !name.starts_with("Timeout::")=>Pattern::Variant{
      name:resolver.constructor(name)?,binding:binding.clone(),
     },
     other=>other.clone(),
    },
    body:{let mut scope=resolver.clone();if let Pattern::Variant{binding:Some(name),..}=&arm.pattern{scope.locals.insert(name.clone());}rewrite_body(&arm.body,&scope,parameters)?},
 })).collect()
}
fn rewrite_function_body(function:&Function,resolver:&Resolver<'_>)->Result<Vec<Statement>>{
 let mut scope=resolver.clone();scope.locals.extend(function.params.iter().map(|p|p.name.clone()));scope.locals.insert("state".into());
 scope.parameters.extend(function.type_params.iter().cloned());
 rewrite_body(&function.body,&scope,&scope.parameters)
}
fn rewrite_declaration(declaration:&TypeDecl,resolver:&Resolver<'_>)->Result<TypeDecl>{
 let (name,_)=declaration_name(declaration);let symbol=resolver.type_export(name)?.symbol.clone();
 Ok(match declaration{
  TypeDecl::Struct(declaration)=>{
   let mut emitted=declaration.clone();emitted.name=symbol;emitted.type_bounds=resolver.bounds(&declaration.type_bounds,&declaration.type_params)?;emitted.where_clause=resolver.predicates(&declaration.where_clause,&declaration.type_params)?;
   emitted.fields=declaration.fields.iter().map(|field|Ok(Parameter{
    name:field.name.clone(),ty:resolver.ty(&field.ty,&declaration.type_params)?,
   })).collect::<Result<Vec<_>>>()?;
   TypeDecl::Struct(emitted)
  }
  TypeDecl::Enum(declaration)=>{
   let mut emitted=declaration.clone();emitted.name=symbol;emitted.type_bounds=resolver.bounds(&declaration.type_bounds,&declaration.type_params)?;emitted.where_clause=resolver.predicates(&declaration.where_clause,&declaration.type_params)?;
   for variant in &mut emitted.variants{
    variant.payload=variant.payload.as_ref().map(|ty|resolver.ty(ty,&declaration.type_params)).transpose()?;
   }
   TypeDecl::Enum(emitted)
  }
 })
}
fn rewrite_alias(alias:&TypeAlias,resolver:&Resolver<'_>)->Result<TypeAlias>{
 Ok(TypeAlias{
  name:resolver.type_export(&alias.name)?.symbol.clone(),
  target:resolver.ty(&alias.target,&alias.type_params)?,
  ..alias.clone()
 })
}
fn check_public_interfaces(types:&[TypeDecl],items:&[Item])->Result<()>{
 check_public_interfaces_with_context(types,types,items)
}
fn check_public_interfaces_with_context(all_types:&[TypeDecl],checked_types:&[TypeDecl],items:&[Item])->Result<()>{
 check_public_interfaces_with_refs(all_types.iter(),checked_types,items)
}
fn check_public_interfaces_with_refs<'a>(all_types:impl Iterator<Item=&'a TypeDecl>,checked_types:&[TypeDecl],items:&[Item])->Result<()>{
 let definitions=all_types.map(|declaration|(declaration_name(declaration).0,declaration))
  .collect::<HashMap<_,_>>();
 fn check_type(ty:&Type,parameters:&[String],definitions:&HashMap<&str,&TypeDecl>,seen:&mut HashSet<String>)->Result<()>{
  // Nominal reference chains can be much deeper than a single parsed
  // type expression. Walk iteratively before the layout pass bounds them.
  let mut pending=vec![ty];
  while let Some(ty)=pending.pop(){
   if parameters.contains(&ty.name){continue;}
   if let Some(declaration)=definitions.get(ty.name.as_str()){
    if !declaration_name(declaration).1{return fail(format!("public interface leaks private type {}",ty.name));}
    if seen.insert(ty.name.clone()){
     match declaration{
      TypeDecl::Struct(declaration)=>pending.extend(declaration.fields.iter().map(|field|&field.ty)),
      TypeDecl::Enum(declaration)=>pending.extend(declaration.variants.iter().filter_map(|variant|variant.payload.as_ref())),
     }
    }
   }
   pending.extend(&ty.arguments);
  }
  Ok(())
 }
 let mut seen=HashSet::new();
 for declaration in checked_types{
  let (name,public)=declaration_name(declaration);
  if public{check_type(&Type{name:name.into(),arguments:Vec::new()},&[],&definitions,&mut seen)?;}
 }
 for item in items{
  if let Item::Actor(actor)=item{
   for ty in actor.params.iter().map(|p|&p.ty).chain(actor.state.iter().map(|s|&s.ty))
    .chain(actor.handlers.iter().flat_map(|h|h.params.iter().map(|p|&p.ty).chain(h.output.iter()))){
    check_type(ty,&[],&definitions,&mut seen)?;
   }
   continue;
  }
  let Item::Function(function)=item else{unreachable!()};
  if !function.public{continue;}
  for parameter in &function.params{check_type(&parameter.ty,&function.type_params,&definitions,&mut seen)?;}
  if let Some(output)=&function.output{check_type(output,&function.type_params,&definitions,&mut seen)?;}
 }
 Ok(())
}
/// Link a closed-world synchronous project into one LLVM image. Type
/// identities remain nominal; scalar generic templates keep their variables
/// for the subsequent monomorphization pass. No dynamic CodeImage ABI is used.
pub fn load(root:&Path,entry:&str)->Result<Program>{load_profile(root,entry,true)}
/// The Typed MIR runner can return any supported concrete value from main.
/// Source path, module DAG, symbol and type identity checks match native load.
pub fn load_dynamic(root:&Path,entry:&str)->Result<Program>{load_profile(root,entry,false)}
fn resolve_standard_imports(program:&mut Program, directories:&[PathBuf], bundled:bool)->Result<()> {
 let resolve = |name:&str| -> Result<String> {
  if bundled {return Ok(code_path::canonical(name).into());}
  Ok(code_path::resolve(name,directories,false)?.into())
 };
 for name in &mut program.imports {
  *name=resolve(name)?;
 }
 let mut seen=HashSet::new();
 program.imports.retain(|name|seen.insert(name.clone()));
 let owner=program.module.as_deref();
 for candidate in discovery::referenced_modules(program) {
  if canonical_standard_name(&candidate).is_some() {
   let name=resolve(&candidate)?;
   if owner!=Some(candidate.as_str()) && owner!=Some(name.as_str()) && !program.imports.contains(&name) {
    program.imports.push(name);
   }
  }
 }
 import_statem_call_support(program);
 Ok(())
}
// gen_statem calls expand to the same typed reply helpers as gen_server calls.
// Record the dependency only when the standard module actually won resolution.
fn import_statem_call_support(program: &mut Program) {
 if program.imports.iter().any(|name| name == "std.gen_statem")
     && !program.imports.iter().any(|name| name == "std.gen_server") {
  program.imports.push("std.gen_server".into());
 }
}
/// Preload exported macros from any modules referenced via `?mod::MACRO` in `source`
/// using the given code-path directories (zero work when `source` contains no `?mod::`).
pub fn load_source_macros(
 source:&str,
 directories:Vec<PathBuf>,
)->Result<celc_parser::MacroDefinitions>{
 let refs=discovery::scan_macro_module_refs(source);
 if refs.is_empty(){
  return Ok(celc_parser::MacroDefinitions::default());
 }
 let mut loader=Loader{
  root:None,
  directories,
  in_memory:None,
  in_memory_ccm:None,
  parse_cache:None,
  visiting:HashSet::new(),
  loaded:HashSet::new(),
  modules:Vec::new(),
  exported_macros:celc_parser::MacroDefinitions::default(),
  needs_module_info:false,
 };
 for macro_mod in refs{
  if valid_module(&macro_mod)&&loader.module_exists(&macro_mod)?{
   loader.visit(&macro_mod)?;
  }
 }
 Ok(loader.exported_macros)
}
/// Preload exported macros referenced via `?mod::MACRO` in `source` against the bundled SDK/stdlib.
pub fn load_standard_source_macros(source:&str)->Result<celc_parser::MacroDefinitions>{
 load_source_macros(source,code_path::sdk_cbin_directories())
}
/// Link a parsed standalone program against the bundled standard library.
/// Keep the entry's own names so selectors, diagnostics and nominal types
/// still refer to the declarations in the input file.
pub fn link_standard_imports(program:Program)->Result<Program>{link_code_imports(program,code_path::sdk_cbin_directories())}
pub fn link_code_imports(program:Program,directories:Vec<PathBuf>)->Result<Program>{link_code_image(program,directories).map(|(p,_)|p)}
pub fn link_code_image(program:Program,directories:Vec<PathBuf>)->Result<(Program,Vec<String>)>{
 link_source_image_with_ccm(program,directories,None,"<source>")
}
pub fn link_code_image_with_ccm(
 program:Program,
 directories:Vec<PathBuf>,
 in_memory_ccm:Option<&BTreeMap<String,Vec<u8>>>,
)->Result<(Program,Vec<String>)>{
 link_source_image_with_ccm(program,directories,in_memory_ccm,"<source>")
}
const SNIPPET_MODULE:&str="<snippet>";
pub const EVAL_SNIPPET_ENTRY:&str="__cel_eval_entry";
pub fn link_standard_snippet(program:Program)->Result<(Program,Vec<String>)>{
 link_source_image_with_ccm(program,code_path::sdk_cbin_directories(),None,SNIPPET_MODULE)
}
fn link_source_image_with_ccm(
 mut program:Program,
 directories:Vec<PathBuf>,
 in_memory_ccm:Option<&BTreeMap<String,Vec<u8>>>,
 anonymous:&str,
)->Result<(Program,Vec<String>)>{
 resolve_standard_imports(&mut program,&directories,false)?;
 if !directories.is_empty()||in_memory_ccm.is_some() {
  for name in discovery::referenced_modules(&program){
   if valid_module(&name)&&program.module.as_deref()!=Some(&name)&&!program.imports.contains(&name)&&(in_memory_ccm.is_some_and(|m|m.contains_key(&name))||code_path::which(&directories,&name)?.is_some()){
    program.imports.push(name);
   }
  }
 }
 if program.imports.is_empty()&&anonymous==SNIPPET_MODULE{return Ok((program,Vec::new()));}
 if program.imports.is_empty(){
  if let Some(module)=program.module.as_deref(){
   let info=module_info::describe(module,&program)?;
   let is_std_term=module=="std.term";
   module_info::install(&mut program,&info,is_std_term);
  }
  type_aliases::expand(&mut program,&mut celc_parser::ReplySelectors::new()).map_err(Error)?;
  let names=program.module.iter().cloned().collect();return Ok((program,names));
 }
 let module=program.module.clone();
 if module.as_deref().is_some_and(is_standard_module){
  return fail("standalone module name shadows a bundled standard module");
 }
 let entry=module.as_deref().unwrap_or(anonymous);
 let mut loader=Loader{root:None,directories,in_memory:None,in_memory_ccm,parse_cache:None,visiting:HashSet::new(),loaded:HashSet::new(),modules:Vec::new(),exported_macros:celc_parser::MacroDefinitions::default(),needs_module_info:false};
 loader.add_module(entry,program,None)?;
 loader.finalize_module_info()?;
 let linked=link_modules(&loader.modules,entry,false,Some(entry))?;
 Ok((linked,loader.modules.into_iter().filter(|m|m.name!=anonymous).map(|m|m.name).collect()))
}
#[allow(clippy::large_enum_variant)]
pub(crate) enum MemoryCheckLoad{
 Cached(String),
 Ready{program:Program,fingerprint:String},
}

pub(crate) fn load_memory_for_check(
 modules:&BTreeMap<String,String>,
 cache:&mut ParsedModuleCache,
 root:&str,
 is_entry:bool,
 prev_fp:Option<&str>,
 compute_fp:impl FnOnce(&[String])->String,
)->Result<MemoryCheckLoad>{
 if is_entry && !valid_module(root){return fail("invalid root module");}
 let mut loader=Loader::from_sources_cached(modules,cache);
 loader.visit(root)?;
 if loader.needs_module_info && !loader.loaded.contains("std.term") && loader.module_exists("std.term")? {
  loader.visit("std.term")?;
 }
 let loaded_names:Vec<String>=loader.modules.iter().map(|m|m.name.clone()).collect();
 let fp=compute_fp(&loaded_names);
 if prev_fp==Some(fp.as_str()){
  return Ok(MemoryCheckLoad::Cached(fp));
 }
 loader.finalize_module_info()?;
 if is_entry{
  let root_module=loader.modules.iter().rev().find(|m|m.name==root).ok_or_else(||Error("empty module project".into()))?;
  let entry_main=root_module.program.items.iter().find_map(|item|
   match item{Item::Function(function) if function.name=="main"=>Some(function),_=>None}
  ).ok_or_else(||Error(format!("entry module {root} does not define fn main")))?;
  if !entry_main.type_params.is_empty()||!entry_main.params.is_empty(){
   return fail("project main must be parameterless and non-generic; native main must be synchronous");
  }
  let linked=link_modules(&loader.modules,root,false,None)?;
  return Ok(MemoryCheckLoad::Ready{program:linked,fingerprint:fp});
 }
 let linked=link_modules(&loader.modules,root,false,Some(root))?;
 Ok(MemoryCheckLoad::Ready{program:linked,fingerprint:fp})
}

pub(crate) fn load_memory_library_cached(modules:&BTreeMap<String,String>,root:&str,cache:&mut ParsedModuleCache)->Result<(Program,Vec<String>)>{
 let mut loader=Loader::from_sources_cached(modules,cache);
 loader.visit(root)?;
 loader.finalize_module_info()?;
 let linked=link_modules(&loader.modules,root,false,Some(root))?;
 Ok((linked,loader.modules.into_iter().map(|m|m.name).collect()))
}
pub fn load_memory_image_cached(modules:&BTreeMap<String,String>,entry:&str,native_entry:bool,cache:&mut ParsedModuleCache)->Result<(Program,Vec<String>)>{
 if !valid_module(entry){return fail("invalid root module");}
 let mut loader=Loader::from_sources_cached(modules,cache);
 loader.visit(entry)?;
 loader.finalize_module_info()?;
 let root_module=loader.modules.iter().rev().find(|m|m.name==entry).ok_or_else(||Error("empty module project".into()))?;
 let entry_main=root_module.program.items.iter().find_map(|item|
  match item{Item::Function(function) if function.name=="main"=>Some(function),_=>None}
 ).ok_or_else(||Error(format!("entry module {entry} does not define fn main")))?;
 if entry_main.is_async&&native_entry||!entry_main.type_params.is_empty()||!entry_main.params.is_empty(){
  return fail("project main must be parameterless and non-generic; native main must be synchronous");
 }
 let linked=link_modules(&loader.modules,entry,native_entry,None)?;
 if native_entry{
  celc_parser::native_entry::validate_main_return(&linked)
   .map_err(|error|Error(format!("{}: {}",error.code,error.message)))?;
 }
 Ok((linked,loader.modules.into_iter().map(|m|m.name).collect()))
}
pub fn load_in_memory_dynamic(modules:&BTreeMap<String,String>,entry:&str)->Result<Program>{
 load_in_memory_profile(modules,entry,false)
}
pub fn load_in_memory_native(modules:&BTreeMap<String,String>,entry:&str)->Result<Program>{
 load_in_memory_profile(modules,entry,true)
}
fn load_in_memory_profile(modules:&BTreeMap<String,String>,entry:&str,native_entry:bool)->Result<Program>{load_memory_image(modules,entry,native_entry).map(|(p,_)|p)}
pub fn load_memory_image(modules:&BTreeMap<String,String>,entry:&str,native_entry:bool)->Result<(Program,Vec<String>)>{
 if !valid_module(entry){return fail("invalid root module");}
 let mut loader=Loader::from_sources(modules);
 loader.visit(entry)?;
 loader.finalize_module_info()?;
 let root_module=loader.modules.iter().rev().find(|m|m.name==entry).ok_or_else(||Error("empty module project".into()))?;
 let entry_main=root_module.program.items.iter().find_map(|item|
  match item{Item::Function(function) if function.name=="main"=>Some(function),_=>None}
 ).ok_or_else(||Error(format!("entry module {entry} does not define fn main")))?;
 if entry_main.is_async&&native_entry||!entry_main.type_params.is_empty()||!entry_main.params.is_empty(){
  return fail("project main must be parameterless and non-generic; native main must be synchronous");
 }
 let linked=link_modules(&loader.modules,entry,native_entry,None)?;
 if native_entry{
  celc_parser::native_entry::validate_main_return(&linked)
   .map_err(|error|Error(format!("{}: {}",error.code,error.message)))?;
 }
 Ok((linked,loader.modules.into_iter().map(|m|m.name).collect()))
}
pub fn load_ccm_memory_image(modules:&BTreeMap<String,Vec<u8>>,entry:&str,native_entry:bool)->Result<(Program,Vec<String>)>{
 if !valid_module(entry){return fail("invalid root module");}
 let mut loader=Loader::from_ccm_modules(modules);
 loader.visit(entry)?;
 loader.finalize_module_info()?;
 let root_module=loader.modules.iter().rev().find(|m|m.name==entry).ok_or_else(||Error("empty module project".into()))?;
 let entry_main=root_module.program.items.iter().find_map(|item|
  match item{Item::Function(function) if function.name=="main"=>Some(function),_=>None}
 ).ok_or_else(||Error(format!("entry module {entry} does not define fn main")))?;
 if entry_main.is_async&&native_entry||!entry_main.type_params.is_empty()||!entry_main.params.is_empty(){
  return fail("project main must be parameterless and non-generic; native main must be synchronous");
 }
 let linked=link_modules(&loader.modules,entry,native_entry,None)?;
 if native_entry{
  celc_parser::native_entry::validate_main_return(&linked)
   .map_err(|error|Error(format!("{}: {}",error.code,error.message)))?;
 }
 Ok((linked,loader.modules.into_iter().map(|m|m.name).collect()))
}
fn load_profile(root:&Path,entry:&str,native_entry:bool)->Result<Program>{load_on_path(root,entry,native_entry,&Default::default())}
pub fn load_on_path(root:&Path,entry:&str,native_entry:bool,path:&code_path::CodePath)->Result<Program>{load_path_image(root,entry,native_entry,path).map(|(p,_)|p)}
pub fn load_path_image(root:&Path,entry:&str,native_entry:bool,path:&code_path::CodePath)->Result<(Program,Vec<String>)>{
 if !valid_module(entry){return fail("invalid root module");}
 let root=root.canonicalize().map_err(|error|Error(format!("cannot canonicalize project root: {error}")))?;
 if !root.is_dir(){return fail("project root must be a directory");}
 let mut loader=Loader{directories:path.directories(Some(&root))?,root:Some(root),in_memory:None,in_memory_ccm:None,parse_cache:None,visiting:HashSet::new(),loaded:HashSet::new(),modules:Vec::new(),exported_macros:celc_parser::MacroDefinitions::default(),needs_module_info:false};
 loader.visit(entry)?;
 loader.finalize_module_info()?;
 let root_module=loader.modules.iter().rev().find(|m|m.name==entry).ok_or_else(||Error("empty module project".into()))?;
 let entry_main=root_module.program.items.iter().find_map(|item|
  match item{Item::Function(function) if function.name=="main"=>Some(function),_=>None}
 ).ok_or_else(||Error(format!("entry module {entry} does not define fn main")))?;
 if entry_main.is_async&&native_entry||!entry_main.type_params.is_empty()||!entry_main.params.is_empty(){
  return fail("project main must be parameterless and non-generic; native main must be synchronous");
 }
 let linked=link_modules(&loader.modules,entry,native_entry,None)?;
 if native_entry{
  celc_parser::native_entry::validate_main_return(&linked)
   .map_err(|error|Error(format!("{}: {}",error.code,error.message)))?;
 }
 Ok((linked,loader.modules.into_iter().map(|m|m.name).collect()))
}
fn link_modules(modules:&[Module],entry:&str,native_entry:bool,unmangled:Option<&str>)->Result<Program>{
 let (functions,types)=exports_for(modules,entry,native_entry,unmangled)?;
 let (mut program,impl_modules)=rewrite_modules(modules,&functions,&types,!native_entry)?;
 celc_parser::ast_budget::validate_program(&program).map_err(|e|Error(e.message))?;
 program.module=modules.last().and_then(|entry|entry.program.module.clone());
 type_aliases::expand(&mut program,&mut celc_parser::ReplySelectors::new()).map_err(Error)?;
 check_inherent_impls(program.impls.iter().zip(impl_modules),&types)?;
 check_public_interfaces(&program.types,&program.items)?;
 if modules.iter().any(|m|m.name=="std.gen_server") {
  celc_parser::resolve_linked_responses(&mut program).map_err(|e| Error(e.into_iter().map(|e|e.message).collect::<Vec<_>>().join(", ")))?;
 }
 let keep_reflection = unmangled == Some(entry);
 let roots = functions.get(entry).into_iter().flatten()
  .filter(|(name, _)| keep_reflection || !module_info::is_generated(name))
  .map(|(_, export)| export.symbol.clone()).collect();
 prune_unreachable_imported(&mut program, roots, &functions);
 Ok(program)
}
/// Function-level tree-shaking: drop unreachable functions belonging to imported
/// modules before typechecking, monomorphization, MIR lowering, and LLVM IR.
/// Entry-module functions, Actors, impl/trait methods, and compiler list helpers
/// are always preserved as roots.
fn collect_expr_refs(expr:&Expr,out:&mut HashSet<String>){
 match expr{
  Expr::Variable(name)=>{out.insert(name.clone());}
  Expr::Call{callee,arguments}=>{collect_expr_refs(callee,out);for a in arguments{collect_expr_refs(a,out);}}
  Expr::Unary{operand,..}=>collect_expr_refs(operand,out),
  Expr::Binary{left,right,..}=>{collect_expr_refs(left,out);collect_expr_refs(right,out);}
  Expr::Field{base,..}=>collect_expr_refs(base,out),
  Expr::Record{fields,..}=>{for (_,v) in fields{collect_expr_refs(v,out);}}
  Expr::Array(vals)=>for v in vals{collect_expr_refs(v,out);},
  Expr::Group(v)|Expr::Typed{expression:v,..}=>collect_expr_refs(v,out),
  Expr::Index{base,index}=>{collect_expr_refs(base,out);collect_expr_refs(index,out);}
  Expr::Slice{base,start,end}=>{
   collect_expr_refs(base,out);
   if let Some(s)=start{collect_expr_refs(s,out);}
   if let Some(e)=end{collect_expr_refs(e,out);}
  }
  Expr::Case{scrutinee,arms}=>{
   collect_expr_refs(scrutinee,out);
   for arm in arms{collect_stmts_refs(&arm.body,out);}
  }
  Expr::Try(t)=>{
   collect_stmts_refs(&t.body,out);
   if let Some((_,e))=&t.of_matcher{collect_expr_refs(e,out);}
   if let Some((_,_,e))=&t.catch_matcher{collect_expr_refs(e,out);}
   collect_stmts_refs(&t.after_body,out);
  }
  Expr::MapLiteral(entries)=>for (k,v) in entries{collect_expr_refs(k,out);collect_expr_refs(v,out);},
  Expr::BinaryLiteral(elems)=>for e in elems{collect_expr_refs(e,out);},
  Expr::Comprehension{output,qualifiers,..}=>{
   match output{
    celc_parser::ComprehensionOutput::List(e)=>collect_expr_refs(e,out),
    celc_parser::ComprehensionOutput::Map{key,value}=>{collect_expr_refs(key,out);collect_expr_refs(value,out);}
    celc_parser::ComprehensionOutput::Binary(elems)=>for e in elems{collect_expr_refs(e,out);},
   }
   for q in qualifiers{
    match q{
     celc_parser::Qualifier::Generate{iterable,..}|celc_parser::Qualifier::MapGenerate{iterable,..}|celc_parser::Qualifier::BinaryGenerate{iterable,..}=>collect_expr_refs(iterable,out),
     celc_parser::Qualifier::Filter(e)=>collect_expr_refs(e,out),
    }
   }
  }
  _=>{}
 }
}
fn collect_stmts_refs(stmts:&[Statement],out:&mut HashSet<String>){
 for stmt in stmts{
  match stmt{
   Statement::Let{value,..}=>collect_expr_refs(value,out),
   Statement::Return(Some(v))|Statement::Expr(v)=>collect_expr_refs(v,out),
   Statement::Block(inner)=>collect_stmts_refs(inner,out),
   Statement::If{condition,then_body,else_body}=>{
    collect_expr_refs(condition,out);collect_stmts_refs(then_body,out);collect_stmts_refs(else_body,out);
   }
   Statement::While{condition,body}=>{collect_expr_refs(condition,out);collect_stmts_refs(body,out);}
   Statement::For{iterable,body,..}=>{collect_expr_refs(iterable,out);collect_stmts_refs(body,out);}
   Statement::Match{scrutinee,arms}=>{
    collect_expr_refs(scrutinee,out);
    for arm in arms{collect_stmts_refs(&arm.body,out);}
   }
   _=>{}
  }
 }
}
fn prune_unreachable_imported(program:&mut Program,mut reachable:HashSet<String>,functions:&Exports){
 fn collect_expr(expr:&Expr,out:&mut HashSet<String>){collect_expr_refs(expr,out);}
 fn collect_stmts(stmts:&[Statement],out:&mut HashSet<String>){
  for stmt in stmts{
   match stmt{
    Statement::Let{value,..}=>collect_expr(value,out),
    Statement::Return(Some(v))|Statement::Expr(v)=>collect_expr(v,out),
    Statement::Block(inner)=>collect_stmts(inner,out),
    Statement::If{condition,then_body,else_body}=>{
     collect_expr(condition,out);collect_stmts(then_body,out);collect_stmts(else_body,out);
    }
    Statement::While{condition,body}=>{collect_expr(condition,out);collect_stmts(body,out);}
    Statement::For{iterable,body,..}=>{collect_expr(iterable,out);collect_stmts(body,out);}
    Statement::Match{scrutinee,arms}=>{
     collect_expr(scrutinee,out);
     for arm in arms{collect_stmts(&arm.body,out);}
    }
    _=>{}
   }
  }
 }
 let mut by_name:HashMap<String,usize>=HashMap::new();
 for (idx,item) in program.items.iter().enumerate(){
  if let Item::Function(f)=item{by_name.insert(f.name.clone(),idx);}
 }
 let mut queue:Vec<String>=reachable.iter().cloned().collect();
 // 2. Keep compiler list-pattern helpers if std.list was linked.
 if let Some(list_fns)=functions.get(LIST_MODULE){
  for helper in [LIST_TAIL_HELPER,"scan_pattern_prefix","skip_pattern_prefix","build_literal_link","pattern_is_cons","pattern_head","pattern_tail"]{
   if let Some(exp)=list_fns.get(helper){
    if reachable.insert(exp.symbol.clone()){queue.push(exp.symbol.clone());}
   }
  }
 }
 // 3. Seed everything referenced from Actors, impl methods, and trait defaults.
 let mut extra_refs=HashSet::new();
 for item in &program.items{
  if let Item::Actor(actor)=item{
   for field in &actor.state{collect_expr(&field.initial,&mut extra_refs);}
   for h in &actor.handlers{collect_stmts(&h.body,&mut extra_refs);}
   for u in &actor.upgrades{collect_stmts(&u.body,&mut extra_refs);}
  }
 }
 for imp in &program.impls{
  for m in &imp.methods{collect_stmts(&m.body,&mut extra_refs);}
 }
 for tr in &program.traits{
  for m in &tr.methods{collect_stmts(&m.function.body,&mut extra_refs);}
 }
 for name in extra_refs{
  if by_name.contains_key(&name)&&reachable.insert(name.clone()){queue.push(name);}
 }
 // 4. BFS transitive closure.
 while let Some(name)=queue.pop(){
  let Some(&idx)=by_name.get(&name) else{continue;};
  let Item::Function(f)=&program.items[idx] else{continue;};
  let mut refs=HashSet::new();
  collect_stmts(&f.body,&mut refs);
  for r in refs{
   if by_name.contains_key(&r)&&reachable.insert(r.clone()){queue.push(r);}
  }
 }
 program.items.retain(|item|match item{
  Item::Actor(_)=>true,
  Item::Function(f)=>reachable.contains(&f.name)||celc_parser::proc_syntax::is_gs_reply_meta(&f.name),
 });
}
fn public_function(module:&str,function:&Function)->bool {
 function.public && !celc_parser::is_default_helper_name(&function.name) &&
 !(module==LIST_MODULE && matches!(function.name.as_str(),
    LIST_TAIL_HELPER|list_patterns::SCAN_HELPER|list_patterns::SKIP_HELPER|list_patterns::BUILD_HELPER))
}
fn exports_for(modules:&[Module],entry:&str,native_entry:bool,unmangled:Option<&str>)->Result<(Exports,TypeExports)>{
 let mut functions=Exports::new();let mut types=TypeExports::new();let mut symbols=HashSet::new();
 exports_for_into(modules,entry,native_entry,unmangled,&mut functions,&mut types,&mut symbols)?;
 Ok((functions,types))
}
fn exports_for_into(modules:&[Module],entry:&str,native_entry:bool,unmangled:Option<&str>,functions:&mut Exports,types:&mut TypeExports,symbols:&mut HashSet<String>)->Result<()>{
 for module in modules{
  let preserve_names=unmangled==Some(module.name.as_str());
  let type_symbol=|name:&str|if preserve_names{Ok(name.to_owned())}else{mangle_type(&module.name,name)};
  let declared_functions:HashSet<&str>=module.program.items.iter().filter_map(|i|match i{Item::Function(f)=>Some(f.name.as_str()),_=>None}).collect();
  let mut function_table=HashMap::new();let mut type_table=HashMap::new();let mut local_names=HashSet::new();
  for declaration in &module.program.types{
   let (name,public)=declaration_name(declaration);
   if reserved_linker(name)||builtin(name)||builtin_type(name){return fail("module type uses a reserved compiler name");}
   if !local_names.insert(name.to_owned()){return fail(format!("duplicate type or function {name} in {}",module.name));}
   let symbol=type_symbol(name)?;
   if !symbols.insert(symbol.clone()){return fail("two module declarations map to the same linker symbol");}
   let variants=match declaration{
    TypeDecl::Struct(_)=>None,
    TypeDecl::Enum(declaration)=>Some(declaration.variants.iter().map(|variant|variant.name.clone()).collect()),
   };
   let arity=match declaration{TypeDecl::Struct(s)=>s.type_params.len(),TypeDecl::Enum(e)=>e.type_params.len()};
   type_table.insert(name.to_owned(),TypeExport{symbol,public,variants,actor:false,arity,is_trait:false});
  }
  for alias in &module.program.aliases{
   let name=&alias.name;
   if reserved_linker(name)||builtin(name)||builtin_type(name)||!local_names.insert(name.clone()){
    return fail(format!("duplicate or reserved type alias {name}"));
   }
   let symbol=type_symbol(name)?;
   if !symbols.insert(symbol.clone()){return fail("type alias linker symbol collision");}
   type_table.insert(name.clone(),TypeExport{symbol,public:alias.public,variants:None,actor:false,
    arity:alias.type_params.len(),is_trait:false});
  }
  for t in &module.program.traits{
   if reserved_linker(&t.name)||builtin_type(&t.name)||!local_names.insert(t.name.clone()){return fail("duplicate or reserved trait export");}
   let symbol=type_symbol(&t.name)?;if !symbols.insert(symbol.clone()){return fail("trait linker symbol collision");}
   type_table.insert(t.name.clone(),TypeExport{symbol,public:true,variants:Some(t.methods.iter().map(|m|m.function.name.clone()).collect()),actor:false,arity:0,is_trait:true});
  }
  for item in &module.program.items{
   if let Item::Actor(actor)=item{
    if native_entry{return fail("static native project does not support Actor declarations; use run-project for managed Actor services");}
    if reserved_linker(&actor.name)||builtin(&actor.name)||builtin_type(&actor.name)||actor_operation(&actor.name){return fail("Actor uses a reserved compiler name");}
    if !local_names.insert(actor.name.clone()){return fail(format!("duplicate type, Actor or function {} in {}",actor.name,module.name));}
    let symbol=type_symbol(&actor.name)?;
    if !symbols.insert(symbol.clone()){return fail("Actor linker symbol collision");}
    type_table.insert(actor.name.clone(),TypeExport{symbol,public:true,
     variants:Some(actor.handlers.iter().map(|handler|handler.name.clone()).collect()),actor:true,is_trait:false,arity:actor.type_params.len()});
    continue;
   }
   let Item::Function(function)=item else{unreachable!()};
   if function.is_async&&native_entry{return fail("static native project does not support async function ABI");}
   let qualified=format!("{}::{}",module.name.replace('.',"::"),function.name);
   // Bundled wrappers use a mangled symbol even when their dotted alias
   // matches the name of the intrinsic they call.
   let intrinsic = celc_async_mir::builtins::is_builtin(&qualified)||celc_parser::value_builtins::signature(&qualified).is_some();
   if !is_standard_module(&module.name) && intrinsic {
    return fail("module declaration shadows a standard-library function");
   }
   if reserved_linker(&function.name)&&!(module.name==SNIPPET_MODULE&&function.name==EVAL_SNIPPET_ENTRY)&&!celc_parser::is_anonymous_name(&function.name)&&!celc_parser::is_default_helper_name(&function.name)&&!celc_parser::proc_syntax::is_gs_internal_fn(&function.name)&&celc_parser::constant_name(&function.name).is_none()||
     function.type_params.iter().any(|name|reserved_linker(name)&&!celc_parser::is_inferred_lambda_type(name)){
    return fail("module function or generic parameter uses reserved linker prefix");
   }
   let rpc_call = (module.name=="std.erpc" && function.name=="call") || module.name=="std.process" || module.name=="std.exception" || (module.name=="std.gen_server" && function.name=="stop") || (module.name=="std.timer" && matches!(function.name.as_str(),"send_after"|"cancel")) || (matches!(module.name.as_str(),"std.tcp"|"std.http3"|"std.udp") && function.name=="controlling_process");
   if (builtin(&function.name)||!native_entry&&actor_operation(&function.name)) && !intrinsic && !rpc_call {
    return fail("module function uses a reserved compiler builtin name");
   }
   if !local_names.insert(function.name.clone()){
    return fail(format!("duplicate type or function {} in {}",function.name,module.name));
   }
   let symbol=if let Some((owner,index))=celc_parser::record_lowering::field_helper_parts(&function.name){
    celc_parser::record_lowering::field_helper_name(&type_symbol(owner)?,index)
   }else if preserve_names{function.name.clone()}else{mangle(&module.name,&function.name,entry)?};
   if !symbols.insert(symbol.clone()){return fail("two module declarations map to the same linker symbol");}
   let public=public_function(&module.name,function);
   let defaults=(0..function.params.len()).map(|i|declared_functions.contains(celc_parser::call_lowering::default_helper_name(&function.name,i).as_str())).collect();
   function_table.insert(function.name.clone(),Export{symbol,public,arity:function.params.len(),parameters:function.params.iter().map(|p|p.name.clone()).collect(),defaults});
  }
  functions.insert(module.name.clone(),function_table);types.insert(module.name.clone(),type_table);
 }
 Ok(())
}
fn rewrite_traits(module:&Module,resolver:&Resolver<'_>)->Result<(Vec<celc_parser::TraitDecl>,Vec<celc_parser::ImplDecl>)>{
 let mut traits=Vec::new();let mut impls=Vec::new();
  for t in &module.program.traits{let mut t=t.clone();t.name=resolver.type_export(&t.name)?.symbol.clone();t.supertraits=resolver.bounds(std::slice::from_ref(&t.supertraits),&["Self".into()])?.pop().unwrap();t.where_clause=resolver.predicates(&t.where_clause,&["Self".into()])?;for a in &mut t.associated_types{a.bound=resolver.bounds(std::slice::from_ref(&a.bound),&["Self".into()])?.pop().unwrap();}let mut scope=resolver.clone();scope.parameters=vec!["Self".into()];for m in &mut t.methods{for p in &mut m.function.params{p.ty=scope.ty(&p.ty,&scope.parameters)?;}m.function.output=m.function.output.as_ref().map(|t|scope.ty(t,&scope.parameters)).transpose()?;m.function.body=rewrite_function_body(&m.function,&scope)?;}traits.push(t);}
  for declaration in &module.program.impls{
   let mut implementation=declaration.clone();
   implementation.for_type=resolver.ty(&declaration.for_type,&declaration.type_params)?;
   if !declaration.is_inherent(){
    let trait_export=resolver.type_export(&declaration.trait_name)?;
    if !trait_export.is_trait{return fail("impl must name a trait");}
    implementation.trait_name=trait_export.symbol.clone();
   }
   let mut scope=resolver.clone();
   scope.parameters=implementation.type_params.clone();
   scope.parameters.push("Self".into());
   implementation.type_bounds=resolver.bounds(&implementation.type_bounds,&scope.parameters)?;
   implementation.where_clause=resolver.predicates(&implementation.where_clause,&scope.parameters)?;
   for associated in &mut implementation.associated_types{
    associated.ty=scope.ty(&associated.ty,&scope.parameters)?;
   }
   for method in &mut implementation.methods{
    for parameter in &mut method.params{parameter.ty=scope.ty(&parameter.ty,&scope.parameters)?;}
    method.output=method.output.as_ref().map(|ty|scope.ty(ty,&scope.parameters)).transpose()?;
    method.body=rewrite_function_body(method,&scope)?;
   }
   impls.push(implementation);
  }
 Ok((traits,impls))
}
fn check_inherent_impls<'a>(
 implementations:impl Iterator<Item=(&'a ImplDecl,&'a Module)>,types:&TypeExports,
)->Result<()>{
 // An alias has no ownership of its own. Check the linked nominal target
 // after alias expansion, using the original module of the implementation.
 for (implementation,module) in implementations.filter(|(implementation,_)|implementation.is_inherent()){
  let local=module.program.types.iter().any(|ty|{
   let (name,_)=declaration_name(ty);
   types[&module.name][name].symbol==implementation.for_type.name
  });
  if !local{return fail("inherent impl must target a struct or enum declared in its module");}
 }
 Ok(())
}
fn rewrite_actor(actor:&Actor,resolver:&Resolver<'_>)->Result<Actor>{
 let mut scope=resolver.clone();
 scope.parameters=actor.type_params.clone();
 let mut emitted=actor.clone();
 emitted.name=scope.type_export(&actor.name)?.symbol.clone();
 emitted.type_bounds=scope.bounds(&actor.type_bounds,&actor.type_params)?;
 emitted.where_clause=scope.predicates(&actor.where_clause,&actor.type_params)?;
 for parameter in &mut emitted.params{parameter.ty=scope.ty(&parameter.ty,&actor.type_params)?;}
 for field in &mut emitted.state{
  field.ty=scope.ty(&field.ty,&actor.type_params)?;
  field.initial=rewrite_expr(&field.initial,&scope)?;
 }
 for handler in &mut emitted.handlers{
  for parameter in &mut handler.params{parameter.ty=scope.ty(&parameter.ty,&actor.type_params)?;}
  handler.output=handler.output.as_ref().map(|ty|scope.ty(ty,&actor.type_params)).transpose()?;
  handler.body=rewrite_function_body(handler,&scope)?;
 }
 for upgrade in &mut emitted.upgrades{
  let mut upgrade_scope=scope.clone();
  upgrade_scope.locals.insert(upgrade.old_parameter.clone());
  upgrade.body=rewrite_body(&upgrade.body,&upgrade_scope,&actor.type_params)?;
 }
 Ok(emitted)
}
fn rewrite_modules<'a>(modules:&'a [Module],functions:&Exports,types:&TypeExports,allow_async:bool)->Result<(Program,Vec<&'a Module>)>{
 let mut items=Vec::new();let mut declarations=Vec::new();let mut aliases=Vec::new();let mut traits=Vec::new();let mut impls=Vec::new();
 let mut impl_modules=Vec::new();let mut spans=HashMap::new();
 for module in modules{
  let resolver=Resolver{module,functions,types,allow_async,trusted_types:None,local_functions:None,local_types:None,locals:HashSet::new(),parameters:Vec::new()};
  let mut link_spans=|original:&str,linked:String|{
   if let Some(source)=module.program.spans.get(original){
    let mut source=source.clone();
    for (name,_) in &mut source.calls{
     if let Some(export)=functions[&module.name].get(name){*name=export.symbol.clone();}
     else if name.contains("::"){
      let parts=name.split("::").map(str::to_owned).collect::<Vec<_>>();
      if let Ok(symbol)=resolver.function(&parts){*name=symbol;}
     }
    }
    spans.insert(linked,source);
   }
  };
  for declaration in &module.program.types{declarations.push(rewrite_declaration(declaration,&resolver)?);}
  for alias in &module.program.aliases{aliases.push(rewrite_alias(alias,&resolver)?);}
  let(t,i)=rewrite_traits(module,&resolver)?;
  impl_modules.extend(std::iter::repeat_n(module,i.len()));
  traits.extend(t);impls.extend(i);
  for item in &module.program.items{
   if let Item::Actor(actor)=item{
    let emitted=rewrite_actor(actor,&resolver)?;
    for handler in &actor.handlers{
     link_spans(&celc_parser::actor_handler_span_key(&actor.name,&handler.name),
      celc_parser::actor_handler_span_key(&emitted.name,&handler.name));
    }
    items.push(Item::Actor(emitted));continue;
   }
   let Item::Function(function)=item else{unreachable!()};
   let mut emitted:Function=function.clone();emitted.type_bounds=resolver.bounds(&function.type_bounds,&function.type_params)?;emitted.where_clause=resolver.predicates(&function.where_clause,&function.type_params)?;
   emitted.name=functions[&module.name][&function.name].symbol.clone();
   for parameter in &mut emitted.params{parameter.ty=resolver.ty(&parameter.ty,&function.type_params)?;}
   emitted.output=function.output.as_ref().map(|ty|resolver.ty(ty,&function.type_params)).transpose()?;
   emitted.body=rewrite_function_body(function,&resolver)?;
   link_spans(&function.name,emitted.name.clone());
   items.push(Item::Function(emitted));
  }
 }
 Ok((Program{module:None,imports:vec![],types:declarations,aliases,items,traits,impls,spans},impl_modules))
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::time::{SystemTime,UNIX_EPOCH};
 #[test]
 fn bundled_catalog_and_module_declarations_match_the_filenames() {
  let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/std");
  let mut filenames = Vec::new();
  for entry in fs::read_dir(directory).unwrap() {
   let path = entry.unwrap().path();
   if path.extension().is_none_or(|ext| ext != "cer") { continue; }
   let stem = path.file_stem().unwrap().to_str().unwrap();
   let key = canonical_standard_name(stem).unwrap();
   let decoded = standard_module_decoded(key).unwrap();
   assert_eq!(decoded.program.module.as_deref(), Some(stem));
   let source = standard_module_source(key).unwrap();
   let program = celc_parser::parse_module_file(&source, &path).unwrap();
   assert_eq!(program.module.as_deref(), Some(stem));
   assert_eq!(code_path::source_name(key), stem);
   for alias in standard_aliases(key) {
    assert_eq!(canonical_standard_name(alias), Some(key));
   }
   let (_, _, linked) = code_path::library(&[], None, stem)
    .unwrap_or_else(|err| panic!("cannot link {stem}: {}", err.0));
   assert!(linked.iter().any(|m| m == key));
   filenames.push(stem.to_owned());
  }
  filenames.sort();
  let mut registered = standard_module_names().to_vec();
  registered.sort();
  assert_eq!(filenames, registered);
 }

 #[test]
 fn short_and_legacy_imports_share_types_and_keep_builtin_dependencies() {
  let modules = BTreeMap::from([
   ("app".into(), "module app. import decimal. import std.decimal. import bigint. main(): u64 -> value: Result<std_decimal::Decimal,String> = decimal:parse(\"1.5\"), bigint:local().".into()),
   ("bigint".into(), "module bigint. export [local/0]. local(): u64 -> 42.".into()),
  ]);
  let (program, linked) = load_memory_image(&modules, "app", false).unwrap();
  assert_eq!(linked.iter().filter(|m| *m == "std.decimal").count(), 1);
  assert!(linked.iter().any(|m| m == "std.bigint"));
  assert!(linked.iter().any(|m| m == "bigint"));
  assert!(program.items.iter().any(|item| matches!(item,Item::Function(f) if f.name=="main")));
 }

 #[test]
 fn native_project_can_call_its_own_gen_server_module() {
  let modules = BTreeMap::from([
   ("app".into(), "module app. main(): i64 -> gen_server:call(42).".into()),
   ("gen_server".into(), "module gen_server. export [call/1]. call(value: i64): i64 -> value.".into()),
  ]);
  let (_, linked) = load_memory_image(&modules, "app", true).unwrap();
  assert!(linked.iter().any(|m| m == "gen_server"));
  assert!(!linked.iter().any(|m| m == "std.gen_server"));
 }
 fn folder()->PathBuf{
  let stamp=SystemTime::now().duration_since(UNIX_EPOCH)
   .unwrap().as_nanos();
  let root=std::env::temp_dir().join(format!(
   "cel-project-{}-{stamp}",std::process::id()
  ));
  fs::create_dir_all(root.join("app")).unwrap();
  root
 }
 fn write(root:&Path,name:&str,source:&str){
  let target=filename(root,name).unwrap();
  fs::create_dir_all(target.parent().unwrap()).unwrap();
  fs::write(target,source).unwrap();
 }
 #[test]
 fn imported_inherent_methods_preserve_the_receivers_nominal_type(){
  let root=folder();
  write(&root,"app.model",
   "module app.model. struct Point<T> { x: T } enum Signal { Ready }
    type View<T> = Point<T>. type Alias<T> = View<T>. type ReadySignal = Signal.
    impl<T> Alias<T> { get(self): T -> self.x. }
    impl ReadySignal { get(self): u64 -> 2. }
    make(value: u64): Alias<u64> -> Point { x: value }.");
  write(&root,"app.main",
   "module app.main. import app.model.
    main(): u64 -> app.model.make(40).get() + app::model::Signal::Ready.get().");
  let program=load(&root,"app.main").unwrap();
  let spec=celc_mir::monomorphize::specialize(&program).unwrap();
  celc_mir::nested::lower(&spec).unwrap();
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn inherent_impl_cannot_use_an_alias_to_extend_a_foreign_type(){
  let root=folder();
  write(&root,"app.model","module app.model. struct Point { x: u64 } type View = Point.");
  write(&root,"app.main",
   "module app.main. import app.model.
    struct Point { x: u64 } type Alias = app::model::View.
    impl Alias { get(self): u64 -> self.x. }
    main(): u64 -> 42.");
  let message="inherent impl must target a struct or enum declared in its module";
  assert_eq!(load(&root,"app.main").unwrap_err().0,message);
  assert_eq!(load_dynamic(&root,"app.main").unwrap_err().0,message);
  let foreign=shell::Snapshot::load(&root,&["app.main".into()],&|_|Ok(())).err().unwrap();
  assert_eq!(foreign.0,message);
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn native_project_entry_rejects_float_after_alias_resolution(){
  let root=folder();
  write(&root,"app.types","module app.types. type Real = f64.");
  write(&root,"app.main","module app.main. import app.types. main() :app::types::Real -> 42.5.");
  let managed=load_dynamic(&root,"app.main").unwrap();
  let Item::Function(main)=&managed.items[0] else{panic!("main")};
  assert_eq!(main.output.as_ref().unwrap().name,"f64");
  let error=load(&root,"app.main").unwrap_err();
  assert!(error.0.starts_with("MainFloatReturn:"),"{error:?}");
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_aliases_resolve_their_targets_in_the_declaring_module(){
  let root=folder();
  write(&root,"app.types","module app.types. type Id = u64. type Items<T> = Vec<T>.");
  write(&root,"app.main",
   "module app.main. import app.types. type Id = bool. type Values = app::types::Items<app::types::Id>.
    main(): app::types::Id -> values: Values = vec_new(), vec_push(values, 42), values[0].");
  for program in [load(&root,"app.main"),load_dynamic(&root,"app.main")]{
   let program=program.unwrap();
   assert!(program.aliases.is_empty());
   let Item::Function(main)=&program.items[0]else{panic!("main")};
   assert_eq!(main.output.as_ref().unwrap().name,"u64");
  }
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn standalone_lookup_rejects_non_bundled_and_indirect_imports(){
  let missing=celc_parser::parse("import app.math. main(): i64 -> 0.").unwrap();
  let error=link_standard_imports(missing).unwrap_err();
  assert!(error.0.contains("app.math")&&error.0.contains("run-project"),"{error:?}");

  // D8: qualified calls work directly without explicit `import std.bigint;`.
  let indirect=celc_parser::parse(r#"
   import std.decimal.
   main(): Result<std::bigint::BigInt, String> -> std.bigint.parse("42").
  "#).unwrap();
  assert!(link_standard_imports(indirect).is_ok());
 }
 #[test]
 fn module_type_declarations_are_linked_with_nominal_names(){
  for declaration in ["struct Point{x:i64}","enum Choice{Empty,Value(i64)}"]{
   let root=folder();
   write(&root,"app.api",&format!("module app.api. {declaration} value():i64 -> return 7."));
   write(&root,"app.main","module app.main.import app.api.main():i64 -> return value().");
   let linked=load(&root,"app.main").unwrap();
   assert_eq!(linked.types.len(),1);
   assert!(declaration_name(&linked.types[0]).0.starts_with("__cel_type_"));
   fs::remove_dir_all(root).unwrap();
  }
 }
 #[test]
 fn project_links_sequence_and_text_native_abis(){
  for body in [
   "helper(value:[u64;1]):[u64;1] -> return value. main():i64 -> return 0.",
   "helper(value:[u64]):u64 -> return 0. main():i64 -> return 0.",
   "helper(value:String):String -> return value. main():i64 -> return 0.",
   "main():i64 -> values=[1],return values[0].",
   "main():i64 -> value=\"text\",return 0.",
  ]{
   let root=folder();
   write(&root,"app.main",&format!("module app.main. {body}"));
   assert!(load(&root,"app.main").is_ok());
   fs::remove_dir_all(root).unwrap();
  }
 }
 #[test]
 fn two_module_public_call_links_to_native_llvm_symbol(){
  let root=folder();
  write(&root,"app.math",
   "module app.math. twice(x:i64):i64 -> return x*2.");
  write(&root,"app.main",
   "module app.main. import app.math. main():i64 -> return twice(21).");
  let project=load(&root,"app.main").unwrap();
  assert_eq!(project.items.len(),2);
  assert!(project.imports.is_empty());
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&project).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_3_app_4_math__twice"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_void_function_is_a_typed_statement_call(){
  let root=folder();
  write(&root,"app.util",
   "module app.util. ping(x:i64) -> copied:i64=x.");
  write(&root,"app.main",
   "module app.main. import app.util. main():i64 -> ping(8),return 0.");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_3_app_4_util__ping"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn module_mangling_disambiguates_dotted_and_underscored_paths(){
  let root=folder();
  write(&root,"app.math",
   "module app.math. f(x:i64):i64 -> return x+1.");
  write(&root,"app__math",
   "module app__math. f(x:i64):i64 -> return x+2.");
  write(&root,"app.main",
   "module app.main. import app.math. import app__math. main():i64 -> return app.math.f(2)+app__math.f(3).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_3_app_4_math__f"));
  assert!(mir.contains("__cel_mod_9_app__math__f"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_modules_can_pack_and_unpack_owned_values(){
  let sources=BTreeMap::from([
   ("helpers".into(),"module helpers. export [roundtrip/1].
    roundtrip(n:u64): Result<u64,String> -> h:Owned<u64>=own_new(n)?, own_unbox(h).".into()),
   ("main".into(),"module main. main(): Result<u64,String> -> helpers:roundtrip(42).".into()),
  ]);
  load_in_memory_dynamic(&sources,"main").unwrap();
 }
 #[test]
 fn imported_scalar_generic_specializes_into_a_real_native_symbol(){
  let root=folder();
  write(&root,"app.util",
   "module app.util. id<T>(x:T):T -> return x.");
  write(&root,"app.main",
   "module app.main. import app.util. main():i64 -> return id(21).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("__cel_mono___cel_mod_3_app_4_util__id__i64"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_default_adapters_link_in_declaration_scope(){
  let root=folder();
  write(&root,"app.util","module app.util. seed():i64 -> 7. add(x:i64,y:i64=seed()):i64 -> x+y.");
  write(&root,"app.main","module app.main. import app.util. main():i64 -> return add(35).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("add__cel_default_param_1"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_named_defaults_preserve_typed_generic_context(){
  let root=folder();
  write(&root,"app.util","module app.util. choose<T>(x:T,y:Option<T>=None):T -> case y of Some(v)->v; None->x end.");
  write(&root,"app.main","module app.main. import app.util. main():i64 -> return app.util.choose(x=>42).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("choose__cel_default_arity_1"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn imported_generic_default_adapters_specialize(){
  let root=folder();
  write(&root,"app.util","module app.util. choose<T>(x:T,y:Option<T>=None):T -> case y of Some(v)->v; None->x end.");
  write(&root,"app.main","module app.main. import app.util. main():i64 -> return choose(42).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("choose__cel_default_arity_1"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn circular_import_private_symbol_and_ambiguous_import_fail(){
  let root=folder();
  write(&root,"app.a","module app.a. import app.b. a():i64 -> return 1.");
  write(&root,"app.b","module app.b. import app.a. b():i64 -> return 2.");
  assert!(load(&root,"app.a").is_err());
  // Functions are public by default now: a plain definition is
  // importable, so only circular and ambiguous imports stay fatal.
  write(&root,"app.b","module app.b. secret():i64 -> return 2.");
  write(&root,"app.a","module app.a. import app.b. main():i64 -> return secret().");
  assert!(load(&root,"app.a").is_ok());
  write(&root,"app.b","module app.b. same():i64 -> return 2.");
  write(&root,"app.c","module app.c. same():i64 -> return 3.");
  write(&root,"app.a",
   "module app.a. import app.b. import app.c. main():i64 -> return same().");
  assert!(load(&root,"app.a").is_err());
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn tagged_constructors_are_not_resolved_as_imported_functions(){
  let root=folder();
  write(&root,"app.main",
   "module app.main. main():Option<i64> -> return Some(7).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("Option"));
  write(&root,"app.main",
   "module app.main. Some(v:i64):Option<i64> -> return None(). main():Option<i64> -> return Some(7).");
  assert!(load(&root,"app.main").is_err(),
   "reserved constructors cannot be shadowed by project exports");
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn static_imported_tagged_function_uses_aggregate_llvm_abi(){
  let root=folder();
  write(&root,"app.api",
   "module app.api. read():Result<i64,bool> -> return Ok(7). relay(value:Result<i64,bool>):Result<i64,bool> -> return value.");
  write(&root,"app.main",
   "module app.main. import app.api. main():Result<i64,bool> -> incoming:Result<i64,bool>=read(), saved:Result<i64,bool>=relay(incoming), n:i64=saved?,return Ok(n+2).");
  let project=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&project).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_3_app_3_api__relay"));
  assert!(mir.contains("Result"));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn tagged_project_supports_mixed_scalar_return_signatures(){
  let root=folder();
  write(&root,"app.api",
   "module app.api. twice(x:i64):i64 -> return x+x.");
  write(&root,"app.main",
   "module app.main. import app.api. get():Result<i64,bool> -> return Ok(twice(21)). main():Result<i64,bool> -> n:i64=get()?,return Ok(twice(n)).");
  let linked=load(&root,"app.main").unwrap();
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_3_app_3_api__twice"));
  assert!(mir.contains("\"main\""));
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn entry_must_be_a_concrete_parameterless_native_main(){
  let root=folder();
  write(&root,"app.main","module app.main. helper():i64 -> return 5.");
  assert!(load(&root,"app.main").is_err());
  write(&root,"app.main",
   "module app.main. async main():i64 -> return 0.");
  assert!(load(&root,"app.main").is_err());
  write(&root,"app.main",
   "module app.main. main<T>(a:T):T -> return a.");
  assert!(load(&root,"app.main").is_err());
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn path_module_mismatch_and_implicit_dependencies_fail(){
  let root=folder();
  write(&root,"app.main","module app.other. main():i64 -> return 0.");
  assert!(load(&root,"app.main").is_err());
  write(&root,"app.main","module app.main. main():i64 -> return app.other.run().");
  assert!(load(&root,"app.main").is_err());
  fs::remove_dir_all(root).unwrap();
 }
 #[test]
 fn flat_erlang_style_modules_colon_calls_and_exports_work(){
  let root=folder();
  let math_dir=root.join("sub").join("math");
  fs::create_dir_all(&math_dir).unwrap();
  fs::write(math_dir.join("math.cer"), r#"
export [twice/1, Point].
struct Point { x: i64, y: i64 }
twice(n: i64): i64 -> helper(n) + n.
helper(n: i64): i64 -> n.
"#).unwrap();
  fs::write(root.join("main.cer"), r#"
module main.
main(): i64 ->
    p: math::Point = math::Point { x: 10, y: 11 },
    math:twice(p.x + p.y).
"#).unwrap();
  let linked=load(&root,"main").expect("flat module without import should link");
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("__cel_mod_4_math__twice"));

  // Calling an unexported function must fail closed.
  fs::write(root.join("main.cer"), r#"
module main.
main(): i64 -> math:helper(21).
"#).unwrap();
  let err=load(&root,"main").expect_err("private function call must fail");
  assert!(err.0.contains("private function math.helper"), "unexpected error: {}", err.0);

  // Cross-module exported macro `?common::ADD(a, b)` and `?common::BASE` work,
  // while unexported `?common::SECRET` and legacy `?common:BASE` are rejected.
  fs::write(root.join("common.cer"), r#"
module common.
export [?BASE, ?ADD/2].
-define(BASE, 10).
-define(ADD(A, B), (A) + (B)).
-define(SECRET, 999).
"#).unwrap();
  fs::write(root.join("main.cer"), r#"
module main.
main(): i64 -> ?common::ADD(?common::BASE, 32).
"#).unwrap();
  let linked=load(&root,"main").expect("exported cross-module macro should expand");
  let mir=format!("{:?}",celc_mir::nested::lower(&celc_mir::monomorphize::specialize(&linked).unwrap()).unwrap());
  assert!(mir.contains("\"main\""));

  fs::write(root.join("main.cer"), r#"
module main.
main(): i64 -> ?common::SECRET.
"#).unwrap();
  let err=load(&root,"main").expect_err("unexported remote macro must fail");
  assert!(err.0.contains("undefined macro ?common:SECRET"), "unexpected error: {}", err.0);

  fs::write(root.join("main.cer"), r#"
module main.
main(): i64 -> ?common:BASE.
"#).unwrap();
  let legacy_err=load(&root,"main").expect_err("legacy single-colon macro must fail");
  assert!(legacy_err.0.contains("?mod::MACRO"), "unexpected error: {}", legacy_err.0);

  // Built-in `std_term` dynamic Term/Any module works without explicit `import`.
  fs::write(root.join("main.cer"), r#"
module main.
main(): Result<i64, String> ->
    cfg = std_term:empty_map(),
    cfg = std_term:put(cfg, 'port', std_term:int(8080))?,
    cfg = std_term:put(cfg, 'host', std_term:str("localhost"))?,
    cfg = std_term:put(cfg, 'debug', std_term:bool(true))?,
    port_opt = std_term:get(cfg, 'port')?,
    case port_opt of
        Some(t) ->
            case std_term:as_int(t) of
                Some(p) -> Ok(p);
                None -> Err("not int")
            end;
        None -> Err("missing port")
    end.
"#).unwrap();
  let linked=load_dynamic(&root,"main").expect("std_term project should link cleanly");
  assert!(linked.items.iter().any(|i| matches!(i, Item::Function(f) if f.name == "main")));
  fs::remove_dir_all(root).unwrap();
 }

 #[test]
 fn std_math_all_integer_widths_and_f32_abs_link_cleanly(){
  let root=std::env::temp_dir().join(format!("cel_std_math_{}",std::process::id()));
  let _=fs::remove_dir_all(&root);
  fs::create_dir_all(&root).unwrap();
  fs::write(root.join("main.cer"), r#"
module main.
main(): bool ->
    a_i8: i8 = std_math:abs(-5),
    g_i8: i8 = std_math:gcd(-12, 8),
    l_i8: i8 = std_math:lcm(4, 6),
    a_i16: i16 = std_math:abs(-5),
    g_i16: i16 = std_math:gcd(-12, 8),
    l_i16: i16 = std_math:lcm(4, 6),
    a_i32: i32 = std_math:abs(-5),
    g_i32: i32 = std_math:gcd(-12, 8),
    l_i32: i32 = std_math:lcm(4, 6),
    a_i64: i64 = std_math:abs(-5),
    g_i64: i64 = std_math:gcd(-12, 8),
    l_i64: i64 = std_math:lcm(4, 6),
    a_i128: i128 = std_math:abs(-5),
    g_i128: i128 = std_math:gcd(-12, 8),
    l_i128: i128 = std_math:lcm(4, 6),
    a_u8: u8 = std_math:abs(5),
    g_u8: u8 = std_math:gcd(12, 8),
    l_u8: u8 = std_math:lcm(4, 6),
    a_u16: u16 = std_math:abs(5),
    g_u16: u16 = std_math:gcd(12, 8),
    l_u16: u16 = std_math:lcm(4, 6),
    a_u32: u32 = std_math:abs(5),
    g_u32: u32 = std_math:gcd(12, 8),
    l_u32: u32 = std_math:lcm(4, 6),
    a_u64: u64 = std_math:abs(5),
    g_u64: u64 = std_math:gcd(12, 8),
    l_u64: u64 = std_math:lcm(4, 6),
    a_u128: u128 = std_math:abs(5),
    g_u128: u128 = std_math:gcd(12, 8),
    l_u128: u128 = std_math:lcm(4, 6),
    f32_ok = std_math:abs_f32(-3.5) == 3.5,
    f64_ok = std_math:abs_f64(-3.5) == 3.5,
    (a_i8 == 5) andalso (g_i8 == 4) andalso (l_i8 == 12)
    andalso (a_i16 == 5) andalso (g_i16 == 4) andalso (l_i16 == 12)
    andalso (a_i32 == 5) andalso (g_i32 == 4) andalso (l_i32 == 12)
    andalso (a_i64 == 5) andalso (g_i64 == 4) andalso (l_i64 == 12)
    andalso (a_i128 == 5) andalso (g_i128 == 4) andalso (l_i128 == 12)
    andalso (a_u8 == 5) andalso (g_u8 == 4) andalso (l_u8 == 12)
    andalso (a_u16 == 5) andalso (g_u16 == 4) andalso (l_u16 == 12)
    andalso (a_u32 == 5) andalso (g_u32 == 4) andalso (l_u32 == 12)
    andalso (a_u64 == 5) andalso (g_u64 == 4) andalso (l_u64 == 12)
    andalso (a_u128 == 5) andalso (g_u128 == 4) andalso (l_u128 == 12)
    andalso f32_ok andalso f64_ok.
"#).unwrap();
  let linked=load_dynamic(&root,"main").expect("std_math all widths should link and typecheck");
  assert!(linked.items.iter().any(|i| matches!(i, Item::Function(f) if f.name == "main")));
  fs::remove_dir_all(root).unwrap();
 }

 #[test]
 fn canonical_aliases_deduplicate_and_tree_shaking_prunes_unused_imports(){
  let root=std::env::temp_dir().join(format!("cel_alias_dedup_treeshake_{}",std::process::id()));
  let _=fs::remove_dir_all(&root);
  fs::create_dir_all(&root).unwrap();
  fs::write(root.join("a.cer"),r#"
module a.
export [run/0].

run(): Vec<i64> ->
    lists:reverse([1, 2, 3]).
"#).unwrap();
  fs::write(root.join("main.cer"),r#"
module main.
export [main/0].

main(): Vec<i64> ->
    std_lists:reverse(a:run()).
"#).unwrap();
  let linked=load_dynamic(&root,"main").expect("alias dedup + tree shaking should link");
  let fn_names: Vec<&str> = linked.items.iter().filter_map(|item| match item {
   Item::Function(f) => Some(f.name.as_str()),
   _ => None,
  }).collect();
  let reverse_defs = fn_names.iter().filter(|n| n.ends_with("__reverse")).count();
  assert_eq!(reverse_defs, 1, "lists and std_lists should canonicalize to one module; got: {:?}", fn_names);
  assert!(fn_names.len() <= 5, "unused std_lists functions should be tree-shaken; got {} functions: {:?}", fn_names.len(), fn_names);
  fs::remove_dir_all(root).unwrap();
 }
}

#[cfg(test)]
mod linked_record_default_review_tests{
 use super::*;
 #[test]
 fn record_defaults_and_update_use_declaring_module(){
  let modules=BTreeMap::from([
   ("app.model".to_owned(),"module app.model. struct C { x: u64 = 7, y: u64 }".to_owned()),
   ("app.main".to_owned(),"module app.main. import app.model. main(): u64 -> c = app::model::C { y: 3 }, d = app::model::C { y: 5, ..c }, d.x + d.y.".to_owned()),
  ]);
  let program=load_in_memory_native(&modules,"app.main").unwrap();
  let spec=celc_mir::monomorphize::specialize(&program).unwrap();
  celc_mir::nested::lower(&spec).unwrap();
 }
}
