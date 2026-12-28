//! Restricted async/await lowering into an explicit stackless state graph.
//! This compiler plan is NOT executable native guest lowering yet.
use std::collections::{HashMap,HashSet};
use sha2::{Digest,Sha256};
use celc_parser::{Expr,Function,Statement,Type,Pattern};
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error(pub String);
type Result<T>=std::result::Result<T,Error>;
fn fail<T>(message:impl Into<String>)->Result<T>{Err(Error(message.into()))}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum FrameType{I64,U64,Bool,String}
impl FrameType{
 fn from_type(ty:&Type)->Result<Self>{
  if !ty.arguments.is_empty(){return fail("generic frame type not supported");}
  match ty.name.as_str(){
   "i64"=>Ok(Self::I64),"u64"=>Ok(Self::U64),"bool"=>Ok(Self::Bool),
   "String"=>Ok(Self::String),
   _=>fail(format!("unsupported frame type: {}",ty.name)),
  }
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct FrameSlot{
 pub id:u32,pub name:String,pub ty:FrameType,pub introduced_in:u32,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AwaitSite{
 pub callee:String,pub arguments:Vec<Expr>,
 pub result_slot:Option<u32>,pub ordinal:u32,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ResumeState{
 pub id:u32,pub statements:Vec<Statement>,pub wait:Option<AwaitSite>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ContinuationPlan{
 pub function:String,pub result:Option<FrameType>,
 pub parameter_count:usize,
 pub slots:Vec<FrameSlot>,pub states:Vec<ResumeState>,
}
fn has_await(value:&Expr)->bool{
 match value{
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
   celc_parser::comprehension::children(value).into_iter().any(has_await),
  Expr::Unary{operator,operand}=>operator=="await"||has_await(operand),
  Expr::Binary{left,right,..}=>has_await(left)||has_await(right),
  Expr::Call{callee,arguments}=>has_await(callee)||arguments.iter().any(has_await),
  Expr::Field{base,..}|Expr::Group(base)=>has_await(base),
  Expr::Record{fields,..}=>fields.iter().any(|(_,value)|has_await(value)),
  Expr::Array(values)=>values.iter().any(has_await),
  Expr::Index{base,index}=>has_await(base)||has_await(index),
  Expr::Slice{base,start,end}=>has_await(base)||
   start.iter().chain(end).any(|bound|has_await(bound)),
  Expr::Typed{expression,..}=>has_await(expression),
  Expr::Case{scrutinee,arms}=>has_await(scrutinee)||arms.iter().any(|arm|arm.body.iter().any(contains_await)),
  Expr::Try(t)=>t.body.iter().any(contains_await)
   ||t.of_matcher.as_ref().is_some_and(|(_,e)|has_await(e))
   ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|has_await(e))
   ||t.after_body.iter().any(contains_await),
  _=>false,
 }
}
fn contains_await(statement:&Statement)->bool{
 match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>has_await(value),
  Statement::Return(Some(v))=>has_await(v),
  Statement::Return(None)=>false,
  Statement::Block(body)=>body.iter().any(contains_await),
  Statement::If{condition,then_body,else_body}=>has_await(condition)||
   then_body.iter().any(contains_await)||else_body.iter().any(contains_await),
  Statement::While{condition,body}=>has_await(condition)||
   body.iter().any(contains_await),
  Statement::For{iterable,body,..}=>has_await(iterable)||body.iter().any(contains_await),
  Statement::Break|Statement::Continue=>false,
  Statement::Match{scrutinee,arms}=>has_await(scrutinee)||
   arms.iter().any(|arm|arm.body.iter().any(contains_await)),
 }
}
fn scalar_expr_profile(expr:&Expr)->Result<()>{
 match expr{
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
   fail("Map/Binary/comprehensions require synchronous collection MIR"),
  Expr::Array(values)=>{
   for value in values{scalar_expr_profile(value)?;}
   fail("async continuations do not support array/slice values")
  }
  Expr::Index{base,index}=>{
   scalar_expr_profile(base)?;scalar_expr_profile(index)?;
   fail("async continuations do not support array/string indexing")
  }
  Expr::Slice{base,start,end}=>{
   scalar_expr_profile(base)?;
   for bound in start.iter().chain(end){scalar_expr_profile(bound)?;}
   fail("async continuations do not support array/string slicing")
  }
  Expr::Record{fields,..}=>{
   for (_,value) in fields{scalar_expr_profile(value)?;}
   fail("async continuations do not support struct/enum values")
  }
  Expr::Variable(name) if name.contains("::")=>
   fail("async continuations do not support qualified enum variants"),
  Expr::Unary{operand,..}|Expr::Group(operand)|Expr::Field{base:operand,..}|Expr::Typed{expression:operand,..}=>
   scalar_expr_profile(operand),
  Expr::Try(_)=>fail("try/catch/after requires the managed async MIR backend"),
  Expr::Case{scrutinee,arms}=>{
   scalar_expr_profile(scrutinee)?;
   for arm in arms{
    if matches!(&arm.pattern,Pattern::Variant{name,..} if name.contains("::")){
     return fail("async continuations do not support qualified enum patterns");
    }
    scalar_body_profile(&arm.body)?;
   }
   Ok(())
  },
  Expr::Binary{left,right,..}=>{scalar_expr_profile(left)?;scalar_expr_profile(right)},
  Expr::Call{callee,arguments}=>{
   scalar_expr_profile(callee)?;
   for argument in arguments{scalar_expr_profile(argument)?;}
   Ok(())
  }
  _=>Ok(()),
 }
}
fn scalar_statement_profile(statement:&Statement)->Result<()>{
 match statement{
  Statement::Let{value,..}|Statement::Expr(value)|Statement::Return(Some(value))=>
   scalar_expr_profile(value),
  Statement::Block(body)=>scalar_body_profile(body),
  Statement::If{condition,then_body,else_body}=>{
   scalar_expr_profile(condition)?;scalar_body_profile(then_body)?;scalar_body_profile(else_body)
  }
  Statement::While{condition,body}=>{scalar_expr_profile(condition)?;scalar_body_profile(body)},
  Statement::For{..}=>fail("for traversal is not supported in async continuations"),
  Statement::Match{scrutinee,arms}=>{
   scalar_expr_profile(scrutinee)?;
   for arm in arms{
    if matches!(&arm.pattern,Pattern::Variant{name,..} if name.contains("::")){
     return fail("async continuations do not support qualified enum patterns");
    }
    scalar_body_profile(&arm.body)?;
   }
   Ok(())
  }
  _=>Ok(()),
 }
}
fn scalar_body_profile(body:&[Statement])->Result<()>{
 for statement in body{scalar_statement_profile(statement)?;}
 Ok(())
}
fn infer(expr:&Expr,known:&HashMap<String,FrameType>)->Result<FrameType>{
 match expr{
  Expr::Integer(_)=>Ok(FrameType::I64),
  Expr::UnsignedInteger(_)=>Ok(FrameType::U64),
  Expr::Boolean(_)=>Ok(FrameType::Bool),
  Expr::String(_)=>Ok(FrameType::String),
  Expr::Variable(name)=>known.get(name).copied().ok_or_else(||
   Error(format!("unknown frame local: {name}"))),
  Expr::Group(inner)=>infer(inner,known),
  _=>fail("async frame local needs explicit type"),
 }
}
fn await_target(expr:&Expr)->Result<(String,Vec<Expr>)>{
 let Expr::Unary{operator,operand}=expr else{return fail("expected await");};
 if operator!="await"{return fail("expected await");}
 let Expr::Call{callee,arguments}=operand.as_ref() else{
  return fail("await currently requires a call");
 };
 let Expr::Variable(name)=callee.as_ref() else{
  return fail("await callee must be a named function");
 };
 if arguments.iter().any(has_await){return fail("nested await not yet lowered");}
 Ok((name.clone(),arguments.clone()))
}
/// Top-level await points produce one state each. All live top-level scalar
/// locals are conservatively retained in the frame. Their lifetime must be
/// bound to the old CodeImage until the frame has reached a terminal state.
pub fn lower(function:&Function)->Result<ContinuationPlan>{
 if !function.is_async{return fail("expected async function/handler");}
 scalar_body_profile(&function.body)?;
 let result=function.output.as_ref().map(FrameType::from_type).transpose()?;
 let mut names=HashMap::new();
 let mut slots=Vec::new();
 for param in &function.params{
  if param.name=="state"||names.contains_key(&param.name){return fail("duplicate/reserved parameter");}
  let ty=FrameType::from_type(&param.ty)?;
  let id=u32::try_from(slots.len()+1).map_err(|_|Error("too many frame slots".into()))?;
  slots.push(FrameSlot{id,name:param.name.clone(),ty,introduced_in:0});
  names.insert(param.name.clone(),ty);
 }
 let mut states=Vec::new();
 let mut current=Vec::new();
 let mut ordinal=0u32;
 let mut returned=false;
 for statement in &function.body{
  if returned{return fail("unreachable code after return");}
  let awaiting=match statement{
   Statement::Let{name,ty,value} if matches!(value,Expr::Unary{operator,..} if operator=="await")=>{
    let (callee,args)=await_target(value)?;
    if name=="state"||names.contains_key(name){return fail("duplicate/reserved frame local");}
    let Some(ty)=ty else{return fail("await binding requires explicit type");};
    let ty=FrameType::from_type(ty)?;
    let next=ordinal.checked_add(1).ok_or_else(||Error("await site overflow".into()))?;
    let id=u32::try_from(slots.len()+1).map_err(|_|Error("too many frame slots".into()))?;
    slots.push(FrameSlot{id,name:name.clone(),ty,introduced_in:next});
    names.insert(name.clone(),ty);
    Some((callee,args,Some(id)))
   }
   Statement::Expr(value) if matches!(value,Expr::Unary{operator,..} if operator=="await")=>{
    let (callee,args)=await_target(value)?;
    Some((callee,args,None))
   }
   _=>None,
  };
  if let Some((callee,arguments,result_slot))=awaiting{
   ordinal=ordinal.checked_add(1).ok_or_else(||Error("await site overflow".into()))?;
   states.push(ResumeState{id:ordinal-1,
    statements:std::mem::take(&mut current),
    wait:Some(AwaitSite{callee,arguments,result_slot,ordinal})});
   continue;
  }
  if contains_await(statement){
   return fail("nested await in control flow/return/expression requires future CFG lowering");
  }
  if let Statement::Let{name,ty,value}=statement{
   if name=="state"||names.contains_key(name){return fail("duplicate/reserved frame local");}
   let kind=match ty{
    Some(ty)=>FrameType::from_type(ty)?,
    None=>infer(value,&names)?,
   };
   let id=u32::try_from(slots.len()+1).map_err(|_|Error("too many frame slots".into()))?;
   slots.push(FrameSlot{id,name:name.clone(),ty:kind,introduced_in:ordinal});
   names.insert(name.clone(),kind);
  }
  if matches!(statement,Statement::Return(_)){returned=true;}
  current.push(statement.clone());
 }
 states.push(ResumeState{id:ordinal,statements:current,wait:None});
 if result.is_some()&&!returned{
  return fail("async function with a value return type requires an explicit final top-level return");
 }
 let plan=ContinuationPlan{function:function.name.clone(),result,
  parameter_count:function.params.len(),slots,states};
 verify(&plan)?;
 Ok(plan)
}
pub fn verify(plan:&ContinuationPlan)->Result<()>{
 if plan.states.is_empty(){return fail("empty continuation");}
 if plan.parameter_count>plan.slots.len(){return fail("invalid parameter frame size");}
 let mut slot_ids=HashSet::new();
 for slot in &plan.slots{
  if slot.id==0||!slot_ids.insert(slot.id){return fail("duplicate frame slot");}
  if slot.introduced_in as usize>=plan.states.len(){
   return fail("invalid frame slot state");
  }
 }
 for (i,state) in plan.states.iter().enumerate(){
  scalar_body_profile(&state.statements)?;
  if state.id as usize!=i{return fail("noncanonical resume order");}
  match &state.wait{
   Some(site)=>{
    for argument in &site.arguments{scalar_expr_profile(argument)?;}
    if i+1>=plan.states.len()||site.ordinal!=state.id+1{
     return fail("await site must resume in next state");
    }
    if let Some(id)=site.result_slot{
     if !slot_ids.contains(&id){return fail("unknown await result slot");}
    }
   }
   None if i+1!=plan.states.len()=>return fail("only final state can terminate"),
   None=>{},
  }
 }
 Ok(())
}
/// Stable compiler-independent identity of a source ContinuationPlan.
///
/// All syntax uses fixed tags, length-prefixed UTF-8 strings and LE integers.
/// This is intentionally NOT derived from Rust Debug formatting, struct
/// memory layout or HashMap iteration order. It is a version-confusion guard,
/// not a package authentication signature.
pub fn fingerprint(plan:&ContinuationPlan)->Result<[u8;32]>{
 verify(plan)?;
 fn u32word(hash:&mut Sha256,value:u32){hash.update(value.to_le_bytes());}
 fn count(hash:&mut Sha256,n:usize)->Result<()>{
  u32word(hash,u32::try_from(n).map_err(|_|Error("plan collection size overflow".into()))?);
  Ok(())
 }
 fn name(hash:&mut Sha256,value:&str)->Result<()>{
  count(hash,value.len())?;hash.update(value.as_bytes());Ok(())
 }
 fn frame_ty(hash:&mut Sha256,ty:FrameType){
  hash.update([match ty{
   FrameType::I64=>1,FrameType::U64=>2,
   FrameType::Bool=>3,FrameType::String=>4,
  }]);
 }
 fn type_tag(hash:&mut Sha256,ty:&Type,depth:usize)->Result<()>{
  let _ = depth;
  name(hash,&ty.name)?;
  count(hash,ty.arguments.len())?;
  for arg in &ty.arguments{type_tag(hash,arg,depth+1)?;}
  Ok(())
 }
 fn expression(hash:&mut Sha256,e:&Expr,depth:usize)->Result<()>{
  let _ = depth;
  match e{
   Expr::Case{scrutinee,arms}=>{
    hash.update([15]);
    statements(hash,&[Statement::Match{scrutinee:scrutinee.as_ref().clone(),arms:arms.clone()}],depth+1)?;
   }
   Expr::Try(t)=>{
    hash.update([20]);
    statements(hash,&t.body,depth+1)?;
    hash.update([u8::from(t.of_matcher.is_some())]);
    if let Some((s,e))=&t.of_matcher{name(hash,s)?;expression(hash,e,depth+1)?;}
    hash.update([u8::from(t.catch_matcher.is_some())]);
    if let Some((s,ht,e))=&t.catch_matcher{name(hash,s)?;hash.update([u8::from(*ht)]);expression(hash,e,depth+1)?;}
    statements(hash,&t.after_body,depth+1)?;
   }
   Expr::Typed{..}=>return fail("unexpanded nominal specialization in continuation"),
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    return fail("collection comprehensions cannot enter continuation fingerprints"),
   Expr::Integer(n)=>{hash.update([1]);hash.update(n.to_le_bytes());}
   Expr::UnsignedInteger(n)=>{hash.update([10]);hash.update(n.to_le_bytes());}
   Expr::Boolean(n)=>{hash.update([2,u8::from(*n)]);}
   Expr::String(value)=>{hash.update([3]);name(hash,value)?;}
   Expr::Atom(value)=>{hash.update([16]);name(hash,value)?;}
   Expr::Float(value)=>{hash.update([17]);name(hash,value)?;}
   Expr::WideInteger(value)=>{hash.update([18]);hash.update(value.to_le_bytes());}
   Expr::Char(value)=>{hash.update([19]);hash.update(u32::from(*value).to_le_bytes());}
   Expr::Variable(value)=>{hash.update([4]);name(hash,value)?;}
   Expr::Unary{operator,operand}=>{
    hash.update([5]);name(hash,operator)?;
    expression(hash,operand,depth+1)?;
   }
   Expr::Binary{operator,left,right}=>{
    hash.update([6]);name(hash,operator)?;
    expression(hash,left,depth+1)?;
    expression(hash,right,depth+1)?;
   }
   Expr::Call{callee,arguments}=>{
    hash.update([7]);expression(hash,callee,depth+1)?;
    count(hash,arguments.len())?;
    for arg in arguments{expression(hash,arg,depth+1)?;}
   }
   Expr::Field{base,name:field}=>{
    hash.update([8]);expression(hash,base,depth+1)?;
    name(hash,field)?;
   }
   Expr::Group(value)=>{
    hash.update([9]);expression(hash,value,depth+1)?;
   }
   Expr::Record{name:record,fields}=>{
    hash.update([11]);name(hash,record)?;count(hash,fields.len())?;
    for (field,value) in fields{
     name(hash,field)?;expression(hash,value,depth+1)?;
    }
   }
   Expr::Array(values)=>{
    hash.update([12]);count(hash,values.len())?;
    for value in values{expression(hash,value,depth+1)?;}
   }
   Expr::Index{base,index}=>{
    hash.update([13]);expression(hash,base,depth+1)?;
    expression(hash,index,depth+1)?;
   }
   Expr::Slice{base,start,end}=>{
    hash.update([14]);expression(hash,base,depth+1)?;
    for bound in [start,end]{
     hash.update([u8::from(bound.is_some())]);
     if let Some(bound)=bound{expression(hash,bound,depth+1)?;}
    }
   }
  }
  Ok(())
 }
 fn statements(hash:&mut Sha256,body:&[Statement],depth:usize)->Result<()>{
  let _ = depth;
  count(hash,body.len())?;
  for statement in body{
   match statement{
    Statement::Let{name:local,ty,value}=>{
     hash.update([1]);name(hash,local)?;
     if let Some(ty)=ty{hash.update([1]);type_tag(hash,ty,depth+1)?;}
     else{hash.update([0]);}
     expression(hash,value,depth+1)?;
    }
    Statement::Return(Some(value))=>{
     hash.update([2]);expression(hash,value,depth+1)?;
    }
    Statement::Return(None)=>hash.update([3]),
    Statement::Expr(value)=>{
     hash.update([4]);expression(hash,value,depth+1)?;
    }
    Statement::Block(body)=>{
     hash.update([5]);statements(hash,body,depth+1)?;
    }
    Statement::If{condition,then_body,else_body}=>{
     hash.update([6]);expression(hash,condition,depth+1)?;
     statements(hash,then_body,depth+1)?;
     statements(hash,else_body,depth+1)?;
    }
    Statement::While{condition,body}=>{
     hash.update([7]);expression(hash,condition,depth+1)?;
     statements(hash,body,depth+1)?;
    }
    Statement::For{name:binding,iterable,body}=>{
     hash.update([11]);name(hash,binding)?;
     expression(hash,iterable,depth+1)?;statements(hash,body,depth+1)?;
    }
    Statement::Break=>hash.update([9]),
    Statement::Continue=>hash.update([10]),
    Statement::Match{scrutinee,arms}=>{
     hash.update([8]);expression(hash,scrutinee,depth+1)?;
     count(hash,arms.len())?;
     for arm in arms{
      match &arm.pattern{
       Pattern::Wildcard=>hash.update([1]),
       Pattern::Bool(value)=>hash.update([2,u8::from(*value)]),
       Pattern::Atom(value)=>{hash.update([6]);name(hash,value)?;}
       Pattern::Integer(value)=>{
        hash.update([3]);hash.update(value.to_le_bytes());
       }
       Pattern::UnsignedInteger(value)=>{
        hash.update([5]);hash.update(value.to_le_bytes());
       }
       Pattern::Variant{name:variant,binding}=>{
        // Patterns form part of the continuation schema. Include both
        // constructor and binding spelling to avoid frame reuse after
        // source changes that alter local variable references.
        hash.update([4]);name(hash,variant)?;
        match binding{
         None=>hash.update([0]),
         Some(var)=>{hash.update([1]);name(hash,var)?;}
        }
       }
      }
      statements(hash,&arm.body,depth+1)?;
     }
    }
   }
  }
  Ok(())
 }
 let mut hash=Sha256::new();
 hash.update(b"CEL-SOURCE-CONTINUATION-v1\0");
 name(&mut hash,&plan.function)?;
 match plan.result{
  Some(ty)=>{hash.update([1]);frame_ty(&mut hash,ty);}
  None=>hash.update([0]),
 }
 count(&mut hash,plan.parameter_count)?;
 count(&mut hash,plan.slots.len())?;
 for slot in &plan.slots{
  u32word(&mut hash,slot.id);
  name(&mut hash,&slot.name)?;
  frame_ty(&mut hash,slot.ty);
  u32word(&mut hash,slot.introduced_in);
 }
 count(&mut hash,plan.states.len())?;
 for state in &plan.states{
  u32word(&mut hash,state.id);
  statements(&mut hash,&state.statements,0)?;
  match &state.wait{
   None=>hash.update([0]),
   Some(wait)=>{
    hash.update([1]);
    name(&mut hash,&wait.callee)?;
    count(&mut hash,wait.arguments.len())?;
    for expr in &wait.arguments{expression(&mut hash,expr,0)?;}
    match wait.result_slot{
     Some(slot)=>{hash.update([1]);u32word(&mut hash,slot);}
     None=>hash.update([0]),
    }
    u32word(&mut hash,wait.ordinal);
   }
  }
 }
 Ok(hash.finalize().into())
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::{parse,Item};
 #[test]
 fn async_profile_rejects_records_and_qualified_enum_values(){
  for source in [
   "async run() -> value=Wrap{first:0,second:Inner{value:await fetch()}}.",
   "async run() -> await send(Wrap{value:7}).",
   "async run() -> Choice::Empty.",
   "async run(value:i64) -> case value of Choice::Empty -> begin return end; _ -> begin return end end.",
  ]{
   let ast=parse(source).unwrap();
   let Item::Function(function)=&ast.items[0] else{panic!("async function")};
   assert!(lower(function).is_err(),"unsupported aggregate admitted: {source}");
  }
  let ast=parse("async run() -> value=Outer{field:Inner{field:await fetch()}}.").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("async function")};
  assert!(contains_await(&function.body[0]),"record fields must be searched for await");
 }
 #[test]
 fn async_array_slice_profile_rejects_values_and_detects_nested_await(){
  for expression in ["[]","[1,2]","values[0]","values[..]","\"abc\"[1..2]"]{
   let source=format!("async run() -> value={expression}.");
   let ast=parse(&source).unwrap();
   let Item::Function(function)=&ast.items[0] else{panic!("async function")};
   assert!(lower(function).is_err(),"unsupported sequence admitted: {source}");
  }
  for expression in [
   "[0,await get()]","values[await index()]","(await data())[0]",
   "values[await low()..high]","values[low..await high()]","(await data())[..]",
  ]{
   let source=format!("async run() -> value={expression}.");
   let ast=parse(&source).unwrap();
   let Item::Function(function)=&ast.items[0] else{panic!("async function")};
   assert!(contains_await(&function.body[0]),"hidden sequence await: {source}");
   assert!(lower(function).is_err(),"unsupported sequence admitted: {source}");
  }
  let ast=parse("async text():String -> return \"legacy\".").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("async function")};
  assert!(lower(function).is_ok(),"existing source-level String frame remains supported");
 }
 #[test]
 fn splits_async_into_resume_sites(){
  let ast=parse("async work(id:i64):i64 -> n:i64 = await fetch(id), x:i64=n, await flush(x), return x .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let plan=lower(f).unwrap();
  assert_eq!(plan.states.len(),3);
  assert_eq!(plan.states[0].wait.as_ref().unwrap().callee,"fetch");
  assert_eq!(plan.states[1].wait.as_ref().unwrap().callee,"flush");
  verify(&plan).unwrap();
 }
 #[test]
 fn source_plan_fingerprint_is_stable_and_detects_changed_effects(){
  let a=parse("async work(n:i64):i64 -> x:i64=await fetch(n), return x+1 .").unwrap();
  let b=parse("async work(n:i64):i64 -> x:i64=await fetch(n), return x+2 .").unwrap();
  let Item::Function(a)=&a.items[0] else{panic!();};
  let Item::Function(b)=&b.items[0] else{panic!();};
  let first=lower(a).unwrap();let second=lower(b).unwrap();
  assert_eq!(fingerprint(&first).unwrap(),fingerprint(&first).unwrap());
  assert_ne!(fingerprint(&first).unwrap(),fingerprint(&second).unwrap());
 }
 #[test]
 fn refuses_nested_suspension(){
  let ast=parse("async run():i64 -> if true  -> begin  await fetch()  end end,  return 0 .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  assert!(lower(f).is_err());
 }
}
