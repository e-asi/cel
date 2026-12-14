//! Bounded native computation checkpoints. Control PCs, parallel Phi copies
//! and ordinary call frames belong to the host; no arithmetic is interpreted.
use super::*;
use std::collections::{BTreeSet,HashSet};
pub const MAX_OPERATIONS:usize=64;
#[derive(Clone,Debug)]
pub struct Checkpoint{
 pub function:usize,pub block:usize,pub operation:usize,pub count:usize,
 pub inputs:Vec<Reg>,pub outputs:Vec<Reg>,
 pub parameters:Vec<ValueShape>,pub results:Vec<ValueShape>,
}
pub struct Module{pub ir:String,pub checkpoints:Vec<Checkpoint>,pub owned_host_ops:Vec<(usize,usize,usize)>}
pub fn host_call(op:&Op)->bool{matches!(op,Op::Call{name,..}|Op::CallUnit{name,..} if !celc_mir::codecs::is_builtin(name)&&!matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"))}
/// Compute the set of SSA registers in `function` that may carry a VM
/// `Value::Owned` handle (either through a carrier struct shape or via an
/// `own_new` Result<u64, String> return and its extracted payload).
fn owned_registers(function:&Function)->HashSet<Reg>{
 let mut regs=HashSet::new();
 for(i,shape)in function.kinds.iter().enumerate(){
  if celc_mir::owned_boundary::contains_carrier(shape){regs.insert(Reg(i));}
 }
 for block in &function.blocks{
  for op in &block.operations{
   if let Op::Call{dest,name,..}=op{
    if celc_mir::heap_codec::is_owned(name){regs.insert(*dest);}
   }
  }
 }
 loop{
  let before=regs.len();
  for block in &function.blocks{
   for op in &block.operations{
    let mut uses_owned=false;
    let defs=nested::defined_registers(op);
    let def_set:HashSet<_>=defs.iter().copied().collect();
    registers_ref(op,|r|{if !def_set.contains(&r)&&regs.contains(&r){uses_owned=true;}});
    if uses_owned{
     match op{
      // `Test` produces a plain Bool; all other projections/copies/wraps may propagate the handle.
      Op::Test{..}|Op::Equal{..}=>{},
      _=>{for d in defs{regs.insert(d);}}
     }
    }
   }
  }
  if regs.len()==before{break;}
 }
 regs
}
fn op_touches_owned(op:&Op,owned:&HashSet<Reg>)->bool{
 if matches!(op,Op::Call{name,..}|Op::CallUnit{name,..} if celc_mir::heap_codec::is_owned(name)){
  return true;
 }
 let mut hit=false;
 registers_ref(op,|r|{if owned.contains(&r){hit=true;}});
 hit
}
fn registers_ref(op:&Op,mut visit:impl FnMut(Reg)){
 macro_rules! regs{($($r:expr),*)=>{{$(visit(*$r);)*}};}
 match op{
  Op::Const{dest,..}|Op::MapNew{dest}|Op::BinaryNew{dest}=>regs!(dest),
  Op::Array{dest,elements}|Op::Record{dest,fields:elements}=>{regs!(dest);for r in elements{visit(*r);}},
  Op::Index{dest,source,index}=>regs!(dest,source,index),
  Op::VecRemove{dest,source,index,updated}=>regs!(dest,source,index,updated),
  Op::WithIndex{dest,source,index,value}|Op::VecInsert{dest,source,index,value}=>regs!(dest,source,index,value),
  Op::Slice{dest,source,start,end}=>regs!(dest,source,start,end),
  Op::Len{dest,source}|Op::Capacity{dest,source}|Op::TextClone{dest,source}|Op::Clone{dest,source}|Op::VecFrom{dest,source}|Op::VecClear{dest,source}|Op::VecClone{dest,source}|Op::VecReverse{dest,source}|Op::Field{dest,source,..}|Op::Test{dest,source,..}|Op::Extract{dest,source,..}=>regs!(dest,source),
  Op::TextConcat{dest,left,right}|Op::BinaryConcat{dest,left,right}|Op::Equal{dest,left,right}|Op::Binary{dest,left,right,..}=>regs!(dest,left,right),
  Op::TextSplice{dest,source,start,end,replacement}=>regs!(dest,source,start,end,replacement),
  Op::TextTruncate{dest,source,length}|Op::VecTruncate{dest,source,length}=>regs!(dest,source,length),
  Op::TextQuery{dest,source,needle,..}=>regs!(dest,source,needle),
  Op::MapPut{dest,source,key,value}=>regs!(dest,source,key,value),
  Op::MapGet{dest,source,key}=>regs!(dest,source,key),
  Op::MapRemove{dest,updated,source,key}=>regs!(dest,updated,source,key),
  Op::BinaryPush{dest,source,value}|Op::VecPush{dest,source,value}|Op::WithField{dest,source,value,..}=>regs!(dest,source,value),
  Op::VecNew{dest,capacity}=>regs!(dest,capacity),
  Op::VecReserve{dest,source,additional}=>regs!(dest,source,additional),
  Op::VecExtend{dest,source,other}=>regs!(dest,source,other),
  Op::VecSwap{dest,source,left,right}=>regs!(dest,source,left,right),
  Op::VecPop{dest,updated,source}=>regs!(dest,updated,source),
  Op::Make{dest,payload,..}=>{regs!(dest);if let Some(r)=payload{visit(*r);}},
  Op::Unary{dest,value,..}=>regs!(dest,value),
  Op::Call{dest,args,..}=>{regs!(dest);for r in args{visit(*r);}},
  Op::CallUnit{args,..}=>for r in args{visit(*r);},
  Op::Phi{dest,sources}=>{regs!(dest);for(_,r)in sources{visit(*r);}},
 }
}
// Visit both inputs and definitions; collecting definitions separately keeps
// SSA use order explicit and makes new MIR operations an exhaustive error.
fn registers(op:&mut Op,mut visit:impl FnMut(&mut Reg)){
 macro_rules! regs{($($r:expr),*)=>{{$(visit($r);)*}};}
 match op{
  Op::Const{dest,..}|Op::MapNew{dest}|Op::BinaryNew{dest}=>regs!(dest),
  Op::Array{dest,elements}|Op::Record{dest,fields:elements}=>{regs!(dest);for r in elements{visit(r);}},
  Op::Index{dest,source,index}|Op::VecRemove{dest,source,index,updated: _}=>{regs!(dest,source,index);if let Op::VecRemove{updated,..}=op{visit(updated);}},
  Op::WithIndex{dest,source,index,value}|Op::VecInsert{dest,source,index,value}=>regs!(dest,source,index,value),
  Op::Slice{dest,source,start,end}=>regs!(dest,source,start,end),
  Op::Len{dest,source}|Op::Capacity{dest,source}|Op::TextClone{dest,source}|Op::Clone{dest,source}|Op::VecFrom{dest,source}|Op::VecClear{dest,source}|Op::VecClone{dest,source}|Op::VecReverse{dest,source}|Op::Field{dest,source,..}|Op::Test{dest,source,..}|Op::Extract{dest,source,..}=>regs!(dest,source),
  Op::TextConcat{dest,left,right}|Op::BinaryConcat{dest,left,right}|Op::Equal{dest,left,right}|Op::Binary{dest,left,right,..}=>regs!(dest,left,right),
  Op::TextSplice{dest,source,start,end,replacement}=>regs!(dest,source,start,end,replacement),
  Op::TextTruncate{dest,source,length}|Op::VecTruncate{dest,source,length}=>regs!(dest,source,length),
  Op::TextQuery{dest,source,needle,..}=>regs!(dest,source,needle),
  Op::MapPut{dest,source,key,value}=>regs!(dest,source,key,value),
  Op::MapGet{dest,source,key}=>regs!(dest,source,key),
  Op::MapRemove{dest,updated,source,key}=>regs!(dest,updated,source,key),
  Op::BinaryPush{dest,source,value}|Op::VecPush{dest,source,value}|Op::WithField{dest,source,value,..}=>regs!(dest,source,value),
  Op::VecNew{dest,capacity}=>regs!(dest,capacity),
  Op::VecReserve{dest,source,additional}=>regs!(dest,source,additional),
  Op::VecExtend{dest,source,other}=>regs!(dest,source,other),
  Op::VecSwap{dest,source,left,right}=>regs!(dest,source,left,right),
  Op::VecPop{dest,updated,source}=>regs!(dest,updated,source),
  Op::Make{dest,payload,..}=>{regs!(dest);if let Some(r)=payload{visit(r);}},
  Op::Unary{dest,value,..}=>regs!(dest,value),
  Op::Call{dest,args,..}=>{regs!(dest);for r in args{visit(r);}},
  Op::CallUnit{args,..}=>for r in args{visit(r);},
  Op::Phi{dest,sources}=>{regs!(dest);for(_,r)in sources{visit(r);}},
 }
}
pub fn emit(functions:&[Function])->Result<Module>{
 let mut bodies=Vec::new();let mut checkpoints=Vec::new();let mut owned_host_ops=Vec::new();
 for(function_index,function)in functions.iter().enumerate(){
  if function.recoverable||!function.captures.is_empty(){return fail("native checkpoints require ordinary MIR");}
  let owned=owned_registers(function);
  for(block_index,block)in function.blocks.iter().enumerate(){
   let mut at=block.operations.iter().take_while(|op|matches!(op,Op::Phi{..})).count();
   while at<block.operations.len(){
    if host_call(&block.operations[at]){at+=1;continue;}
    if op_touches_owned(&block.operations[at],&owned){owned_host_ops.push((function_index,block_index,at));at+=1;continue;}
    let count=block.operations[at..].iter().take(MAX_OPERATIONS).take_while(|op|!host_call(op)&&!op_touches_owned(op,&owned)).count();
    let mut operations=block.operations[at..at+count].to_vec();let mut defined=HashSet::new();let mut inputs=BTreeSet::new();let mut outputs=Vec::new();
    for op in &operations{
     let defs=nested::defined_registers(op);let own=defs.iter().copied().collect::<HashSet<_>>();
     registers_ref(op,|r|{if !own.contains(&r)&&!defined.contains(&r){inputs.insert(r.0);}});
     for reg in defs{if !defined.insert(reg){return fail("native checkpoint redefines an SSA register");}outputs.push(reg);}
    }
    let inputs=inputs.into_iter().map(Reg).collect::<Vec<_>>();let order=inputs.iter().chain(&outputs).copied().collect::<Vec<_>>();
    let mapping=order.iter().enumerate().map(|(new,old)|(*old,Reg(new))).collect::<HashMap<_,_>>();
    for op in &mut operations{registers(op,|r|*r=mapping[r]);}
    let kinds=order.iter().map(|r|function.kinds.get(r.0).cloned().ok_or_else(||CodegenError("native checkpoint register is out of bounds".into()))).collect::<Result<Vec<_>>>()?;
    let parameters=kinds[..inputs.len()].to_vec();let results=kinds[inputs.len()..].to_vec();
    let name=format!("__cel_checkpoint_{}",bodies.len());
    let const_tables=if !function.const_tables.is_empty()&&operations.iter().any(|op|matches!(op,Op::Const{..}|Op::Index{..})){function.const_tables.clone()}else{Vec::new()};
    let body=Function{name:name.clone(),signature:Signature{parameters:parameters.clone(),result:None},parameters:(0..inputs.len()).map(Reg).collect(),kinds,
     blocks:vec![nested::BasicBlock{operations,exit:Some(Exit::ReturnCaptured{reply:None,values:outputs.iter().map(|r|mapping[r]).collect()})}],captures:results.clone(),recoverable:true,file:None,locations:Vec::new(),const_tables};
    let mut signatures=nested::intrinsic_signatures();signatures.insert(name,body.signature.clone());nested::verify(&body,&signatures).map_err(|e|CodegenError(e.0))?;
    bodies.push(body);checkpoints.push(Checkpoint{function:function_index,block:block_index,operation:at,count,inputs,outputs,parameters,results});at+=count;
   }
  }
 }
 let mut ir=emit_functions_profile(&bodies,true,false)?;
 for(index,body)in bodies.iter().enumerate(){
  let mut lines=vec![format!("define {}i32 @cel_native_checkpoint_{index}(ptr %inputs, ptr %outputs, ptr %fuel) {{",if cfg!(windows){"dllexport "}else{""}),"entry:".into()];let mut args=Vec::new();
  for(i,shape)in body.signature.parameters.iter().enumerate(){let t=ty(shape)?;
   lines.extend([format!("  %slot{i} = getelementptr ptr, ptr %inputs, i64 {i}"),format!("  %input{i} = load ptr, ptr %slot{i}, align 8")]);
   if matches!(shape,ValueShape::Bool){
    lines.extend([
     format!("  %raw{i} = load i8, ptr %input{i}, align 1"),
     format!("  %valid_bool{i} = icmp ule i8 %raw{i}, 1"),
     format!("  br i1 %valid_bool{i}, label %bool_ok{i}, label %failure"),
     format!("bool_ok{i}:"),
     format!("  %value{i} = trunc i8 %raw{i} to i1"),
    ]);
   }else{
    lines.push(format!("  %value{i} = load {t}, ptr %input{i}, align 1"));
   }
   args.push(format!("{t} %value{i}"));
  }
  args.push("ptr %fuel".into());let result=return_ty(body)?;lines.push(format!("  %result = call {result} @{}({})",symbol(&body.name)?,args.join(", ")));
  lines.extend([format!("  %ok = extractvalue {result} %result, 0"),"  br i1 %ok, label %success, label %failure".into(),"success:".into()]);
  for(i,shape)in body.captures.iter().enumerate(){let t=ty(shape)?;
   lines.extend([format!("  %outslot{i} = getelementptr ptr, ptr %outputs, i64 {i}"),format!("  %out{i} = load ptr, ptr %outslot{i}, align 8"),format!("  %reply{i} = extractvalue {result} %result, {}",i+1)]);
   if matches!(shape,ValueShape::Bool){
    lines.extend([
     format!("  %reply_b{i} = zext i1 %reply{i} to i8"),
     format!("  store i8 %reply_b{i}, ptr %out{i}, align 1"),
    ]);
   }else{
    lines.push(format!("  store {t} %reply{i}, ptr %out{i}, align 1"));
   }
  }
  lines.extend(["  ret i32 0".into(),"failure:".into(),"  ret i32 1".into(),"}".into()]);ir.push_str(&lines.join("\n"));ir.push('\n');
 }
 Ok(Module{ir,checkpoints,owned_host_ops})
}
