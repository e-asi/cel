//! Compiler diagnostics, MIR inspection, and VM-profile checking CLI.
use std::env;
use std::fs;
use std::path::Path;
use std::process;
use celc::{parsed_program,program,project_program,synchronous_mir};

fn usage()->String{
 "Usage:
  celc --version
  celc tokens FILE.cer
  celc check [--warn-unused] FILE.cer
  celc emit-mir FILE.cer
  celc emit-async-mir FILE.cer
  celc emit-async FILE.cer
  celc check-project ROOT_DIR ENTRY_MODULE
  celc emit-project-mir ROOT_DIR ENTRY_MODULE [OUT.mir]
  celc owned-async-check FILE.cer ENTRY
  celc emit-owned-async-mir FILE.cer ENTRY [OUT.mir]
  celc actor-vm-check FILE.cer ACTOR VERSION
  celc actor-vm-mir FILE.cer ACTOR VERSION [OUT.mir]
  celc actor-async-vm-check FILE.cer ACTOR VERSION
  celc actor-async-vm-mir FILE.cer ACTOR VERSION [OUT.mir]
  celc actor-type-contract FILE.cer ACTOR VERSION OUT_DIR
  celc actor-check-upgrade OLD.cer NEW.cer ACTOR FROM_VSN TO_VSN"
  .into()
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
 let initial=contract.initial_state_bytes().map_err(|e|e.0)?;
 let catalog=contract.catalog_bytes().map_err(|e|e.0)?;
 let directory=contract.directory;
 let checksum=contract.directory_hash.iter().map(|byte|
  format!("{byte:02x}")
 ).collect::<String>();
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
 if args.get(1).is_some_and(|cmd| matches!(cmd.as_str(),
  "build"|"build-project"|"emit-llvm"|"emit-project-llvm"|"emit-async-llvm"|"run-native"|"actor-arb-sign"
  |"actor-stackless-llvm-generate"|"actor-stackless-llvm-build"
  |"actor-nested-llvm-generate"|"actor-nested-llvm-build"
  |"actor-hybrid-llvm-generate"|"actor-hybrid-llvm-build"
  |"actor-async-llvm-generate"|"actor-async-llvm-build"
  |"async-llvm-generate"|"async-llvm-build"|"actor-llvm-generate"|"actor-llvm-build"
 )){
  return Err("LLVM AOT commands have been retired; use `cel compile`, `cel pack`, `cel escriptize`, or `cel run`".into());
 }
 let warn_unused_flag = args.iter().skip(1).any(|a| a == "--warn-unused");
 let filtered_args: Vec<String> = args
  .iter()
  .enumerate()
  .filter(|&(i, a)| i == 0 || a != "--warn-unused")
  .map(|(_, a)| a.clone())
  .collect();
 let args = if args.get(1).is_some_and(|c| matches!(c.as_str(), "check" | "check-project")) {
  filtered_args
 } else {
  args
 };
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
  "actor-type-contract"=>{
   if args.len()!=6{return Err(usage());}
   let version=args[4].parse::<u32>().map_err(|e|e.to_string())?;
   actor_type_contract(input,&args[3],version,Path::new(&args[5]))?;
  }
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
  "tokens"=>{
   let src=fs::read_to_string(input).map_err(|e|e.to_string())?;
   let tokens=celc_lexer::tokenize(&src).map_err(|diagnostics|
    diagnostics.iter().map(|d|format!("{:?}: {}",d.span,d.message)).collect::<Vec<_>>().join("\n"))?;
   for token in tokens{println!("{:?} @ {:?}",token.kind,token.span);}
  }
  "check"=>{
   let user_ast=parsed_program(input)?;
   let ast=program(input)?;
   if warn_unused_flag{
    for w in celc_hir::check_unused_vars(&user_ast){
     match w.location{
      Some(loc)=>eprintln!("{}:{}:{}: warning[{}]: {}",input.display(),loc.line,loc.column,w.code,w.message),
      None=>eprintln!("{}: warning[{}]: {}",input.display(),w.code,w.message),
     }
    }
   }
   println!("OK: {} items",ast.items.len());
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
  _=>return Err(usage()),
 }
 Ok(())
}

fn main(){
 if let Err(error)=go(){
  eprintln!("{error}");
  process::exit(1);
 }
}
