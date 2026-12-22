//! ARB administration, node discovery and direct Typed MIR source execution.
//! key-file: 32 raw private key bytes or 64 ASCII hex chars; keep it offline.
#[cfg(feature="fast-alloc")]
#[global_allocator]
static ALLOCATOR:cel_allocator::RuntimeAllocator=cel_allocator::RuntimeAllocator;
use std::collections::{BTreeMap,HashMap};
use std::env;
use std::fs;
use std::path::Path;
use std::process;
use ed25519_dalek::{SigningKey,VerifyingKey};
use cel_arb::{sign,verify,Bundle,Entry};

fn usage()->String{
 "Usage:
  cel --version
  cel bundle sign DIR TARGET KEY_FILE KEY_ID COUNTER OUTPUT.cpr
  cel bundle verify FILE.cpr KEY_ID PUBLIC_KEY_FILE MIN_COUNTER
  cel node names DISCOVERY_IP:PORT [LIMIT]
  cel node lookup DISCOVERY_IP:PORT NAME@HOST
  cel run FILE.cer|FILE.cpl|FILE.cps [--json]
  cel emit-mir FILE.cer
  cel eval CODE [--json]
  cel eval --stdin [--program] [--json]
  cel run-project ROOT_DIR ENTRY_MODULE [--json]
  cel publish serve NODE.conf [--check]
  cel publish apply BATCH.conf [--check]

Sign input directory must include cel.toml. Executables are .so/.dll.
Bundle/node commands do not execute package content. Source run/eval execute
checked sync/async entries and one-shot Actors without clang; use --help for limits."
 .into()
}
fn decode_hex(text:&str)->Result<Vec<u8>,String>{
 if !text.len().is_multiple_of(2){return Err("hex needs even length".into());}
 text.as_bytes().as_chunks::<2>().0.iter().map(|pair|{
  let s=std::str::from_utf8(pair).map_err(|e|e.to_string())?;
  u8::from_str_radix(s,16).map_err(|e|e.to_string())
 }).collect()
}
fn key_bytes(file:&Path)->Result<[u8;32],String>{
 let bytes=fs::read(file).map_err(|e|e.to_string())?;
 let material=if bytes.len()==32{bytes}
 else{decode_hex(std::str::from_utf8(&bytes).map_err(|e|e.to_string())?.trim())?};
 material.as_slice().try_into().map_err(|_|"key must be 32 bytes".into())
}
fn files(dir:&Path,root:&Path,compile_bytecode:bool,output:&mut BTreeMap<String,Entry>)->Result<(),String>{
 for item in fs::read_dir(dir).map_err(|e|e.to_string())?{
  let item=item.map_err(|e|e.to_string())?;
  let meta=fs::symlink_metadata(item.path()).map_err(|e|e.to_string())?;
  if meta.file_type().is_symlink(){return Err(format!("symlink forbidden: {:?}",item.path()));}
  if meta.is_dir(){files(&item.path(),root,compile_bytecode,output)?;continue;}
  if !meta.is_file(){return Err("non-regular file in package".into());}
  let relative=item.path().strip_prefix(root).map_err(|e|e.to_string())?.to_path_buf();
  if relative==*"cel.toml"{continue;}
  let name=relative.components().map(|c|c.as_os_str().to_string_lossy())
   .collect::<Vec<_>>().join("/");
  let path=item.path();
  let ext=path.extension().and_then(|e|e.to_str()).unwrap_or("");
  if compile_bytecode && ext=="cer"{
   let src=fs::read_to_string(&path).map_err(|e|e.to_string())?;
   let (mod_name,ccm_bytes)=cel_eval::spawn::encode_source_ccm2(&name,&src)?;
   let ccm_key=format!("modules/{mod_name}.ccm");
   if output.insert(ccm_key,Entry{kind:2,bytes:ccm_bytes}).is_some(){return Err("duplicate compiled module path".into());}
   continue;
  }
  let kind=match ext{"so"|"dll"=>1,"schema"=>3,_=>2};
  let bytes=fs::read(&path).map_err(|e|e.to_string())?;
  if output.insert(name,Entry{kind,bytes}).is_some(){return Err("duplicate path".into());}
 }
 Ok(())
}
fn pack(args:&[String])->Result<(),String>{
 if args.len()!=8{return Err(usage());}
 let target=&args[3];
 if target=="cel-source-v1"{
  return Err("cel-source-v1 has been retired; use `cel-bytecode-v2` (or `cel release`)".into());
 }
 let root:std::path::PathBuf=Path::new(&args[2]).components().collect();
 let root_meta=fs::symlink_metadata(&root).map_err(|e|e.to_string())?;
 if root_meta.file_type().is_symlink()||!root_meta.is_dir(){
  return Err("symlink or non-directory package root forbidden".into());
 }
 let manifest_path=root.join("cel.toml");
 let manifest_meta=fs::symlink_metadata(&manifest_path).map_err(|e|e.to_string())?;
 if manifest_meta.file_type().is_symlink()||!manifest_meta.is_file(){
  return Err("cel.toml must be a regular non-symlink file".into());
 }
 let manifest=fs::read(&manifest_path).map_err(|e|e.to_string())?;
 let signing=SigningKey::from_bytes(&key_bytes(Path::new(&args[4]))?);
 let counter=args[6].parse::<u64>().map_err(|e|e.to_string())?;
 let is_bytecode=target==cel_eval::spawn::TARGET;
 let abi_major=if is_bytecode{cel_eval::spawn::ABI_MAJOR}else{1};
 let mut entries=BTreeMap::new();
 files(&root,&root,is_bytecode,&mut entries)?;
 let bundle=Bundle{manifest,target:target.clone(),abi_major,entries};
 let contents=sign(&bundle,&signing,&args[5],counter).map_err(|e|format!("{e:?}"))?;
 // Never overwrite an existing release artifact.
 let mut output=fs::OpenOptions::new().write(true).create_new(true)
  .open(&args[7]).map_err(|e|e.to_string())?;
 use std::io::Write;
 output.write_all(&contents).map_err(|e|e.to_string())?;
 output.sync_all().map_err(|e|e.to_string())?;
 println!("signed: {} bytes",contents.len());Ok(())
}
fn inspect(args:&[String])->Result<(),String>{
 if args.len()!=6{return Err(usage());}
 let contents=fs::read(Path::new(&args[2])).map_err(|e|e.to_string())?;
 let key=VerifyingKey::from_bytes(&key_bytes(Path::new(&args[4]))?)
  .map_err(|e|e.to_string())?;
 let trusted=HashMap::from([(args[3].clone(),key)]);
 let min=args[5].parse::<u64>().map_err(|e|e.to_string())?;
 let verified=verify(&contents,&trusted,min).map_err(|e|format!("{e:?}"))?;
 println!("trusted key id: {}",verified.key_id());
 println!("release counter: {}",verified.release_counter());
 println!("target: {}",verified.bundle().target);
 println!("ABI: {}",verified.bundle().abi_major);
 println!("entries: {}",verified.bundle().entries.len());
 print!("content root: ");
 for byte in verified.release_id(){print!("{byte:02x}");}
 println!();
 for (name,entry) in &verified.bundle().entries{
  println!("kind={} bytes={} path={name}",entry.kind,entry.bytes.len());
 }
 Ok(())
}
fn go()->Result<(),String>{
 let args:Vec<String>=env::args().skip(1).collect();
 if args.first().is_some_and(|command|matches!(command.as_str(),"build"|"build-project"|"emit-llvm")){
  return Err("LLVM AOT commands (build/build-project/emit-llvm) have been retired; use `cel compile`, `cel pack`, `cel escriptize`, or `cel run`".into());
 }
 if args.first().map(String::as_str)==Some("emit-mir"){
  return cel_eval::emit_mir_cli(&args);
 }
 if args.first().map(String::as_str)==Some("node"){return node_admin(&args);}
 if args.first().map(String::as_str)!=Some("bundle"){return Err(usage());}
 // Convert to a stable vector layout: args[1] is subcommand.
 match args.get(1).map(String::as_str){
  Some("sign")=>pack(&args),
  Some("verify")=>inspect(&args),
  _=>Err(usage()),
 }
}
fn node_admin(args:&[String])->Result<(),String>{
 use cel_distributed::discovery::DiscoveryClient;
 use cel_distributed::node::NodeName;
 let address=args.get(2).ok_or_else(usage)?.parse::<std::net::SocketAddr>()
  .map_err(|e|format!("invalid discovery address: {e}"))?;
 let client=DiscoveryClient::for_queries(address,std::time::Duration::from_secs(5)).map_err(|e|e.to_string())?;
 let print_entry=|entry:cel_distributed::discovery::DiscoveryEntry|{
  let id=entry.identity.id.0.iter().map(|byte|format!("{byte:02x}")).collect::<String>();
  println!("{} {} id={} incarnation={} lease={}",entry.identity.name.as_str(),
   entry.address,id,entry.identity.incarnation,entry.generation);
 };
 match args.get(1).map(String::as_str){
  Some("names") if (3..=4).contains(&args.len())=>{
   let limit=args.get(3).map(|value|value.parse::<usize>()).transpose()
    .map_err(|e|format!("invalid node limit: {e}"))?.unwrap_or(128);
   for entry in client.list(limit).map_err(|e|e.to_string())?{print_entry(entry);}
   Ok(())
  }
  Some("lookup") if args.len()==4=>{
   let name=NodeName::parse(&args[3]).map_err(|e|e.to_string())?;
   let entry=client.lookup(&name).map_err(|e|e.to_string())?
    .ok_or_else(||format!("node not registered: {}",name.as_str()))?;
   print_entry(entry);Ok(())
  }
  _=>Err(usage()),
 }
}
fn main(){
 // 1. CELX1 Self-Contained Standalone Mode check (< 0.1 ms tail seek):
 //    If this binary carries a verified CELX1 footer, immediately lock out
 //    all toolchain CLI subcommands and relative `lib/*/cbin` scans.
 match celc_project::bundle::detect_embedded_celx1() {
  Ok(Some(embedded)) => {
   celc_project::code_path::set_sealed_standalone_mode(true);
   let app_args: Vec<String> = env::args().skip(1).collect();
   process::exit(cel_eval::cli::run_standalone_celx1(embedded, app_args));
  }
  Ok(None) => {}
  Err(e) => {
   eprintln!("error: {e}");
   process::exit(1);
  }
 }

 let args:Vec<String>=env::args().skip(1).collect();
 // 2. Bare `cel` (`cel.exe`) with zero arguments in an interactive terminal
 //    enters `cel shell` automatically with the Erlang-style version banner.
 if args.is_empty() {
  use std::io::IsTerminal;
  if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
   process::exit(cel_eval::cli::run(&[String::from("shell")]));
  }
 }
 if args == ["--version"] {
     println!("cel {}", env!("CARGO_PKG_VERSION"));
     return;
 }
 if args.first().is_some_and(|command|cel_eval::cli::recognizes(command)){
  process::exit(cel_eval::cli::run(&args));
 }
 if args.len()==1&&args[0]=="--help"{
  println!("{}\n\n{}",usage(),cel_eval::cli::USAGE);return;
 }
 if let Err(e)=go(){eprintln!("{e}");process::exit(1);}
}
