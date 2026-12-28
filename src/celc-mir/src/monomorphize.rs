//! Closed-world, deterministic specialization of generic functions.
//!
//! Unconstrained variables accept concrete types validated against the
//! declaration/layout registry, including Owned containers and nominal ADTs.
//! Scalar/Integer/Bool bounds remain explicit restrictions. Each instance is
//! checked by the ordinary HIR/ownership pipeline after substitution; this
//! pass introduces no erased values, implicit clones or ownership exemption.
//! Concrete async instances retain their suspension flag before VM lowering.
//! Nominal declarations and Actor instances share bounded closed-world
//! specialization. Static trait projections resolve before concrete layout;
//! cross-CodeImage generic ABIs remain separate.
use std::collections::{HashMap,HashSet,VecDeque};
use celc_parser::{Program,Item,Function,Statement,Expr,Type,TypeDecl,MatchArm,Pattern,ComprehensionOutput,Qualifier,VOID_TYPE};
use celc_parser::list_patterns::{self, LINKED_BUILD, LINKED_LIST};
#[path="nominal.rs"]
pub mod nominal;
#[path="heap.rs"]
pub mod heap;
#[path="nominal_infer.rs"]
mod nominal_infer;
#[path="list_literals.rs"]
mod list_literals;
#[path="sequence_patterns.rs"]
mod sequence_patterns;

#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Error(pub String);
pub(super) type Result<T>=std::result::Result<T,Error>;
pub(super) fn fail<T>(message:impl Into<String>)->Result<T>{Err(Error(message.into()))}

/// Validate ALL template signatures, including unused functions.
/// Delayed code generation is not permission to silently accept a
/// free, unbound or unsupported type parameter in a public ABI.
fn max_generic_type_depth()->usize{
 crate::sum_layout::max_type_depth()
}
// Callable layouts are materialized by the next compiler pass. Validate their
// full parameter/result trees here, while using a scalar placeholder solely
// for the pre-layout generic registry. HIR checks real environments afterward.
fn callable_placeholder(ty:&Type)->Type{
 if matches!(ty.name.as_str(),"Heap"|"Fn"|"Shared"|"ActorRef"|"MonitorRef"|"ChildRef"|"RemoteRef"|"RequestRef"|"RemoteMonitorRef"|"Ref"){return Type{name:"u64".into(),arguments:vec![]};}
 Type{name:ty.name.clone(),arguments:ty.arguments.iter().map(callable_placeholder).collect()}
}
fn validate_concrete_callable(ty:&Type,definitions:&[TypeDecl],traits:&crate::traits::Registry)->Result<()>{
 if nominal::has_types(definitions){return nominal::validate_layout(ty,definitions,traits);}
 fn check(t:&Type,definitions:&[TypeDecl],depth:usize)->Result<()>{
  if depth>max_generic_type_depth(){return fail("callable type nesting exceeds maximum depth");}
  if t.name=="Fn"&&t.arguments.is_empty(){return fail("Fn requires parameter types followed by a result");}
  if t.name=="Shared"&&t.arguments.len()!=1{return fail("Shared requires one payload type");}
  if t.name=="Heap"&&t.arguments.len()!=1{return fail("Heap requires one payload type");}
  for (index, child) in t.arguments.iter().enumerate() {
   let void_result = t.name == "Fn" && index + 1 == t.arguments.len()
    && child.name == VOID_TYPE && child.arguments.is_empty();
   if !(t.name == "Array" && index == 1 || void_result) { check(child, definitions, depth + 1)?; }
  }
  if matches!(t.name.as_str(),"Fn"|"Shared"){return Ok(());}
  let defs=definitions.iter().cloned().map(|mut d|{match &mut d{TypeDecl::Struct(s)=>for p in &mut s.fields{p.ty=callable_placeholder(&p.ty);},TypeDecl::Enum(e)=>for v in &mut e.variants{v.payload=v.payload.as_ref().map(callable_placeholder);}}d}).collect::<Vec<_>>();
  super::sum_layout::ValueShape::parse_with_defs(&callable_placeholder(t),&defs).map(|_|()).map_err(|e|Error(e.0))
 }check(ty,definitions,0)
}
fn validate_profile_type(
 ty:&Type,declared:&HashSet<String>,used:&mut HashSet<String>,definitions:&[TypeDecl],traits:&crate::traits::Registry
)->Result<()>{
 fn validate(ty:&Type,declared:&HashSet<String>,
  used:&mut HashSet<String>,definitions:&[TypeDecl],traits:&crate::traits::Registry,depth:usize
 )->Result<()>{
  if depth>max_generic_type_depth(){
   return fail("generic sum type exceeds maximum nesting depth");
  }
  if declared.contains(&ty.name){
   if !ty.arguments.is_empty(){return fail("generic type variables cannot have arguments");}
   used.insert(ty.name.clone());return Ok(());
  }
  if crate::traits::projection(&ty.name).is_some_and(|(owner,_)|declared.contains(owner)){
   if !ty.arguments.is_empty(){return fail("associated types cannot have type arguments");}return Ok(());
  }
  if ty.name=="Fn"{
   if ty.arguments.is_empty(){return fail("Fn requires a return type");}
   for (i, arg) in ty.arguments.iter().enumerate() {
    if i + 1 == ty.arguments.len() && arg.name == VOID_TYPE && arg.arguments.is_empty() { continue; }
    validate(arg,declared,used,definitions,traits,depth+1)?;
   }
   return Ok(());
  }
  fn contains_variable(ty:&Type,declared:&HashSet<String>)->bool{
   declared.contains(&ty.name)||crate::traits::projection(&ty.name).is_some_and(|(owner,_)|declared.contains(owner))||ty.arguments.iter().any(|child|contains_variable(child,declared))
  }
  if !contains_variable(ty,declared){
   return validate_concrete_callable(ty,definitions,traits);
  }
  let count=match ty.name.as_str(){
   "Option"=>1,"Result"|"Map"=>2,
   "Slice"|"Vec"|"Shared"|"Heap"=>1,
   celc_parser::TUPLE_TYPE if ty.arguments.len()<=celc_parser::MAX_TUPLE_FIELDS=>ty.arguments.len(),
   "Array"=>{
    if ty.arguments.len()!=2||!ty.arguments[1].arguments.is_empty()||
      ty.arguments[1].name.parse::<usize>().is_err(){
     return fail("generic Array requires an element type and non-negative integer length");
    }
    return validate(&ty.arguments[0],declared,used,definitions,traits,depth+1);
   },
   _=>{if let Some(params)=nominal::parameters(&ty.name,definitions){params.len()}else if matches!(ty.name.as_str(),"ActorRef"|"MonitorRef"|"ChildRef"|"RemoteRef"|"RequestRef"){1}else{return fail("generic function signatures require a supported container or declared concrete type");}},
  };
  if ty.arguments.len()!=count{
   return fail("generic container has invalid type arity");
  }
  for arg in &ty.arguments{validate(arg,declared,used,definitions,traits,depth+1)?;}
  Ok(())
 }
 validate(ty,declared,used,definitions,traits,0)
}
/// Validate ALL template signatures, even templates not instantiated.
fn validate_template_signature(function:&Function,definitions:&[TypeDecl],traits:&crate::traits::Registry)->Result<()>{
 if function.type_bounds.len()!=function.type_params.len(){
  return fail("generic constraints must match declared type parameters");
 }
 for bound in &function.type_bounds{
  if !traits.valid_bound(bound.as_deref()){
   return fail(format!("unsupported built-in generic constraint: {bound:?}"));
  }
 }
 let mut declared=HashSet::new();
 for name in &function.type_params{
  if !symbol(name)||builtin_type_name(name)||name.starts_with("__cel_")&&!celc_parser::is_inferred_lambda_type(name)||
     !declared.insert(name.clone()){
   return fail(format!("invalid generic type parameter: {name}"));
  }
 }
 let mut used=HashSet::new();
 for parameter in &function.params{
  traits.validate_projections(&parameter.ty,&function.type_params,&function.type_bounds,None)?;
  validate_profile_type(&parameter.ty,&declared,&mut used,definitions,traits)?;
 }
 if let Some(result)=&function.output{
  traits.validate_projections(result,&function.type_params,&function.type_bounds,None)?;
  validate_profile_type(result,&declared,&mut used,definitions,traits)?;
 }
 fn mark(t:&Type,declared:&HashSet<String>,used:&mut HashSet<String>){if declared.contains(&t.name){used.insert(t.name.clone());}for a in &t.arguments{mark(a,declared,used);}}
 fn needed(t:&Type,declared:&HashSet<String>,used:&mut HashSet<String>){mark(t,declared,used);if let Some((owner,_))=crate::traits::projection(&t.name){if declared.contains(owner){used.insert(owner.into());}}for a in &t.arguments{needed(a,declared,used);}}
 for _ in 0..=function.type_params.len(){
  let before=used.len();
  for(param,bound)in function.type_params.iter().zip(&function.type_bounds){if used.contains(param){
   for c in bound.as_deref().map(celc_parser::bounds::parse).transpose().map_err(Error)?.unwrap_or_default(){for e in c.equalities{mark(&e.ty,&declared,&mut used);}}
  }}
  for p in &function.where_clause{
   let mut required=HashSet::new();needed(&p.ty,&declared,&mut required);
   if required.is_subset(&used){for c in celc_parser::bounds::parse(&p.bound).map_err(Error)?{for e in c.equalities{mark(&e.ty,&declared,&mut used);}}}
  }
  if before==used.len(){break;}
 }
 for generic in &function.type_params{
  if !used.contains(generic){
   return fail(format!(
    "generic parameter {generic} must appear in arguments or the return type"
   ));
  }
 }
 Ok(())
}
fn max_specializations()->Result<usize>{
 celc_parser::value_limits::max_specializations().map_err(Error)
}
const PREFIX:&str="__cel_mono_";
fn scalar(name:&str)->bool{matches!(name,"i64"|"u64"|"i128"|"u128"|"bool"|"char"|"f32"|"f64")||celc_parser::narrow::NarrowInt::from_name(name).is_some()}
pub(super) fn builtin_type_name(name:&str)->bool{
 scalar(name)||matches!(name,"Heap"|"Shared"|"Fn"|VOID_TYPE|"String"|"string"|"Text"|"Option"|"Result"|"Array"|"Slice"|"Vec"|"Map"|"Binary"|"Json")
}
/// An `Owned<T>` equality must compare logical payloads, not the process-local
/// handle. Recognise a concrete single-parameter Owned descriptor so the
/// expression can be handed to the existing typed pattern-equality pipeline;
/// the nominal pass then lowers it to a hashed carrier comparison before HIR
/// checks the specialized program. Any comparison this does not cover still
/// hits HIR's `UnsupportedAggregateEquality` rather than comparing handles.
fn owned_comparison_type(name:&str)->Option<Type>{
 if matches!(name,"__cel_proc_Pid"|"__cel_proc_MonitorRef"|"__cel_proc_TimerRef"|"Ref"){
  return Some(Type{name:name.into(),arguments:Vec::new()});
 }
 if !name.starts_with("Owned<")||!name.ends_with('>'){return None;}
 let ty=concrete(name).ok()?;
 (ty.name=="Owned"&&ty.arguments.len()==1).then_some(ty)
}
pub(super) fn bound_allows(bound:Option<&str>,kind:&str)->bool{
 match bound{
  None=>concrete(kind).is_ok(),
  Some("Scalar")=>scalar(kind),
  Some("Integer")=>matches!(kind,"i64"|"u64"|"i128"|"u128")||celc_parser::narrow::NarrowInt::from_name(kind).is_some(),
  Some("Bool")=>kind=="bool",
  _=>false,
 }
}
// This is a lossless internal descriptor, not authorization of a nominal
// type. Concrete names (including linked __cel_type_ identities) stay
// intact; the HIR declaration registry validates their existence/layout.
pub(super) fn type_name(ty:&Type)->Result<String>{
 fn canonical(ty:&Type,depth:usize)->Result<String>{
  if depth>max_generic_type_depth(){
   return fail("concrete generic type exceeds maximum depth");
  }
  match (ty.name.as_str(),ty.arguments.as_slice()){
   (name,[]) if scalar(name)=>Ok(name.into()),
   ("String"|"string"|"Text",[])=>Ok("String".into()),
   ("Binary",[])=>Ok("Binary".into()),
   ("Json",[])=>Ok("Json".into()),
   (VOID_TYPE,[]) if depth==0=>Ok(VOID_TYPE.into()),
   ("Fn",args) if !args.is_empty()=>Ok(format!("Fn<{}>",args.iter().enumerate().map(|(index,t)|
    if index+1==args.len()&&t.name==VOID_TYPE&&t.arguments.is_empty(){Ok(VOID_TYPE.into())}
    else{canonical(t,depth+1)}).collect::<Result<Vec<String>>>()?.join(","))),
   ("Option",[value])=>Ok(format!(
    "Option<{}>",canonical(value,depth+1)?
   )),
   ("Result",[ok,err])=>Ok(format!(
    "Result<{},{}>",canonical(ok,depth+1)?,canonical(err,depth+1)?
   )),
   ("Array",[element,length]) if length.arguments.is_empty()=>{
    let length=length.name.parse::<usize>().map_err(|_|Error("invalid array length".into()))?;
    if length>isize::MAX as usize{return fail("array length overflow");}
    Ok(format!("Array<{};{length}>",canonical(element,depth+1)?))
   },
   ("Slice",[element])=>Ok(format!("Slice<{}>",canonical(element,depth+1)?)),
   ("Vec",[element])=>Ok(format!("Vec<{}>",canonical(element,depth+1)?)),
   ("Heap",[element])=>Ok(format!("Heap<{}>",canonical(element,depth+1)?)),
   ("Shared",[element])=>Ok(format!("Shared<{}>",canonical(element,depth+1)?)),
   ("Map",[key,value])=>Ok(format!("Map<{},{}>",canonical(key,depth+1)?,canonical(value,depth+1)?)),
   (name,args) if !args.is_empty()&&!builtin_type_name(name)&&symbol(name)=>Ok(format!("{name}<{}>",args.iter().map(|t|canonical(t,depth+1)).collect::<Result<Vec<_>>>()?.join(","))),
   (name,[]) if crate::traits::projection(name).is_some()=>Ok(name.into()),
   (name,[]) if !builtin_type_name(name)&&
    name.chars().all(|c|c.is_alphanumeric()||c=='_')&&!name.is_empty()=>Ok(name.into()),
   _=>fail(format!("invalid concrete generic type {}",ty.name)),
  }
 }
 let max_name=celc_parser::value_limits::max_wire_descriptor_bytes().unwrap_or(celc_parser::value_limits::DEFAULT_MAX_WIRE_DESCRIPTOR_BYTES);
 let name=canonical(ty,0)?;
 if name.len()>max_name{return fail("concrete generic type descriptor too long");}Ok(name)
}
pub(super) fn typ(name:&str)->Type{Type{name:name.into(),arguments:Vec::new()}}
/// Parse our own canonical type spellings, including nested Result
/// commas. This is NOT the source lexer/parser: it receives only
/// internal signatures produced by type_name().
pub(super) fn concrete(name:&str)->Result<Type>{
 let max_name=celc_parser::value_limits::max_wire_descriptor_bytes().unwrap_or(celc_parser::value_limits::DEFAULT_MAX_WIRE_DESCRIPTOR_BYTES);
 if name.len()>max_name{
  return fail("concrete generic type descriptor too long");
 }
 fn parse(name:&str,depth:usize)->Result<Type>{
  if depth>max_generic_type_depth(){
   return fail("concrete generic type exceeds maximum depth");
  }
  if scalar(name)||crate::traits::projection(name).is_some(){return Ok(typ(name));}
  if matches!(name,"String"|"Binary"|"Json")||depth==0&&name==VOID_TYPE{return Ok(typ(name));}
  if let Some(inner)=name.strip_prefix("Fn<").and_then(|s|s.strip_suffix('>')){
   let mut nesting=0usize;let mut start=0usize;let mut args=vec![];
   for(i,c)in inner.char_indices(){match c{'<'=>nesting+=1,'>'=>{nesting=nesting.checked_sub(1).ok_or_else(||Error("unbalanced Fn descriptor".into()))?;},',' if nesting==0=>{args.push(&inner[start..i]);start=i+1;},_=>{}}}
   if nesting!=0{return fail("unbalanced Fn descriptor");}args.push(&inner[start..]);
   let count=args.len();
   return Ok(Type{name:"Fn".into(),arguments:args.into_iter().enumerate().map(|(index,arg)|
    if index+1==count&&arg==VOID_TYPE{Ok(typ(VOID_TYPE))}else{parse(arg,depth+1)}).collect::<Result<_>>()?});
  }
  if let Some(inner)=name.strip_prefix("Array<").and_then(|s|s.strip_suffix('>')){
   let (element,length)=inner.rsplit_once(';').ok_or_else(||Error("Array descriptor requires a length".into()))?;
   let length=length.parse::<usize>().map_err(|_|Error("invalid array length".into()))?;
   if length>isize::MAX as usize{return fail("array length overflow");}
   return Ok(Type{name:"Array".into(),arguments:vec![parse(element,depth+1)?,typ(&length.to_string())]});
  }
  if let Some(inner)=name.strip_prefix("Slice<").and_then(|s|s.strip_suffix('>')){
   return Ok(Type{name:"Slice".into(),arguments:vec![parse(inner,depth+1)?]});
  }
  if let Some(inner)=name.strip_prefix("Vec<").and_then(|s|s.strip_suffix('>')){
   return Ok(Type{name:"Vec".into(),arguments:vec![parse(inner,depth+1)?]});
  }
  if let Some(inner)=name.strip_prefix("Heap<").and_then(|s|s.strip_suffix('>')){return Ok(Type{name:"Heap".into(),arguments:vec![parse(inner,depth+1)?]});}
  if let Some(inner)=name.strip_prefix("Shared<").and_then(|s|s.strip_suffix('>')){return Ok(Type{name:"Shared".into(),arguments:vec![parse(inner,depth+1)?]});}
  if !matches!(name,VOID_TYPE|"String"|"Option"|"Result"|"Array"|"Slice"|"Vec"|"Map"|"Binary")&&
     !name.is_empty()&&name.chars().all(|c|c.is_alphanumeric()||c=='_'){
   return Ok(typ(name));
  }
  if let Some(inner)=name.strip_prefix("Option<")
    .and_then(|s|s.strip_suffix('>')){
   let child=parse(inner,depth+1)?;
   return Ok(Type{name:"Option".into(),arguments:vec![child]});
  }
  let pair=if name.starts_with("Map<"){Some("Map")}else if name.starts_with("Result<"){Some("Result")}else{None};
  if let Some(family)=pair{
   let inner=name.strip_prefix(format!("{family}<").as_str()).and_then(|s|s.strip_suffix('>'))
    .ok_or_else(||Error("invalid pair type descriptor".into()))?;
   let mut nesting=0usize;
   let mut separator=None;
   for (i,c) in inner.char_indices(){
    match c{
     '<'=>nesting+=1,
     '>'=>nesting=nesting.checked_sub(1).ok_or_else(||
      Error("unbalanced Result generic descriptor".into())
     )?,
     ',' if nesting==0
      && separator.replace(i).is_some()=> {
       return fail("Result must have exactly two type arguments");
      }
     _=>{},
    }
   }
   if nesting!=0{return fail("unbalanced Result generic descriptor");}
   let i=separator.ok_or_else(||
    Error("Result descriptor requires two types".into())
   )?;
   return Ok(Type{
    name:family.into(),
    arguments:vec![parse(&inner[..i],depth+1)?,
                   parse(&inner[i+1..],depth+1)?],
   });
  }
  if let Some((owner,inner))=name.split_once('<').and_then(|(a,b)|b.strip_suffix('>').map(|b|(a,b))){
   if symbol(owner)&&!builtin_type_name(owner){let mut nesting=0usize;let mut start=0usize;let mut args=Vec::new();
    for(i,c)in inner.char_indices(){match c{'<'=>nesting+=1,'>'=>nesting=nesting.checked_sub(1).ok_or_else(||Error("unbalanced nominal descriptor".into()))?,',' if nesting==0=>{args.push(parse(&inner[start..i],depth+1)?);start=i+1;},_=>{}}}
    if nesting!=0{return fail("unbalanced nominal descriptor");}args.push(parse(&inner[start..],depth+1)?);return Ok(Type{name:owner.into(),arguments:args});
   }
  }
  fail(format!("invalid concrete generic type {name}"))
 }
 let parsed=parse(name,0)?;
 if type_name(&parsed)?!=name{
  return fail("noncanonical generic type descriptor");
 }
 Ok(parsed)
}
pub(super) fn symbol(name:&str)->bool{
 let mut chars=name.bytes();
 chars.next().is_some_and(|c|c.is_ascii_alphabetic()||c==b'_')&&
 chars.all(|c|c.is_ascii_alphanumeric()||c==b'_')
}
pub(super) fn substitute(ty:&Type,bindings:&HashMap<String,String>)->Result<Type>{
 if let Some(bound)=bindings.get(&ty.name){
  if !ty.arguments.is_empty(){return fail("generic type variable cannot have arguments");}
  return concrete(bound);
 }
 let arguments=ty.arguments.iter().enumerate().map(|(index,argument)|{
  if ty.name=="Array"&&index==1{Ok(argument.clone())}else{substitute(argument,bindings)}
 })
  .collect::<Result<Vec<_>>>()?;
 let output=Type{name:ty.name.clone(),arguments};
 type_name(&output)?; // never leak an unresolved type variable into native ABI
 Ok(output)
}
/// Substitute only completely resolved hints; a free T must never be
/// mistaken for a concrete nominal type (even if a declaration is named T).
pub(super) fn resolved_hint(ty:&Type,variables:&HashSet<String>,bindings:&HashMap<String,String>)->Option<String>{
 fn unresolved(ty:&Type,variables:&HashSet<String>,bindings:&HashMap<String,String>)->bool{
  if crate::traits::projection(&ty.name).is_some(){return !bindings.contains_key(&ty.name);}
  variables.contains(&ty.name)&&!bindings.contains_key(&ty.name)||
   ty.arguments.iter().any(|child|unresolved(child,variables,bindings))
 }
 if unresolved(ty,variables,bindings){return None;}
 substitute(ty,bindings).ok().and_then(|ty|type_name(&ty).ok())
}
fn specialization_component(kind:&str)->String{
 if scalar(kind){return kind.to_owned();}
 // Keep existing scalar symbols stable while encoding every other complete
 // descriptor losslessly into ASCII. Nominal names and constructor trees
 // cannot collide through underscores, punctuation or component boundaries.
 let mut encoded=format!("t{}_",kind.len());
 const HEX:&[u8;16]=b"0123456789abcdef";
 for byte in kind.bytes(){encoded.push(HEX[(byte>>4) as usize] as char);encoded.push(HEX[(byte&15) as usize] as char);}
 encoded
}
/// Bind complete concrete type trees without erasing nominal identity.
pub(super) fn bind_formal(
 formal:&Type,actual:&str,variables:&HashSet<String>,
 bindings:&mut HashMap<String,String>
)->Result<()>{
 if formal.arguments.is_empty()&&(variables.contains(&formal.name)||crate::traits::projection(&formal.name).is_some_and(|(owner,_)|variables.contains(owner))){
  concrete(actual)?;
  match bindings.get(&formal.name){
   Some(bound) if bound!=actual=>
    return fail(format!("conflicting inferred types for {}",formal.name)),
   _=>{bindings.insert(formal.name.clone(),actual.into());}
  }
  return Ok(());
 }
 let actual=concrete(actual)?;
 let formal_name=if matches!(formal.name.as_str(),"String"|"string"|"Text"){"String"}else{formal.name.as_str()};
 if formal_name!=actual.name||formal.arguments.len()!=actual.arguments.len(){
  return fail(format!("generic argument or return type mismatch: expected {}, got {}",formal_name,type_name(&actual)?));
 }
 for (a,b) in formal.arguments.iter().zip(actual.arguments.iter()){
  bind_formal(a,&type_name(b)?,variables,bindings)?;
 }
 Ok(())
}
/// Defer numeric and otherwise ambiguous tagged constructors until
/// the other parameters / result context bind their generic variables.
/// This is necessary for Some(Ok(7)), None() and Err(true), where
/// the default inference cannot know the entire containing sum type.
fn deferred_numeric_literal(expr:&Expr)->bool{
 if celc_parser::float::is_literal_expression(expr){return true;}
 if matches!(expr,Expr::WideInteger(_)){return true;}
 match expr{
  Expr::Integer(n)=>*n>=0,
  Expr::Group(inner)=>deferred_numeric_literal(inner),
  Expr::Variable(name) if name=="None"=>true,
  Expr::Array(values)=>values.is_empty()||values.iter().any(deferred_numeric_literal),
  Expr::MapLiteral(entries)=>entries.is_empty()||entries.iter().any(|(key,value)|
   deferred_numeric_literal(key)||deferred_numeric_literal(value)),
  Expr::Comprehension{output,..}=>match output{
   ComprehensionOutput::List(head)=>deferred_numeric_literal(head),
   ComprehensionOutput::Map{key,value}=>deferred_numeric_literal(key)||deferred_numeric_literal(value),
   ComprehensionOutput::Binary(_)=>false,
  },
  Expr::Call{callee,arguments} if
    matches!(callee.as_ref(),Expr::Variable(name) if
     matches!(name.as_str(),"None"|"Ok"|"Err"))=>
   arguments.len()<=1,
  Expr::Call{callee,arguments} if arguments.len()==1&&
     matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"Some"|"clone"))=>
   deferred_numeric_literal(&arguments[0]),
  _=>false,
 }
}
/// Detect references to template symbols through all supported
/// control-flow constructs. No caller may retain a dangling template call
/// after declarations are replaced by concrete instances.
fn contains_generic_call(body:&[Statement],templates:&HashMap<String,Function>)->bool{
 fn expr(e:&Expr,templates:&HashMap<String,Function>)->bool{
  match e{
   Expr::Case{scrutinee,arms}=>expr(scrutinee,templates)||
    arms.iter().any(|arm|contains_generic_call(&arm.body,templates)),
   Expr::Try(t)=>contains_generic_call(&t.body,templates)
    ||t.of_matcher.as_ref().is_some_and(|(_,e)|expr(e,templates))
    ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|expr(e,templates))
    ||contains_generic_call(&t.after_body,templates),
   Expr::Call{callee,arguments}=>{
    let is_template_ref = |node: &Expr| match node {
     Expr::Variable(target) => templates.contains_key(target),
     Expr::Typed { expression, .. } => matches!(expression.as_ref(), Expr::Variable(target) if templates.contains_key(target)),
     _ => false,
    };
    is_template_ref(callee)
     || (matches!(callee.as_ref(), Expr::Variable(name) if name == "fn_ref")
      && arguments.first().is_some_and(is_template_ref))
     || expr(callee,templates)||arguments.iter().any(|a|expr(a,templates))
   }
   Expr::Binary{left,right,..}=>expr(left,templates)||expr(right,templates),
   Expr::Unary{operand,..}|Expr::Group(operand)=>expr(operand,templates),
   Expr::Typed{expression,..}=>expr(expression,templates),
   Expr::Field{base,..}=>expr(base,templates),
   Expr::Record{fields,..}=>fields.iter().any(|(_,value)|expr(value,templates)),
   Expr::Array(values)=>values.iter().any(|value|expr(value,templates)),
   Expr::MapLiteral(values)=>values.iter().any(|(key,value)|expr(key,templates)||expr(value,templates)),
   Expr::BinaryLiteral(values)=>values.iter().any(|value|expr(value,templates)),
   Expr::Comprehension{output,qualifiers}=>{
    let head=match output{
     ComprehensionOutput::List(value)=>expr(value,templates),
     ComprehensionOutput::Map{key,value}=>expr(key,templates)||expr(value,templates),
     ComprehensionOutput::Binary(values)=>values.iter().any(|value|expr(value,templates)),
    };
    head||qualifiers.iter().any(|qualifier|match qualifier{
     Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}|Qualifier::Filter(iterable)=>expr(iterable,templates),
    })
   }
   Expr::Index{base,index}=>expr(base,templates)||expr(index,templates),
   Expr::Slice{base,start,end}=>expr(base,templates)||start.as_ref().is_some_and(|s|expr(s,templates))||end.as_ref().is_some_and(|s|expr(s,templates)),
   _=>false,
  }
 }
 body.iter().any(|statement|match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>expr(value,templates),
  Statement::Return(value)=>value.as_ref().is_some_and(|v|expr(v,templates)),
  Statement::Block(body)=>contains_generic_call(body,templates),
  Statement::While{condition,body}=>expr(condition,templates)||
   contains_generic_call(body,templates),
  Statement::For{iterable,body,..}=>expr(iterable,templates)||
   contains_generic_call(body,templates),
  Statement::If{condition,then_body,else_body}=>expr(condition,templates)||
    contains_generic_call(then_body,templates)||
    contains_generic_call(else_body,templates),
  Statement::Break|Statement::Continue=>false,
  Statement::Match{scrutinee,arms}=>expr(scrutinee,templates)||
    arms.iter().any(|arm|contains_generic_call(&arm.body,templates)),
 })
}

type Signature=(Vec<Type>,Option<Type>);
type LambdaContext<'a> = (&'a Type, &'a HashSet<String>, &'a HashMap<String, String>);
struct State{
 types:Vec<TypeDecl>,
 templates:HashMap<String,Function>,
 signatures:HashMap<String,Signature>,
 used_names:HashSet<String>,
 seen:HashSet<String>,
 instances:HashMap<String,(String,Vec<String>)>,
 todo:VecDeque<(String,HashMap<String,String>,String)>,
 actors:HashMap<String,celc_parser::Actor>,
 nominal:bool,traits:crate::traits::Registry,
 current_return_type:Option<String>,
}
fn field_callee(callee:&Expr)->Option<(&Expr,&str)>{
 let mut callee=callee;
 while let Expr::Group(inner)=callee{callee=inner;}
 if let Expr::Field{base,name}=callee{Some((base,name))}else{None}
}
impl State{
 fn shared_payload(&self,name:&str,arguments:&[Expr],locals:&HashMap<String,String>,expected:Option<&str>)->Option<String>{
  if name=="shared_new"{
   if let Some(expected)=expected.and_then(|t|concrete(t).ok()).filter(|t|t.name=="Result"){
    if let Some(shared)=expected.arguments.first().filter(|t|t.name=="Shared"&&t.arguments.len()==1){return type_name(&shared.arguments[0]).ok();}
   }
   return arguments.first().and_then(|value|self.infer(value,locals));
  }
  if !matches!(name,"shared_get"|"shared_set"|"shared_swap"|"shared_add"|"shared_close"){return None;}
  let receiver=concrete(&self.infer(arguments.first()?,locals)?).ok()?;
  (receiver.name=="Shared"&&receiver.arguments.len()==1).then(||type_name(&receiver.arguments[0]).ok()).flatten()
 }
 fn validate_concrete(&self,ty:&Type)->Result<()>{
  if self.nominal{return nominal::validate_instance_with_traits(ty,&self.types,&self.actors,Some(&self.traits));}
  validate_concrete_callable(ty,&self.types,&self.traits)
 }
 fn qualifier_bindings(&self,qualifier:&Qualifier,locals:&HashMap<String,String>)->Result<Vec<(String,String)>>{
  let iterable=match qualifier{
   Qualifier::Filter(_)=>return Ok(Vec::new()),
   Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}=>iterable,
  };
  let kind=self.infer(iterable,locals).ok_or_else(||Error("cannot infer comprehension generator".into()))?;
  let kind=concrete(&kind)?;
  match qualifier{
   Qualifier::Generate{name,..} if matches!(kind.name.as_str(),"Array"|"Slice"|"Vec")=>
    Ok(vec![(name.clone(),type_name(kind.arguments.first().ok_or_else(||Error("sequence has no element".into()))?)?)]),
   Qualifier::BinaryGenerate{name,..} if kind.name=="Binary"=>Ok(vec![(name.clone(),"u64".into())]),
   Qualifier::MapGenerate{key,value,..} if kind.name=="Map"&&kind.arguments.len()==2=>
    Ok(vec![(key.clone(),type_name(&kind.arguments[0])?),(value.clone(),type_name(&kind.arguments[1])?)]),
   _=>fail("comprehension generator has the wrong collection kind"),
  }
 }
 fn bind_qualifier(&self,qualifier:&Qualifier,locals:&mut HashMap<String,String>)->Result<()>{
  for (name,kind) in self.qualifier_bindings(qualifier,locals)?{
   if name=="_"{continue;}
   if locals.contains_key(&name){return fail(format!("comprehension binding shadows local {name}"));}
   locals.insert(name,kind);
  }
  Ok(())
 }
 fn enum_constructor(&self,qualified:&str)->Option<(&str,Option<&Type>)>{
  let (owner,variant)=qualified.rsplit_once("::")?;
  self.types.iter().find_map(|decl|match decl{
   TypeDecl::Enum(e) if e.name==owner=>e.variants.iter().find(|v|v.name==variant)
    .map(|v|(e.name.as_str(),v.payload.as_ref())),
   _=>None,
  })
 }
 fn infer(&self,expr:&Expr,locals:&HashMap<String,String>)->Option<String>{
  if self.nominal{if let Some(t)=self.actor_infer(expr,locals).or_else(||self.trait_infer(expr,locals)){return Some(t);}}
  match expr{
   Expr::Try(t)=>{
    let mut body_locals=locals.clone();
    let body_ty;
    if let Some((Statement::Expr(tail),prefix))=t.body.split_last(){
     for st in prefix{
      if let Statement::Let{name,ty,value}=st{
       if let Some(tname)=ty.as_ref().and_then(|ty|type_name(ty).ok()).or_else(||self.infer(value,&body_locals)){
        body_locals.insert(name.clone(),tname);
       }
      }
     }
     body_ty=self.infer(tail,&body_locals);
    }else{
     body_ty=Some(VOID_TYPE.into());
    }
    if let Some((scrut,of_e))=&t.of_matcher{
     let mut of_locals=locals.clone();
     if let Some(bt)=body_ty{of_locals.insert(scrut.clone(),bt);}
     if let Some(ot)=self.infer(of_e,&of_locals){return Some(ot);}
    }else if let Some(bt)=body_ty{
     return Some(bt);
    }
    if let Some((c_scrut,ht,catch_e))=&t.catch_matcher{
     let mut c_locals=locals.clone();
     let tup_ty=Type{
      name:celc_parser::TUPLE_TYPE.into(),
      arguments:if *ht{vec![typ("atom"),typ("atom"),typ("String")]}else{vec![typ("atom"),typ("atom")]},
     };
     if let Ok(tn)=type_name(&tup_ty){c_locals.insert(c_scrut.clone(),tn);}
     return self.infer(catch_e,&c_locals);
    }
    None
   }
   Expr::Case{scrutinee,arms}=>{
    let shape=self.infer(scrutinee,locals).and_then(|ty|concrete(&ty).ok());
    let mut fallback=None;
    for arm in arms{
     let Some((Statement::Expr(value),prefix))=arm.body.split_last() else{continue;};
     let Ok(mut scope)=self.arm_locals(locals,shape.as_ref(),&arm.pattern) else{continue;};
     let mut ok=true;
     for statement in prefix{
      if let Statement::Let{name,ty,value}=statement{
       let Some(ty)=ty.as_ref().and_then(|ty|type_name(ty).ok()).or_else(||self.infer(value,&scope)) else{ok=false;break;};
       scope.insert(name.clone(),ty);
      }
     }
     if !ok{continue;}
     if let Some(inferred)=self.infer(value,&scope){
      if !list_literals::contextual_list(value)||list_literals::list_type(&inferred).is_some(){
       return Some(inferred);
      }
      if fallback.is_none(){fallback=Some(inferred);}
     }
    }
    fallback
   }
   Expr::Typed{expression,..} if matches!(expression.as_ref(),Expr::Call{callee,..}
    if matches!(callee.as_ref(),Expr::Variable(name) if name==list_patterns::MATCH_EQUAL))=>Some("bool".into()),
   Expr::Typed{ty,expression}=>{
    if let Expr::Call{callee,..}=expression.as_ref(){
     if let Expr::Variable(name)=callee.as_ref(){
      if name=="__cel_codec_term_eq"{return Some("bool".into());}
      if name=="__cel_codec_iolist_size"{return Some("Result<u64,String>".into());}
      if name=="__cel_codec_iolist_to_binary"||name=="__cel_codec_uct_encode"{return Some("Result<Binary,String>".into());}
      if matches!(name.as_str(),"__cel_codec_from_json"|"__cel_codec_from_term"|"__cel_codec_uct_decode"|"__cel_codec_uct_decode_default"){
       return type_name(ty).ok().map(|t|format!("Result<{t},String>"));
      }
     }
    }
    type_name(ty).ok()
   }
   Expr::Integer(_)=>Some("i64".into()),
   Expr::UnsignedInteger(_)=>Some("u64".into()),
   Expr::Float(_)=>Some("f64".into()),
   Expr::WideInteger(_)=>Some("u128".into()),
   Expr::Char(_)=>Some("char".into()),
   Expr::Boolean(_)=>Some("bool".into()),
   Expr::Atom(_)=>Some("atom".into()),
   Expr::Variable(name)=>locals.get(name).cloned().or_else(||
    self.enum_constructor(name).filter(|(_,payload)|payload.is_none())
     .map(|(owner,_)|owner.to_owned())),
   Expr::Record{name,fields} if name==celc_parser::TUPLE_TYPE=>{
    let arguments=fields.iter().map(|(_,value)|self.infer(value,locals).and_then(|ty|concrete(&ty).ok())).collect::<Option<Vec<_>>>()?;
    type_name(&Type{name:name.clone(),arguments}).ok()
   },
   Expr::Record{name,fields}=>self.record_type(name,fields,locals,None).and_then(|t|type_name(&t).ok()),
   Expr::Array(values)=>{
    let element=self.infer(values.first()?,locals)?;
    if !values.iter().all(|v|self.infer(v,locals).as_ref()==Some(&element)){return None;}
    let is_copy=concrete(&element).ok().and_then(|ty|
     super::sum_layout::ValueShape::parse_with_defs(&callable_placeholder(&ty),&self.types).ok()
    ).is_some_and(|shape|shape.is_copy_value());
    Some(if is_copy{format!("Array<{element};{}>",values.len())}else{format!("Vec<{element}>")})
   },
   Expr::MapLiteral(values)=>{
    let (key,value)=values.first()?;Some(format!("Map<{},{}>",self.infer(key,locals)?,self.infer(value,locals)?))
   }
   Expr::BinaryLiteral(_)=>Some("Binary".into()),
   Expr::Comprehension{output,qualifiers}=>{
    let mut scope=locals.clone();
    for qualifier in qualifiers{self.bind_qualifier(qualifier,&mut scope).ok()?;}
    Some(match output{
     ComprehensionOutput::List(value)=>format!("Vec<{}>",self.infer(value,&scope)?),
     ComprehensionOutput::Map{key,value}=>format!("Map<{},{}>",self.infer(key,&scope)?,self.infer(value,&scope)?),
     ComprehensionOutput::Binary(_)=>"Binary".into(),
    })
   }
   Expr::Index{base,..}=>{
    let base=concrete(&self.infer(base,locals)?).ok()?;
    if base.name=="Binary"{return Some("u64".into());}
    if !matches!(base.name.as_str(),"Array"|"Slice"|"Vec"){return None;}
    base.arguments.first().and_then(|t|type_name(t).ok())
   },
   Expr::Slice{base,..}=>{
    let base=concrete(&self.infer(base,locals)?).ok()?;
    if matches!(base.name.as_str(),"String"|"Binary"){return Some(base.name);}
    if base.name=="Vec"{return type_name(&base).ok();}
    base.arguments.first().and_then(|t|type_name(t).ok()).map(|s|format!("Slice<{s}>"))
   },
   Expr::Group(inner)=>self.infer(inner,locals),
   Expr::Unary{operator,operand}=>match operator.as_str(){
    op if celc_parser::list_patterns::pack_word_endian(op).is_some()=>Some("Binary".into()),
    op if celc_parser::list_patterns::is_to_u64_bits(op)=>Some("u64".into()),
    "!"=>Some("bool".into()),
    "-"=>celc_parser::wide::inferred_kind(expr).map(|kind|kind.name().to_owned()).or_else(||self.infer(operand,locals)),
    "await"|"bnot"=>self.infer(operand,locals),
    "try"=>{
     let family=concrete(&self.infer(operand,locals)?).ok()?;
     if !matches!(family.name.as_str(),"Option"|"Result"){return None;}
     family.arguments.first().and_then(|payload|type_name(payload).ok())
    }
    other=>{
     if let Some(t)=celc_parser::narrow::typed_int_literal_target(other){return Some(t.to_owned());}
     celc_parser::narrow::checked_cast_target(other).map(|t|format!("Option<{t}>"))
    }
   },
   Expr::Binary{operator,left,right}=>match operator.as_str(){
    "=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="|"&&"|"||"=>Some("bool".into()),
    "="|"+="|"-="|"*="|"/="|"%="=>self.infer(left,locals),
    "band"|"bor"|"bxor"|"bsl"|"bsr"=>{
     let lhs=self.infer(left,locals);let rhs=self.infer(right,locals);
     if celc_parser::wide::is_literal(left){rhs.or(lhs)}else{lhs.or(rhs)}
    }
    "+"|"-"|"*"|"/"|"%"=> {
     if celc_parser::float::is_literal_expression(left){
      if let Some(width)=self.infer(right,locals).filter(|ty| matches!(ty.as_str(),"f32"|"f64")){return Some(width);}
     }
     self.infer(left,locals).or_else(||self.infer(right,locals))
    }
    _=>None,
   },
   Expr::Call{callee,arguments}=>{
    if self.nominal{if let Expr::Typed{ty,..}=callee.as_ref(){if nominal::parameters(&ty.name,&self.types).is_some(){return type_name(ty).ok();}}}
    if let Some(t)=self.infer(callee,locals).and_then(|t|concrete(&t).ok()).filter(|t|t.name=="Fn"){return t.arguments.last().and_then(|t|type_name(t).ok());}
    if let Some((base,name))=field_callee(callee){
     let receiver=self.infer(base,locals)?;
     if self.traits.has_inherent(){
      if let Some(ret)=self.traits.inherent_return(&receiver,name){return Some(ret);}
     }
     if let Some(ret)=builtin_inherent_return(&receiver,name){return Some(ret);}
    }
    let (name, explicit_type_args): (&String, &[Type]) = match callee.as_ref() {
     Expr::Variable(name) => (name, &[]),
     Expr::Typed { ty, expression } => match expression.as_ref() {
      Expr::Variable(name) if self.templates.contains_key(name) => (name, ty.arguments.as_slice()),
      _ => return None,
     },
     _ => return None,
    };
    if name=="to_string"||name=="__cel_codec_to_json"{return Some("String".into());}
    if name=="__cel_codec_to_term"{return Some("Binary".into());}
    if name=="__cel_codec_uct_encode"||name=="__cel_codec_iolist_to_binary"{return Some("Result<Binary,String>".into());}
    if name=="__cel_codec_iolist_size"{return Some("Result<u64,String>".into());}
    if name=="__cel_codec_term_eq"{return Some("bool".into());}
    if let Some(owner)=name.strip_suffix("::from_json").or_else(||name.strip_suffix("::from_term")){
     return Some(format!("Result<{owner},String>"));
    }
    if name==list_patterns::MATCH_EQUAL{return Some("bool".into());}
    if name==celc_parser::FIELD_INDEX_MARKER{return Some("u64".into());}
    if name==list_patterns::MATCH_SHAPE{return self.infer(arguments.first()?,locals);}
    if let Some(ty)=self.infer_sequence_pattern(name,arguments,locals){return Some(ty);}
    if name==list_patterns::MATCH_UNWRAP{
     let (value,variant)=list_patterns::unwrap_arguments(arguments)?;
     let shape=concrete(&self.infer(value,locals)?).ok()?;
     return self.pattern_payload(&shape,variant).and_then(|ty|type_name(&ty).ok());
    }
    if name==LINKED_BUILD{return self.infer_list_link(arguments,locals);}
    if name==list_patterns::LINKED_SKIP{return self.infer(arguments.first()?,locals);}
    if name=="fn_ref"{
     if let Some(Expr::Variable(target))=arguments.first(){if let Some((params,out))=self.signatures.get(target){if arguments.len()-1<=params.len(){return type_name(&Type{name:"Fn".into(),arguments:params.iter().skip(arguments.len()-1).cloned().chain(std::iter::once(out.clone().unwrap_or_else(||typ(VOID_TYPE)))).collect()}).ok();}}}
     if let Some(Expr::Typed{ty,expression})=arguments.first(){
      if let Expr::Variable(target)=expression.as_ref(){
       if let Some(template)=self.templates.get(target){
        if ty.arguments.len()==template.type_params.len()&&arguments.len()-1<=template.params.len(){
         let variables:HashSet<String>=template.type_params.iter().cloned().collect();
         let mut bindings=HashMap::new();
         for (param,arg) in template.type_params.iter().zip(&ty.arguments){
          if let Ok(actual)=type_name(arg){bindings.insert(param.clone(),actual);}
         }
         let mut fn_args=Vec::new();
         for p in template.params.iter().skip(arguments.len()-1){
          fn_args.push(resolved_hint(&p.ty,&variables,&bindings)?);
         }
         let out=match &template.output{
          Some(t)=>resolved_hint(t,&variables,&bindings)?,
          None=>VOID_TYPE.into(),
         };
         fn_args.push(out);
         return Some(format!("Fn<{}>",fn_args.join(",")));
        }
       }
      }
     }
    }
    if name=="clone"&&arguments.len()==1{return self.infer(&arguments[0],locals);}
    if let Some(payload)=self.shared_payload(name,arguments,locals,None){return Some(match name.as_str(){
     "shared_new"=>format!("Result<Shared<{payload}>,String>"),
     "shared_set"=>"Result<bool,String>".into(),"shared_close"=>return None,
     _=>format!("Result<{payload},String>"),
    });}
    if matches!(name.as_str(),"binary_new"|"binary_concat"|"binary_slice"){return Some("Binary".into());}
    if matches!(name.as_str(),"map_has"|"map_is_empty"){return Some("bool".into());}
    if name=="map_at"{
     let source=concrete(&self.infer(arguments.first()?,locals)?).ok()?;
     if source.name!="Map"||source.arguments.len()!=2{return None;}
     return type_name(&Type{name:celc_parser::TUPLE_TYPE.into(),arguments:source.arguments}).ok();
    }
    if matches!(name.as_str(),"map_get"|"map_remove"){
     let source=concrete(&self.infer(arguments.first()?,locals)?).ok()?;
     if source.name!="Map"{return None;}
     return source.arguments.get(1).and_then(|t|type_name(t).ok()).map(|value|format!("Option<{value}>"));
    }
    if matches!(name.as_str(),"len"|"str_len"|"vec_capacity"){return Some("u64".into());}
    if matches!(name.as_str(),"str_eq"|"vec_is_empty"|"str_contains"|"str_starts_with"|"str_ends_with"|"str_is_empty"){return Some("bool".into());}
    if name=="str_find"{return Some("Option<u64>".into());}
    if matches!(name.as_str(),"str_concat"|"str_slice"|"str_clone"|"str_remove_range"){return Some("String".into());}
    if matches!(name.as_str(),"vec_from"|"vec_clone"|"vec_pop"|"vec_remove"){
     let source=concrete(&self.infer(arguments.first()?,locals)?).ok()?;
     let element=source.arguments.first().and_then(|t|type_name(t).ok())?;
     return Some(match name.as_str(){
      "vec_pop"=>format!("Option<{element}>"),"vec_remove"=>element,
      _=>format!("Vec<{element}>"),
     });
    }
    if self.nominal{if let Some(t)=self.enum_type(name,arguments,locals,None){return type_name(&t).ok();}}
    if let Some((owner,_))=self.enum_constructor(name){return Some(owner.to_owned());}
    if name=="Some"&&arguments.len()==1{
     return self.infer(&arguments[0],locals).and_then(|ty|
      concrete(&ty).ok().map(|_|format!("Option<{ty}>"))
     );
    }
    if let Some(template)=self.templates.get(name){
     if !explicit_type_args.is_empty()&&explicit_type_args.len()==template.type_params.len(){
      let variables:HashSet<String>=template.type_params.iter().cloned().collect();
      let mut bindings=HashMap::new();
      for (param,arg) in template.type_params.iter().zip(explicit_type_args){
       if let Ok(actual)=type_name(arg){bindings.insert(param.clone(),actual);}
      }
      return template.output.as_ref().and_then(|out|resolved_hint(out,&variables,&bindings));
     }
    }
    self.signatures.get(name).and_then(|(_,output)|
     output.as_ref().and_then(|t|type_name(t).ok())
    )
   }
   Expr::Field{base,name}=>{
    let owner=self.infer(base,locals)?;
    let declared=concrete(&owner).ok();
    if let Some(ty)=declared.as_ref().filter(|ty|ty.name==celc_parser::TUPLE_TYPE){
     let index=name.rsplit_once('_')?.1.parse::<usize>().ok()?;
     if *name!=celc_parser::tuple_field(ty.arguments.len(),index){return None;}
     return ty.arguments.get(index).and_then(|field|type_name(field).ok());
    }
    if self.nominal{if let Some(fields)=declared.as_ref().and_then(|t|self.struct_fields(t)){return fields.iter().find(|f|f.name==*name).and_then(|f|type_name(&f.ty).ok());}}
    self.types.iter().find_map(|d|match d{
     TypeDecl::Struct(s) if s.name==owner=>s.fields.iter()
      .find(|f|f.name==*name).and_then(|f|type_name(&f.ty).ok()),
     _=>None,
    })
   },
   Expr::String(_)=>Some("String".into()),
  }
 }
 /// Nullary/partial constructors cannot infer all sum parameters
 /// independently. A concrete expected recursive type supplies the
 /// missing context, still subject to subsequent HIR/MIR validation.
 fn infer_argument(
  &self,expr:&Expr,locals:&HashMap<String,String>,expected:Option<&str>
 )->Option<String>{
  if let Expr::Group(inner)=expr{return self.infer_argument(inner,locals,expected);}
  let inferred=self.infer(expr,locals);
  let Some(expected)=expected else{return inferred;};
  if expected=="u64"&&matches!(expr,Expr::Integer(value) if *value>=0){return Some(expected.into());}
  if matches!(expected,"f32"|"f64")&&celc_parser::float::is_literal_expression(expr){return Some(expected.into());}
  if celc_parser::narrow::NarrowInt::from_name(expected).is_some_and(|kind|
   celc_parser::narrow::integer_literal(expr).is_some_and(|value|kind.contains(value))){
   return Some(expected.into());
  }
  if celc_parser::wide::WideInt::from_name(expected).is_some_and(|kind|celc_parser::wide::literal(kind,expr).is_some()){
   return Some(expected.into());
  }
  let Ok(family)=concrete(expected) else{return inferred;};
  if family.name==LINKED_LIST&&list_literals::contextual_list(expr){return Some(expected.into());}
  if self.nominal{
   if matches!(expr,Expr::Record{name,..}if name==&family.name){return Some(expected.into());}
   let name=match expr{Expr::Variable(n)=>Some(n),Expr::Call{callee,..}=>if let Expr::Variable(n)=callee.as_ref(){Some(n)}else{None},_=>None};
   if name.is_some_and(|n|n.rsplit_once("::").is_some_and(|(owner,_)|owner==family.name&&nominal::parameters(owner,&self.types).is_some())){return Some(expected.into());}
  }
  if matches!(expr,Expr::Variable(name) if name=="None")&&family.name=="Option"&&family.arguments.len()==1{
   return Some(expected.to_owned());
  }
  match (expr,family.name.as_str(),family.arguments.as_slice()){
   (Expr::Array(values),"Array",[element,length]) if length.name.parse::<usize>().ok()==Some(values.len())=>{
    let element=type_name(element).ok()?;
    return values.iter().all(|value|self.infer_argument(value,locals,Some(&element)).as_deref()==Some(element.as_str()))
     .then(||expected.to_owned());
   }
   (Expr::Array(values),"Vec",[element])=>{
    let element=type_name(element).ok()?;
    return values.iter().all(|value|self.infer_argument(value,locals,Some(&element)).as_deref()==Some(element.as_str()))
     .then(||expected.to_owned());
   }
   (Expr::MapLiteral(entries),"Map",[key,value])=>{
    let key=type_name(key).ok()?;let value=type_name(value).ok()?;
    return entries.iter().all(|(k,v)|
     self.infer_argument(k,locals,Some(&key)).as_deref()==Some(key.as_str())&&
     self.infer_argument(v,locals,Some(&value)).as_deref()==Some(value.as_str()))
     .then(||expected.to_owned());
   }
   (Expr::BinaryLiteral(_),"Binary",[])=>return Some(expected.to_owned()),
   (Expr::Comprehension{output,qualifiers},_,_)=>{
    let mut scope=locals.clone();
    for qualifier in qualifiers{self.bind_qualifier(qualifier,&mut scope).ok()?;}
    let matches=match (output,family.name.as_str(),family.arguments.as_slice()){
     (ComprehensionOutput::List(head),"Vec",[element])=>{
      let element=type_name(element).ok()?;
      self.infer_argument(head,&scope,Some(&element)).as_deref()==Some(element.as_str())
     }
     (ComprehensionOutput::Map{key,value},"Map",[key_type,value_type])=>{
      let key_type=type_name(key_type).ok()?;let value_type=type_name(value_type).ok()?;
      self.infer_argument(key,&scope,Some(&key_type)).as_deref()==Some(key_type.as_str())&&
       self.infer_argument(value,&scope,Some(&value_type)).as_deref()==Some(value_type.as_str())
     }
     (ComprehensionOutput::Binary(_),"Binary",[])=>true,
     _=>false,
    };
    return matches.then(||expected.to_owned());
   }
   _=>{}
  }
  let Expr::Call{callee,arguments}=expr else{return inferred;};
  let Expr::Variable(name)=callee.as_ref() else{return inferred;};
  if name=="clone"&&arguments.len()==1{
   return self.infer_argument(&arguments[0],locals,Some(expected));
  }
  let payload=match (family.name.as_str(),name.as_str(),arguments.as_slice()){
   ("Vec","vec_new",[])|("Vec","vec_with_capacity",[_])|("Map","map_new",[])=>return Some(expected.into()),
   ("Option","None",[])=>return Some(expected.into()),
   ("Option","Some",[value])=>value,
   ("Result","Ok",[value])=>value,
   ("Result","Err",[value])=>value,
   _=>return inferred,
  };
  let wanted=if name=="Err"{family.arguments.get(1)?}
   else{family.arguments.first()?};
  let kind=type_name(wanted).ok()?;
  let actual=self.infer_argument(payload,locals,Some(&kind))?;
  if actual!=kind&&!(actual=="i64"&&kind=="u64"&&
   matches!(payload,Expr::Integer(value) if *value>=0)){
   return None;
  }
  Some(expected.into())
 }
 fn request_with_args(&mut self,name:&str,explicit_type_args:&[Type],arguments:&[Expr],
  locals:&HashMap<String,String>,expected:Option<&str>)->Result<String>{
  let function=self.templates.get(name).ok_or_else(||
   Error(format!("unknown generic function: {name}"))
  )?.clone();
  if function.params.len()!=arguments.len(){
   return fail(format!("generic {name} argument count mismatch"));
  }
  let mut bindings=HashMap::<String,String>::new();
  let variables=function.type_params.iter().cloned()
   .collect::<HashSet<_>>();
  if !explicit_type_args.is_empty(){
   if explicit_type_args.len()!=function.type_params.len(){
    return fail(format!("generic {name} type argument count mismatch"));
   }
   for (param,arg) in function.type_params.iter().zip(explicit_type_args){
    bindings.insert(param.clone(),type_name(arg)?);
   }
  }
  // Expected result types, including Option<T> / Result<T,E>, can
  // constrain complete type variables before integer literal inference.
  if let (Some(result),Some(expected))=(&function.output,expected){
   bind_formal(result,expected,&variables,&mut bindings)?;
  }
  // First bind nonliteral arguments to concrete types. Positive i64
  // literals are context-polymorphic between i64 and u64; defer them
  // until all other arguments and expected-return hints are known.
  for (formal,argument) in function.params.iter().zip(arguments){
   if deferred_numeric_literal(argument){continue;}
   let hint=resolved_hint(&formal.ty,&variables,&bindings);
   if let Some(actual)=self.infer_argument(argument,locals,hint.as_deref()){
    bind_formal(&formal.ty,&actual,&variables,&mut bindings)?;
   }
  }
  for (formal,argument) in function.params.iter().zip(arguments){
   self.traits.infer_bindings(&function.type_params,&function.type_bounds,&function.where_clause,&mut bindings)?;
   let hint=resolved_hint(&formal.ty,&variables,&bindings);
   let mut actual=self.infer_argument(argument,locals,hint.as_deref())
    .ok_or_else(||
     Error(format!("cannot infer argument type for generic {name}"))
    )?;
   if matches!(argument,Expr::Integer(n) if *n>=0)&&actual=="i64"{
    let preferred=if variables.contains(&formal.ty.name)&&
      formal.ty.arguments.is_empty(){
     bindings.get(&formal.ty.name).map(String::as_str)
    }else if formal.ty.arguments.is_empty(){
     Some(formal.ty.name.as_str())
    }else{None};
    if preferred==Some("u64"){actual="u64".into();}
   }
   bind_formal(&formal.ty,&actual,&variables,&mut bindings)?;
  }
  self.traits.finish_requirements(&function.type_params,&function.type_bounds,&function.where_clause,&mut bindings)?;
  let mut suffix=Vec::new();
  for parameter in &function.type_params{
   let kind=bindings.get(parameter).ok_or_else(||
    Error(format!("unresolved generic type parameter {parameter} in {name}"))
   )?;
   self.validate_concrete(&concrete(kind)?)?;
   suffix.push(kind.clone());
  }
  if !symbol(name){return fail("generic function must have ASCII LLVM-safe name");}
  let generated=format!("{PREFIX}{name}__{}",suffix.iter().map(|kind|specialization_component(kind)).collect::<Vec<_>>().join("_"));
  let identity=(name.to_owned(),suffix);
  if let Some(existing)=self.instances.get(&generated){
   if existing!=&identity{return fail("different generic instances map to the same symbol");}
  }
  if self.used_names.contains(&generated)&&!self.seen.contains(&generated){
   return fail("generated generic specialization conflicts with existing symbol");
  }
  if self.seen.insert(generated.clone()){
   if self.seen.len()>max_specializations()?{
    return fail("generic monomorphization specialization budget exceeded");
   }
   let signature=(function.params.iter().map(|p|
    substitute(&p.ty,&bindings)
   ).collect::<Result<Vec<_>>>()?,
    function.output.as_ref().map(|t|substitute(t,&bindings)).transpose()?);
   for parameter in &signature.0{self.validate_concrete(parameter)?;}
   if let Some(output)=&signature.1{self.validate_concrete(output)?;}
   self.instances.insert(generated.clone(),identity);
   self.signatures.insert(generated.clone(),signature);
   self.todo.push_back((name.into(),bindings,generated.clone()));
  }
  Ok(generated)
 }
 fn lambda_hint(&self, expression:&Expr, locals:&HashMap<String,String>,
  context:Option<LambdaContext<'_>>)->Option<String>{
  let mut expression=expression;
  while let Expr::Group(inner)=expression{expression=inner;}
  let Expr::Call{callee,arguments}=expression else{return None;};
  if !matches!(callee.as_ref(),Expr::Variable(name) if name=="fn_ref"){return None;}
  let (Expr::Variable(name),captures)=arguments.split_first()? else{return None;};
  let template=self.templates.get(name)?;
  if !template.type_params.iter().any(|name|celc_parser::is_inferred_lambda_type(name))||captures.len()>template.params.len(){return None;}
  let formal=context.filter(|(ty,_,_)|ty.name=="Fn"&&ty.arguments.len()==template.params.len()-captures.len()+1);
  let variables=template.type_params.iter().cloned().collect::<HashSet<_>>();
  let mut bindings=HashMap::new();
  let mut scope=HashMap::new();
  for (index,param) in template.params.iter().enumerate(){
   let hint=if index<captures.len(){self.infer_argument(&captures[index],locals,None)}
    else{formal.and_then(|(ty,variables,bindings)|resolved_hint(&ty.arguments[index-captures.len()],variables,bindings))};
   if let Some(hint)=hint{bind_formal(&param.ty,&hint,&variables,&mut bindings).ok()?;}
   scope.insert(param.name.clone(),resolved_hint(&param.ty,&variables,&bindings)?);
  }
  let output=match &template.output{
   Some(ty) if ty.name==celc_parser::LAMBDA_OUTPUT=>{
    let hint=formal.and_then(|(ty,variables,bindings)|resolved_hint(ty.arguments.last()?,variables,bindings));
    if let Some(hint)=hint{hint}else{
     for statement in &template.body{
      if let Statement::Let{name,ty,value}=statement{
       let kind=ty.as_ref().and_then(|ty|type_name(ty).ok()).or_else(||self.infer(value,&scope))?;
       scope.insert(name.clone(),kind);
      }
     }
     match template.body.last()?{
      Statement::Return(Some(value))=>self.infer(value,&scope)?,
      _=>return None,
     }
    }
   },
   Some(ty)=>resolved_hint(ty,&variables,&bindings)?,
   None=>VOID_TYPE.into(),
  };
  let inputs=template.params.iter().skip(captures.len()).map(|p|scope[&p.name].as_str()).collect::<Vec<_>>();
  Some(format!("Fn<{}>",inputs.into_iter().chain(std::iter::once(output.as_str())).collect::<Vec<_>>().join(",")))
 }
 fn reference(&mut self,name:&str,explicit_type_args:&[Type],captures:&[Expr],locals:&HashMap<String,String>,expected:Option<&str>)->Result<Expr>{
  let f=self.templates[name].clone();
  if captures.len()>f.params.len(){return fail("generic fn_ref has too many captures");}
  let wanted=expected.map(concrete).transpose()?.filter(|t|t.name=="Fn");
  if wanted.as_ref().is_some_and(|t|t.arguments.len()!=f.params.len()-captures.len()+1){return fail("generic fn_ref signature arity mismatch");}
  let variables=f.type_params.iter().cloned().collect::<HashSet<_>>();let mut bindings=HashMap::new();
  if !explicit_type_args.is_empty(){
   if explicit_type_args.len()!=f.type_params.len(){return fail(format!("generic {name} type argument count mismatch"));}
   for(param,arg)in f.type_params.iter().zip(explicit_type_args){bindings.insert(param.clone(),type_name(arg)?);}
  }
  if let Some(wanted)=&wanted{
   for(formal,actual)in f.params[captures.len()..].iter().map(|p|&p.ty).chain(std::iter::once(f.output.as_ref().unwrap_or(&Type{name:VOID_TYPE.into(),arguments:vec![]}))).zip(&wanted.arguments){bind_formal(formal,&type_name(actual)?,&variables,&mut bindings)?;}
  }
  for(p,e)in f.params.iter().zip(captures){let hint=resolved_hint(&p.ty,&variables,&bindings);if let Some(actual)=self.infer_argument(e,locals,hint.as_deref()){bind_formal(&p.ty,&actual,&variables,&mut bindings)?;}}
  self.traits.infer_bindings(&f.type_params,&f.type_bounds,&f.where_clause,&mut bindings)?;
  let mut scope=locals.clone();let mut args=captures.to_vec();
  for(i,p)in f.params.iter().enumerate().skip(captures.len()){
   let ty=resolved_hint(&p.ty,&variables,&bindings).ok_or_else(||Error("generic fn_ref requires a concrete Fn type context or captures that determine its type parameters".into()))?;
   let mut name=format!("__cel_generic_ref_arg{i}");while scope.contains_key(&name){name.push('_');}scope.insert(name.clone(),ty);args.push(Expr::Variable(name));
  }
  let output=f.output.as_ref().and_then(|t|resolved_hint(t,&variables,&bindings));
  let generated=self.request_with_args(name,explicit_type_args,&args,&scope,output.as_deref())?;
  let params=self.signatures[&generated].0.clone();let mut arguments=vec![Expr::Variable(generated)];
  for(i,e)in captures.iter().enumerate(){arguments.push(self.expr(e,locals,Some(&type_name(&params[i])?))?);}
  Ok(Expr::Call{callee:Box::new(Expr::Variable("fn_ref".into())),arguments})
 }
 fn expr(&mut self,expr:&Expr,locals:&HashMap<String,String>,
  expected:Option<&str>)->Result<Expr>{
  self.expr_inner(expr,locals,expected,false)
 }
 fn expr_inner(&mut self,expr:&Expr,locals:&HashMap<String,String>,
  expected:Option<&str>,first_arg_rewritten:bool)->Result<Expr>{
   if let Expr::Call{callee,arguments}=expr{
    if let Some((base,name))=field_callee(callee){
     let base=self.expr(base,locals,None)?;
     let field=Expr::Field{base:Box::new(base),name:name.to_owned()};
     let callable=self.infer(&field,locals).and_then(|t|concrete(&t).ok()).is_some_and(|t|t.name=="Fn");
     if !callable{
      let Expr::Field{base,..}=field else{unreachable!()};
      if let Some(receiver)=self.infer(&base,locals){
       let target=if self.traits.has_inherent(){self.traits.inherent_target(&receiver,name)?}else{None}
        .or_else(||builtin_inherent_target(&receiver,name).map(str::to_owned));
       if let Some(target)=target{
        let arguments=std::iter::once(*base).chain(arguments.iter().cloned()).collect();
        return self.expr_inner(&Expr::Call{callee:Box::new(Expr::Variable(target)),arguments},locals,expected,true);
       }
      }
     }
    }
   }
  if self.nominal{if let Some(e)=self.nominal_expr(expr,locals,expected)?{return Ok(e);}}
  Ok(match expr{
   Expr::Try(t)=>{
     let ret_ty=self.current_return_type.clone();
     let mut body_locals=locals.clone();
     let mut new_body;
     let mut inferred_body_ty=None;
     if t.of_matcher.is_some(){
      if let Some((Statement::Expr(tail),prefix))=t.body.split_last(){
       new_body=self.body(prefix,&mut body_locals,ret_ty.as_deref())?;
       inferred_body_ty=self.infer(tail,&body_locals);
       let new_tail=self.expr(tail,&body_locals,inferred_body_ty.as_deref())?;
       if inferred_body_ty.is_none(){inferred_body_ty=self.infer(&new_tail,&body_locals);}
       new_body.push(Statement::Expr(new_tail));
      }else{
       new_body=self.body(&t.body,&mut body_locals,ret_ty.as_deref())?;
      }
     }else if let Some((Statement::Expr(tail),prefix))=t.body.split_last(){
      new_body=self.body(prefix,&mut body_locals,ret_ty.as_deref())?;
      let new_tail=self.expr(tail,&body_locals,expected)?;
      inferred_body_ty=self.infer(&new_tail,&body_locals);
      new_body.push(Statement::Expr(new_tail));
     }else{
      new_body=self.body(&t.body,&mut body_locals,ret_ty.as_deref())?;
     }
     let mut eff_expected=expected.map(str::to_owned);
     let of_matcher=if let Some((s,of_e))=&t.of_matcher{
      let mut of_locals=locals.clone();
      if let Some(bt)=inferred_body_ty.clone(){of_locals.insert(s.clone(),bt);}
      let rw=self.expr(of_e,&of_locals,eff_expected.as_deref())?;
      if eff_expected.is_none(){eff_expected=self.infer(&rw,&of_locals);}
      Some((s.clone(),Box::new(rw)))
     }else{
      if eff_expected.is_none(){eff_expected=inferred_body_ty;}
      None
     };
     let catch_matcher=if let Some((s,ht,catch_e))=&t.catch_matcher{
      let mut c_locals=locals.clone();
      let tup_ty=Type{
       name:celc_parser::TUPLE_TYPE.into(),
       arguments:if *ht{vec![typ("atom"),typ("atom"),typ("String")]}else{vec![typ("atom"),typ("atom")]},
      };
      c_locals.insert(s.clone(),type_name(&tup_ty)?);
      let rw=self.expr(catch_e,&c_locals,eff_expected.as_deref())?;
      Some((s.clone(),*ht,Box::new(rw)))
     }else{None};
     let mut after_locals=locals.clone();
     let new_after=self.body(&t.after_body,&mut after_locals,ret_ty.as_deref())?;
     Expr::Try(Box::new(celc_parser::TryCatchExpr{
      body:new_body,
      of_matcher,
      catch_matcher,
      after_body:new_after,
     }))
    }
    Expr::Case{scrutinee,arms}=>{
    if let Some(uncons)=self.try_direct_list_uncons_case(scrutinee,arms,locals,expected)?{return Ok(uncons);}
    let (scrutinee,arms,array_coverage)=self.case_subject(scrutinee,arms,locals,expected)?;
    let branch_type=if expected.is_none(){self.case_list_context(&scrutinee,arms,locals).or_else(||self.case_u64_context(&scrutinee,arms,locals))}else{None};
    let expected=expected.or(branch_type.as_deref());
    let mut arms=self.rewrite_arms(&scrutinee,arms,locals,None,expected)?;
    if array_coverage{if let Some(last)=arms.last_mut(){last.pattern=Pattern::Wildcard;}}
    Expr::Case{scrutinee:Box::new(scrutinee),arms}
   }
   Expr::Integer(value)if *value>=0&&expected==Some("u64")=>Expr::UnsignedInteger(*value as u64),
   Expr::Unary{operator,operand} if operator=="try"=>{
    let mut hint=None;
    if let Some(expected)=expected{
     let mut call=operand.as_ref();while let Expr::Group(inner)|Expr::Unary{operator:_,operand:inner}=call{call=inner;}
     let template=if let Expr::Call{callee,..}=call{if let Expr::Variable(n)=callee.as_ref(){self.templates.get(n)}else{None}}else{None};
     let output=template.and_then(|f|f.output.clone()).or_else(||self.infer(operand,locals).and_then(|t|concrete(&t).ok()))
      .or_else(||if matches!(call,Expr::Call{callee,..}if matches!(callee.as_ref(),Expr::Variable(name)if matches!(name.as_str(),"heap_new"|"heap_unbox"|"own_new"|"own_unbox"|"shared_new"|"shared_get"|"shared_set"|"shared_swap"|"shared_add"))){concrete(expected).ok().map(|success|Type{name:"Result".into(),arguments:vec![success,typ("String")]})}else{None});
     if let Some(mut family)=output.filter(|t|matches!(t.name.as_str(),"Option"|"Result")&&!t.arguments.is_empty()){
      family.arguments[0]=concrete(expected)?;
      let variables=template.map(|f|f.type_params.iter().cloned().collect()).unwrap_or_default();
      hint=resolved_hint(&family,&variables,&HashMap::new());
     }
    }
    Expr::Unary{operator:operator.clone(),operand:Box::new(self.expr(operand,locals,hint.as_deref())?)}
   },
   Expr::Unary{operator,..} if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>expr.clone(),
   Expr::Unary{operator,operand} if celc_parser::list_patterns::pack_word_endian(operator).is_some()||celc_parser::list_patterns::is_to_u64_bits(operator)=>Expr::Unary{
    operator:operator.clone(),operand:Box::new(self.expr(operand,locals,None)?)
   },
   Expr::Unary{operator,operand}=>Expr::Unary{
    operator:operator.clone(),operand:Box::new(self.expr(operand,locals,expected)?)
   },
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     // A linked nominal field / Vec index has an exact declared type.
     // Feed that type to the RHS before specializing contextual literals.
     let destination=self.infer(left,locals);
     return Ok(Expr::Binary{
      operator:operator.clone(),
      left:Box::new(self.expr(left,locals,None)?),
      right:Box::new(self.expr(right,locals,destination.as_deref())?),
     });
    }
    if matches!(operator.as_str(),"=="|"!="|"=:="|"=/="){
     let lhs=self.infer(left,locals).and_then(|name|owned_comparison_type(&name));
     let rhs=self.infer(right,locals).and_then(|name|owned_comparison_type(&name));
     if let (Some(lhs),Some(rhs))=(lhs,rhs){
      if lhs==rhs{
       let left=self.expr(left,locals,None)?;
       let right=self.expr(right,locals,None)?;
       let comparison=Expr::Typed{ty:lhs,expression:Box::new(Expr::Call{
        callee:Box::new(Expr::Variable(list_patterns::MATCH_EQUAL.into())),
        arguments:vec![left,right],
       })};
       return Ok(if matches!(operator.as_str(),"!="|"=/="){
        Expr::Unary{operator:"!".into(),operand:Box::new(comparison)}
       }else{comparison});
      }
     }
    }
    // The expected RESULT type is only a sound operand hint for
    // same-type scalar arithmetic/logical operators. Comparisons
    // produce bool but accept numeric operands: passing expected
    // bool to their operands would specialize id(7) as id<bool>.
    let operand_hint=match operator.as_str(){
     "+"|"-"|"*"|"/"|"%"|"&&"|"||"|"band"|"bor"|"bxor"|"bsl"|"bsr"=>expected,
     _=>None,
    };
    Expr::Binary{
     operator:operator.clone(),
     left:Box::new(self.expr(left,locals,operand_hint)?),
     right:Box::new(self.expr(right,locals,operand_hint)?)
    }
   },
   Expr::Group(inner)=>Expr::Group(Box::new(self.expr(inner,locals,expected)?)),
   Expr::Field{base,name}=>Expr::Field{
    base:Box::new(self.expr(base,locals,None)?),name:name.clone()
   },
   Expr::Record{name,fields}=>{
    let tuple=expected.and_then(|ty|concrete(ty).ok())
     .filter(|ty|name==celc_parser::TUPLE_TYPE&&ty.name==*name&&ty.arguments.len()==fields.len());
    let declared=self.types.iter().find_map(|d|match d{
     TypeDecl::Struct(s) if s.name==*name=>Some(s.fields.clone()),_=>None,
    }).unwrap_or_default();
    Expr::Record{name:name.clone(),fields:fields.iter().enumerate().map(|(index,(name,value))|{
     let field_type=if let Some(tuple)=&tuple{Some(&tuple.arguments[index])}
      else{declared.iter().find(|field|field.name==*name).map(|field|&field.ty)};
     let expected=field_type.map(type_name).transpose()?;
     Ok((name.clone(),self.expr(value,locals,expected.as_deref())?))
    }).collect::<Result<Vec<_>>>()?}
   },
   Expr::Array(values)=>{
    if let Some(expected)=expected.filter(|name|list_literals::list_type(name).is_some()){
     let empty=Expr::Variable(format!("{LINKED_LIST}::Empty"));
     let list=values.iter().rev().cloned().fold(empty,|tail,head|list_patterns::prepend(LINKED_BUILD,head,tail));
     return self.expr(&list,locals,Some(expected));
    }
    if let Some(vec_elem)=expected.and_then(|t|concrete(t).ok())
     .filter(|t|t.name=="Vec"&&t.arguments.len()==1).and_then(|t|t.arguments.first().cloned())
    {
     let elem_name=type_name(&vec_elem)?;
     if values.is_empty(){
      return Ok(Expr::Call{callee:Box::new(Expr::Variable("vec_new".into())),arguments:vec![]});
     }
     let rewritten=values.iter().map(|v|self.expr(v,locals,Some(&elem_name))).collect::<Result<Vec<_>>>()?;
     return Ok(Expr::Call{callee:Box::new(Expr::Variable("vec_from".into())),arguments:vec![Expr::Array(rewritten)]});
    }
    let element=expected.and_then(|t|concrete(t).ok())
     .filter(|t|t.name=="Array").and_then(|t|t.arguments.first().cloned())
     .map(|t|type_name(&t)).transpose()?;
    Expr::Array(values.iter().map(|v|self.expr(v,locals,element.as_deref())).collect::<Result<Vec<_>>>()?)
   },
   Expr::MapLiteral(values)=>{
    let map=expected.and_then(|t|concrete(t).ok()).filter(|t|t.name=="Map");
    let key=map.as_ref().and_then(|t|t.arguments.first()).map(type_name).transpose()?;
    let value=map.as_ref().and_then(|t|t.arguments.get(1)).map(type_name).transpose()?;
    Expr::MapLiteral(values.iter().map(|(k,v)|Ok((self.expr(k,locals,key.as_deref())?,self.expr(v,locals,value.as_deref())?)))
     .collect::<Result<Vec<_>>>()?)
   }
   Expr::BinaryLiteral(values)=>Expr::BinaryLiteral(values.iter().map(|value|self.expr(value,locals,None)).collect::<Result<Vec<_>>>()?),
   Expr::Comprehension{output,qualifiers}=>{
    let mut scope=locals.clone();let mut rewritten=Vec::new();
    for qualifier in qualifiers{
     let qualifier=match qualifier{
      Qualifier::Generate{name,iterable}=>Qualifier::Generate{name:name.clone(),iterable:self.expr(iterable,&scope,None)?},
      Qualifier::MapGenerate{key,value,iterable}=>Qualifier::MapGenerate{key:key.clone(),value:value.clone(),iterable:self.expr(iterable,&scope,None)?},
      Qualifier::BinaryGenerate{name,iterable}=>Qualifier::BinaryGenerate{name:name.clone(),iterable:self.expr(iterable,&scope,None)?},
      Qualifier::Filter(value)=>Qualifier::Filter(self.expr(value,&scope,Some("bool"))?),
     };
     self.bind_qualifier(&qualifier,&mut scope)?;rewritten.push(qualifier);
    }
    let family=expected.and_then(|t|concrete(t).ok());
    let output=match output{
     ComprehensionOutput::List(value)=>{
      let hint=family.as_ref().filter(|t|t.name=="Vec").and_then(|t|t.arguments.first()).map(type_name).transpose()?;
      ComprehensionOutput::List(Box::new(self.expr(value,&scope,hint.as_deref())?))
     }
     ComprehensionOutput::Map{key,value}=>{
      let map=family.as_ref().filter(|t|t.name=="Map");
      let key_hint=map.and_then(|t|t.arguments.first()).map(type_name).transpose()?;
      let value_hint=map.and_then(|t|t.arguments.get(1)).map(type_name).transpose()?;
      ComprehensionOutput::Map{key:Box::new(self.expr(key,&scope,key_hint.as_deref())?),value:Box::new(self.expr(value,&scope,value_hint.as_deref())?)}
     }
     ComprehensionOutput::Binary(values)=>ComprehensionOutput::Binary(values.iter()
      .map(|value|self.expr(value,&scope,None)).collect::<Result<Vec<_>>>()?),
    };
    Expr::Comprehension{output,qualifiers:rewritten}
   }
   Expr::Index{base,index}=>Expr::Index{
    base:Box::new(self.expr(base,locals,None)?),index:Box::new(self.expr(index,locals,None)?),
   },
   Expr::Slice{base,start,end}=>Expr::Slice{
    base:Box::new(self.expr(base,locals,None)?),
    start:start.as_ref().map(|s|self.expr(s,locals,None).map(Box::new)).transpose()?,
    end:end.as_ref().map(|s|self.expr(s,locals,None).map(Box::new)).transpose()?,
   },
   Expr::Call{callee,arguments}=>{
    if matches!(callee.as_ref(),Expr::Variable(n)if n=="fn_ref"){
     if let Some(Expr::Variable(target))=arguments.first(){if self.templates.contains_key(target){
      let inferred=if expected.is_none(){self.lambda_hint(expr,locals,None)}else{None};
      return self.reference(target,&[],&arguments[1..],locals,expected.or(inferred.as_deref()));
     }}
     if let Some(Expr::Typed{ty,expression})=arguments.first(){
      if let Expr::Variable(target)=expression.as_ref(){
       if self.templates.contains_key(target){
        return self.reference(target,&ty.arguments,&arguments[1..],locals,expected);
       }
      }
     }
    }
    let (call_name,explicit_type_args):(Option<&str>,&[Type])=match callee.as_ref(){
     Expr::Variable(name)=>(Some(name.as_str()),&[]),
     Expr::Typed{ty,expression}=>match expression.as_ref(){
      Expr::Variable(name) if self.templates.contains_key(name)=>(Some(name.as_str()),ty.arguments.as_slice()),
      _ =>(None,&[]),
     },
     _ =>(None,&[]),
    };
    if let Some(name) = call_name {
     if arguments.len() == 2 && (name == "keysort" || name.ends_with("__keysort")) {
      fn strip_group(mut e: &Expr) -> &Expr {
       while let Expr::Group(inner) = e { e = inner; }
       e
      }
      let target_suffix = match strip_group(&arguments[1]) {
       Expr::Integer(1) | Expr::UnsignedInteger(1) => Some("keysort_first_result"),
       Expr::Integer(2) | Expr::UnsignedInteger(2) => Some("keysort_second_result"),
       Expr::Integer(_) | Expr::UnsignedInteger(_) => Some("keysort_invalid_pos"),
       _ => None,
      };
      if let Some(suffix) = target_suffix {
       let prefix = &name[..name.len() - "keysort".len()];
       let target_name = format!("{prefix}{suffix}");
       if self.templates.contains_key(&target_name) {
        let inner_callee = if explicit_type_args.is_empty() {
         Expr::Variable(target_name)
        } else {
         Expr::Typed {
          ty: Type { name: target_name.clone(), arguments: explicit_type_args.to_vec() },
          expression: Box::new(Expr::Variable(target_name)),
         }
        };
        let inner_call = Expr::Call {
         callee: Box::new(inner_callee),
         arguments: vec![arguments[0].clone()],
        };
        return self.expr(&inner_call, locals, expected);
       }
      }
     }
     if arguments.len() == 1 {
      let hash_target = if name == "dedup" || name.ends_with("__dedup") {
       Some(("dedup", "dedup_hash", false))
      } else if name == "uniq" || name.ends_with("__uniq") {
       Some(("uniq", "uniq_hash", false))
      } else if name == "get_keys" || name.ends_with("__get_keys") {
       Some(("get_keys", "get_keys_hash", true))
      } else {
       None
      };
      if let Some((base_suffix, hash_suffix, pair_first_key)) = hash_target {
       let prefix = &name[..name.len() - base_suffix.len()];
       let target_name = format!("{prefix}{hash_suffix}");
       if self.templates.contains_key(&target_name) {
        let key_ty = if !explicit_type_args.is_empty() {
         explicit_type_args.first().cloned()
        } else {
         self.infer(&arguments[0], locals)
          .and_then(|s| concrete(&s).ok())
          .filter(|t| t.name == "Vec" && t.arguments.len() == 1)
          .and_then(|mut t| {
           let elem = t.arguments.pop()?;
           if pair_first_key {
            (elem.name == celc_parser::TUPLE_TYPE && elem.arguments.len() == 2)
             .then(|| elem.arguments.into_iter().next())
             .flatten()
           } else {
            Some(elem)
           }
          })
        };
        if let Some(kty) = key_ty {
         let map_probe = Type {
          name: "Map".into(),
          arguments: vec![callable_placeholder(&kty), typ("bool")],
         };
         let defs = self.types.iter().cloned().map(|mut d| {
          match &mut d {
           TypeDecl::Struct(s) => for p in &mut s.fields { p.ty = callable_placeholder(&p.ty); },
           TypeDecl::Enum(e) => for v in &mut e.variants { v.payload = v.payload.as_ref().map(callable_placeholder); },
          }
          d
         }).collect::<Vec<_>>();
         if super::sum_layout::ValueShape::parse_with_defs(&map_probe, &defs).is_ok() {
          let inner_callee = if explicit_type_args.is_empty() {
           Expr::Variable(target_name)
          } else {
           Expr::Typed {
            ty: Type { name: target_name.clone(), arguments: explicit_type_args.to_vec() },
            expression: Box::new(Expr::Variable(target_name)),
           }
          };
          let inner_call = Expr::Call {
           callee: Box::new(inner_callee),
           arguments: vec![arguments[0].clone()],
          };
          return self.expr(&inner_call, locals, expected);
         }
        }
       }
      }
     }
    }
    let inferred_list=if call_name==Some(LINKED_BUILD)&&expected.is_none(){
     Some(self.infer_list_link(arguments,locals).ok_or_else(||Error(
      "cannot infer list element type; provide List<T> context".into()
     ))?)
    }else{None};
    let expected=expected.or(inferred_list.as_deref());
    let template=call_name.and_then(|name|self.templates.get(name)).cloned();
    let signature=call_name.and_then(|name|self.signatures.get(name)).cloned()
     .or_else(||self.nominal.then(||self.actor_signature(callee)).flatten())
     .or_else(||self.infer(callee,locals).and_then(|t|concrete(&t).ok()).filter(|t|t.name=="Fn").map(|mut t|{let out=t.arguments.pop();(t.arguments,out)}))
     .or_else(||call_name.and_then(|name|self.enum_constructor(name))
      .map(|(owner,payload)|(payload.cloned().into_iter().collect(),Some(typ(owner)))));
    // Gather constraints before recursively specializing child calls.
    // This also propagates Option<T>/Result<T,E> contextual arguments
    // into an inner generic call, without guessing an erased ABI.
    let mut hints=HashMap::<String,String>::new();
    if let Some(template)=&template{
     let variables=template.type_params.iter().cloned()
      .collect::<HashSet<_>>();
     if !explicit_type_args.is_empty(){
      if explicit_type_args.len()!=template.type_params.len(){
       return fail(format!("generic {} type argument count mismatch",template.name));
      }
      for (param,arg) in template.type_params.iter().zip(explicit_type_args){
       hints.insert(param.clone(),type_name(arg)?);
      }
     }
     if let (Some(expected),Some(output))=(expected,&template.output){
      bind_formal(output,expected,&variables,&mut hints)?;
     }
     for (parameter,arg) in template.params.iter().zip(arguments.iter()){
      if deferred_numeric_literal(arg){continue;}
      let hint=resolved_hint(&parameter.ty,&variables,&hints)
       .or_else(||self.list_argument_hint(&parameter.ty,arg,locals));
      if let Some(actual)=self.infer_argument(arg,locals,hint.as_deref()){
       bind_formal(&parameter.ty,&actual,&variables,&mut hints)?;
      }
     }
     for (parameter,arg) in template.params.iter().zip(arguments){
      if let Some(actual)=self.lambda_hint(arg,locals,Some((&parameter.ty,&variables,&hints))){
       bind_formal(&parameter.ty,&actual,&variables,&mut hints)?;
      }
     }
     // A later argument can establish T for an earlier empty List<T>.
     if template.params.iter().any(|parameter|parameter.ty.name==LINKED_LIST){
      for (parameter,arg) in template.params.iter().zip(arguments){
       if resolved_hint(&parameter.ty,&variables,&hints).is_some(){continue;}
       let hint=self.list_argument_hint(&parameter.ty,arg,locals);
       if let Some(actual)=self.infer_argument(arg,locals,hint.as_deref()){
        bind_formal(&parameter.ty,&actual,&variables,&mut hints)?;
       }
      }
     }
    }
    if let Some(template)=&template{self.traits.infer_bindings(&template.type_params,&template.type_bounds,&template.where_clause,&mut hints)?;}
    let mut args=Vec::with_capacity(arguments.len());
    let shared_payload=call_name.and_then(|name|self.shared_payload(name,arguments,locals,expected));
    for (index,arg) in arguments.iter().enumerate(){
     let map_argument=if matches!(call_name,Some("map_put"|"map_get"|"map_has"|"map_remove"))&&index>0{
      arguments.first().and_then(|first|self.infer(first,locals)).and_then(|t|concrete(&t).ok())
       .filter(|t|t.name=="Map").and_then(|t|t.arguments.get(index-1).cloned()).map(|t|type_name(&t)).transpose()?
     }else{None};
     let vector_element=if matches!(call_name,Some("vec_push"|"vec_insert")){
      arguments.first().and_then(|first|self.infer(first,locals))
       .and_then(|t|concrete(&t).ok()).filter(|t|t.name=="Vec")
       .and_then(|t|t.arguments.first().cloned()).and_then(|t|type_name(&t).ok())
     }else{None};
     let string_argument=match call_name{
      Some("str_push"|"str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_eq"|"str_concat")=>index<=1,
      Some("str_insert")=>index==0||index==2,
      Some("str_replace_range")=>index==0||index==3,
      Some("str_remove_range"|"str_truncate"|"str_clear"|"str_is_empty"|"str_slice"|"str_clone"|"str_len")=>index==0,
      _=>false,
     };
     let sum_payload=if index==0{
      expected.and_then(|name|concrete(name).ok()).and_then(|family|{
       let slot=match (family.name.as_str(),call_name){
        ("Option",Some("Some"))|("Result",Some("Ok"))=>0,
        ("Result",Some("Err"))=>1,_=>return None,
       };
       family.arguments.get(slot).and_then(|payload|type_name(payload).ok())
      })
     }else{None};
     let vector_literal=if call_name==Some("vec_from")&&index==0{
      expected.and_then(|t|concrete(t).ok()).filter(|t|t.name=="Vec").and_then(|t|t.arguments.first().cloned()).and_then(|element|if let Expr::Array(values)=arg{type_name(&Type{name:"Array".into(),arguments:vec![element,typ(&values.len().to_string())]}).ok()}else{None})
     }else{None};
     let arg_expected=if vector_literal.is_some(){vector_literal}else if shared_payload.is_some()&&match call_name{Some("shared_new")=>index==0,Some("shared_set"|"shared_swap"|"shared_add")=>index==1,_=>false}{shared_payload.clone()
     }else if map_argument.is_some(){map_argument
     }else if match call_name{
       Some("binary_concat"|"binary_extend")=>index<=1,
       Some("binary_push"|"binary_slice"|"binary_clear")=>index==0,
       _=>false,
      }{Some("Binary".to_owned())
     }else if string_argument{
      Some("String".to_owned())
     }else if call_name==Some("clone")&&arguments.len()==1{
      expected.map(str::to_owned)
     }else if sum_payload.is_some(){
      sum_payload
     }else if vector_element.is_some()&&
        ((call_name==Some("vec_push")&&index==1)||(call_name==Some("vec_insert")&&index==2)){
      vector_element
     }else if let Some(template)=&template{
      template.params.get(index).and_then(|p|
       resolved_hint(&p.ty,&template.type_params.iter().cloned().collect(),&hints)
        .or_else(||self.list_argument_hint(&p.ty,arg,locals))
      )
     }else{
      signature.as_ref().and_then(|(parameters,_)|
       parameters.get(index).and_then(|p|type_name(p).ok())
      )
     };
     if index==0&&first_arg_rewritten{
      args.push(arg.clone());
     }else{
      args.push(self.expr(arg,locals,arg_expected.as_deref())?);
     }
    }
    let rewritten_callee=match callee.as_ref(){
     Expr::Variable(name) if template.is_some()=>
      Expr::Variable(self.request_with_args(name,explicit_type_args,&args,locals,expected)?),
     Expr::Typed{expression,..} if template.is_some()=>{
      let Expr::Variable(name)=expression.as_ref() else{unreachable!()};
      Expr::Variable(self.request_with_args(name,explicit_type_args,&args,locals,expected)?)
     }
     other=>self.expr(other,locals,None)?,
    };
    Expr::Call{callee:Box::new(rewritten_callee),arguments:args}
   }
   other=>other.clone(),
  })
 }
 fn body(&mut self,body:&[Statement],
  locals:&mut HashMap<String,String>,return_type:Option<&str>
 )->Result<Vec<Statement>>{
  self.body_tail(body,locals,return_type,false)
 }
 // Keep explicit return context in every nested block, but only the
 // function body's final expression is an implicit return value.
 fn body_tail(&mut self,body:&[Statement],
  locals:&mut HashMap<String,String>,return_type:Option<&str>,tail_returns:bool
 )->Result<Vec<Statement>>{
  let mut result=Vec::with_capacity(body.len());
  for (index,statement) in body.iter().enumerate(){
   result.push(match statement{
    Statement::Let{name,ty,value}=>{
     let mut infer_subject=false;
     let value=if let Expr::Call{callee,arguments}=value{
      if matches!(callee.as_ref(),Expr::Variable(marker) if marker==list_patterns::MATCH_SUBJECT){
       let [value]=arguments.as_slice()else{return fail("pattern binding expects one value");};
       infer_subject=true;
       value
      }else{value}
     }else{value};
     let declared=ty.as_ref().map(type_name).transpose()?;
     let value=self.expr(value,locals,declared.as_deref())?;
     let kind=if let Some(kind)=declared{kind}else{
      // An unrelated operation can wait for the ordinary HIR checker. This
      // marker is scope metadata only and cannot become a concrete instance.
      match self.infer(&value,locals){Some(kind)=>kind,None if self.nominal=>"<deferred-to-hir>".into(),None=>return fail(format!("cannot infer local {name} in generic profile"))}
     };
     if locals.contains_key(name){
      return fail(format!("generic specialization shadows local {name}"));
     }
     let ty=ty.clone().or_else(||infer_subject.then(||concrete(&kind).ok()).flatten());
     locals.insert(name.clone(),kind);
     Statement::Let{name:name.clone(),ty,value}
    }
    Statement::Expr(expr)=>{
     let expected=if tail_returns&&index+1==body.len(){return_type}else{None};
     Statement::Expr(self.expr(expr,locals,expected)?)
    }
    Statement::Return(value)=>Statement::Return(
     value.as_ref().map(|e|self.expr(e,locals,return_type)).transpose()?
    ),
    Statement::Block(inner)=>{
     Statement::Block(self.body(inner,&mut locals.clone(),return_type)?)
    }
    Statement::If{condition,then_body,else_body}=>Statement::If{
     condition:self.expr(condition,locals,Some("bool"))?,
     then_body:self.body(then_body,&mut locals.clone(),return_type)?,
     else_body:self.body(else_body,&mut locals.clone(),return_type)?,
    },
    Statement::While{condition,body}=>Statement::While{
     condition:self.expr(condition,locals,Some("bool"))?,
     body:self.body(body,&mut locals.clone(),return_type)?,
    },
    Statement::For{name,iterable,body}=>{
     let iterable=self.expr(iterable,locals,None)?;
     let sequence=self.infer(&iterable,locals).and_then(|ty|concrete(&ty).ok())
      .ok_or_else(||Error("cannot infer for iterable type in generic profile".into()))?;
     if !matches!(sequence.name.as_str(),"Array"|"Slice"|"Vec"){
      return fail("for traversal requires an array, slice or Vec");
     }
     let element=sequence.arguments.first().ok_or_else(||Error("for iterable has no element type".into()))?;
     let mut inner=locals.clone();
     if name!="_"{
      if inner.contains_key(name){return fail(format!("for binding shadows local {name}"));}
      inner.insert(name.clone(),type_name(element)?);
     }
     Statement::For{name:name.clone(),iterable,body:self.body(body,&mut inner,return_type)?}
    }
    Statement::Break=>Statement::Break,
    Statement::Continue=>Statement::Continue,
    Statement::Match{scrutinee,arms}=>{
     if let Some(uncons)=self.try_direct_list_uncons_stmt(scrutinee,arms,locals,return_type)?{result.push(uncons);continue;}
     let (scrutinee,arms,array_coverage)=self.case_subject(scrutinee,arms,locals,None)?;
     let mut arms=self.rewrite_arms(&scrutinee,arms,locals,return_type,None)?;
     if array_coverage{if let Some(last)=arms.last_mut(){last.pattern=Pattern::Wildcard;}}
     Statement::Match{scrutinee,arms}
    }
   });
  }
  Ok(result)
 }
 fn pattern_payload(&self,shape:&Type,variant:&str)->Option<Type>{
  match (shape.name.as_str(),variant){
   ("Option","Some")|("Result","Ok")=>shape.arguments.first().cloned(),
   ("Result","Err")=>shape.arguments.get(1).cloned(),
   _ if self.nominal=>self.enum_payload(shape,variant).flatten(),
   _=>self.enum_constructor(&format!("{}::{variant}",shape.name)).and_then(|(_,payload)|payload.cloned()),
  }
 }
 fn arm_locals(&self,locals:&HashMap<String,String>,shape:Option<&Type>,pattern:&Pattern)->Result<HashMap<String,String>>{
      let mut arm_locals=locals.clone();
      if let (Some(shape),Pattern::Variant{name,binding:Some(binding)})=
       (shape,pattern){
       let variant=match name.rsplit_once("::"){
        None=>Some(name.as_str()),
        Some((owner,variant)) if owner==shape.name=>Some(variant),
        _=>None,
       };
       let payload=variant.and_then(|variant|self.pattern_payload(shape,variant));
       if let Some(payload)=payload{
        if binding!="_"{
         if arm_locals.contains_key(binding){
          return fail(format!("generic pattern binding shadows local {binding}"));
         }
         arm_locals.insert(binding.clone(),type_name(&payload)?);
        }
       }
      }
      Ok(arm_locals)
 }
 fn rewrite_arms(&mut self,scrutinee:&Expr,arms:&[MatchArm],locals:&HashMap<String,String>,
  return_type:Option<&str>,expected:Option<&str>)->Result<Vec<MatchArm>>{
     let shape=self.infer(scrutinee,locals).and_then(|ty|concrete(&ty).ok());
     arms.iter().map(|arm|{
      let mut arm_locals=self.arm_locals(locals,shape.as_ref(),&arm.pattern)?;
      let pattern=if self.nominal{match (&arm.pattern,shape.as_ref()){
       (Pattern::Variant{name,binding},Some(ty))if !ty.arguments.is_empty()&&nominal::parameters(&ty.name,&self.types).is_some()=>{
        let(owner,variant)=name.rsplit_once("::").ok_or_else(||Error("generic enum patterns require a qualified variant".into()))?;
        if owner!=ty.name{return fail("generic enum pattern names a different type");}
        Pattern::Variant{name:format!("{}::{variant}",nominal::instance_name(ty)?),binding:binding.clone()}
       },_=>arm.pattern.clone(),
      }}else{arm.pattern.clone()};
      let body=if let (Some(expected),Some((Statement::Expr(value),prefix)))=(expected,arm.body.split_last()){
       let mut body=self.body(prefix,&mut arm_locals,return_type)?;
       body.push(Statement::Expr(self.expr(value,&arm_locals,Some(expected))?));
       body
      }else{self.body(&arm.body,&mut arm_locals,return_type)?};
      Ok(MatchArm{pattern,body})
     }).collect()
 }
 fn rewrite_function(&mut self,mut function:Function,force:bool)->Result<Function>{
  function.where_clause.clear();
  let references_templates=contains_generic_call(&function.body,&self.templates);
  if !references_templates && !force{return Ok(function);}
  let mut locals=HashMap::new();
  for parameter in &function.params{
   locals.insert(parameter.name.clone(),type_name(&parameter.ty)?);
  }
  let returned=function.output.as_ref().map(type_name).transpose()?;
  let prev_ret=std::mem::replace(&mut self.current_return_type,returned.clone());
  let res=self.body_tail(&function.body,&mut locals,returned.as_deref(),true);
  self.current_return_type=prev_ret;
  function.body=res?;
  Ok(function)
 }
}
/// Expand reachable generic functions into concrete ordinary functions.
/// Invoked before HIR and by standalone MIR/LLVM entry points.
fn builtin_inherent_target(receiver:&str,name:&str)->Option<&'static str>{
 let r=receiver.trim_start_matches('&');
 if r.starts_with('['){return (name=="len").then_some("len");}
 let ty=concrete(r).ok()?;
 match ty.name.as_str(){
  "Vec"=>match name{
   "len"=>Some("len"),"is_empty"=>Some("vec_is_empty"),"capacity"=>Some("vec_capacity"),"clone"=>Some("vec_clone"),
   "push"=>Some("vec_push"),"pop"=>Some("vec_pop"),"insert"=>Some("vec_insert"),"remove"=>Some("vec_remove"),
   "reserve"=>Some("vec_reserve"),"clear"=>Some("vec_clear"),"extend"=>Some("vec_extend"),
   "truncate"=>Some("vec_truncate"),"reverse"=>Some("vec_reverse"),"swap"=>Some("vec_swap"),_=>None,
  },
  "Map"=>match name{
   "len"=>Some("len"),"is_empty"=>Some("map_is_empty"),"get"=>Some("map_get"),"at"=>Some("map_at"),"put"=>Some("map_put"),
   "has"=>Some("map_has"),"remove"=>Some("map_remove"),"clear"=>Some("map_clear"),_=>None,
  },
  "String"=>match name{
   "len"=>Some("str_len"),"eq"=>Some("str_eq"),"concat"=>Some("str_concat"),"slice"=>Some("str_slice"),"clone"=>Some("str_clone"),
   "push"=>Some("str_push"),"insert"=>Some("str_insert"),"remove_range"=>Some("str_remove_range"),"replace_range"=>Some("str_replace_range"),
   "truncate"=>Some("str_truncate"),"clear"=>Some("str_clear"),"contains"=>Some("str_contains"),"starts_with"=>Some("str_starts_with"),
   "ends_with"=>Some("str_ends_with"),"find"=>Some("str_find"),"is_empty"=>Some("str_is_empty"),_=>None,
  },
  "Binary"=>match name{
   "len"=>Some("len"),"push"=>Some("binary_push"),"concat"=>Some("binary_concat"),
   "slice"=>Some("binary_slice"),"extend"=>Some("binary_extend"),"clear"=>Some("binary_clear"),_=>None,
  },
  "Array"|"Slice"=>(name=="len").then_some("len"),
  _=>None,
 }
}
fn builtin_inherent_return(receiver:&str,name:&str)->Option<String>{
 let r=receiver.trim_start_matches('&');
 if r.starts_with('['){return (name=="len").then(||"u64".into());}
 let ty=concrete(r).ok()?;
 match ty.name.as_str(){
  "Vec"=>match name{
   "len"|"capacity"=>Some("u64".into()),
   "is_empty"=>Some("bool".into()),
   "clone"=>Some(r.to_owned()),
   "pop"=>ty.arguments.first().and_then(|t|type_name(t).ok()).map(|t|format!("Option<{t}>")),
   "remove"=>ty.arguments.first().and_then(|t|type_name(t).ok()),
   _=>None,
  },
  "Map"=>match name{
   "len"=>Some("u64".into()),
   "has"|"is_empty"=>Some("bool".into()),
   "at"=>(ty.arguments.len()==2).then(||type_name(&Type{name:celc_parser::TUPLE_TYPE.into(),arguments:ty.arguments}).ok()).flatten(),
   "get"|"remove"=>ty.arguments.get(1).and_then(|t|type_name(t).ok()).map(|t|format!("Option<{t}>")),
   _=>None,
  },
  "String"=>match name{
   "len"=>Some("u64".into()),
   "eq"|"contains"|"starts_with"|"ends_with"|"is_empty"=>Some("bool".into()),
   "concat"|"slice"|"clone"=>Some("String".into()),
   "find"=>Some("Option<u64>".into()),
   _=>None,
  },
  "Binary"=>match name{
   "len"=>Some("u64".into()),
   "concat"|"slice"=>Some("Binary".into()),
   _=>None,
  },
  "Array"|"Slice"=>(name=="len").then(||"u64".into()),
  _=>None,
 }
}
pub fn specialize(program:&Program)->Result<Program>{
 celc_parser::ast_budget::validate_program(program).map_err(|e|Error(e.message))?;
 let normalized=celc_parser::local_infer::normalize_program(program);
 let program=normalized.as_ref().unwrap_or(program);
 let mut result=if nominal::needed(program){nominal::prepare(program)?}else{specialize_inner(program)?};
 if let Some(after)=celc_parser::local_infer::normalize_program(&result){
  result=if nominal::needed(&after){nominal::prepare(&after)?}else{after};
 }
 celc_parser::ast_budget::validate_program(&result).map_err(|e|Error(e.message))?;
 Ok(result)
}
fn specialize_inner(program:&Program)->Result<Program>{
 let mut state=State{
  types:program.types.clone(),
  templates:HashMap::new(),signatures:HashMap::new(),
  used_names:HashSet::new(),seen:HashSet::new(),
  instances:HashMap::new(),
  todo:VecDeque::new(),
  actors:program.items.iter().filter_map(|item|if let Item::Actor(a)=item{Some((a.name.clone(),a.clone()))}else{None}).collect(),
  nominal:nominal::needed(program),traits:crate::traits::Registry::from_program(program),
  current_return_type:None,
 };
 if state.nominal{for a in state.actors.values(){state.types.push(TypeDecl::Struct(celc_parser::StructDecl{
  name:a.name.clone(),type_params:a.type_params.clone(),type_bounds:a.type_bounds.clone(),where_clause:a.where_clause.clone(),public:false,
  fields:vec![celc_parser::Parameter{name:"__capability".into(),ty:typ("u64")}],
 }));}}
 for name in celc_parser::value_builtins::NAMES{let(args,result)=celc_parser::value_builtins::signature(name).unwrap();state.signatures.insert((*name).into(),(args,Some(result)));state.used_names.insert((*name).into());}
 for item in &program.items{
  match item{
   Item::Function(function)=>{
    state.traits.validate_requirements(&function.type_params,&function.type_bounds,&function.where_clause,program)?;
    if function.type_params.is_empty(){state.traits.finish_requirements(&[],&[],&function.where_clause,&mut HashMap::new())?;}
    if function.name.starts_with(PREFIX){
     return fail(format!("reserved generic specialization symbol prefix: {}",function.name));
    }
    if !state.used_names.insert(function.name.clone()){
     return fail(format!("duplicate function: {}",function.name));
    }
    if function.type_params.is_empty(){
     state.signatures.insert(function.name.clone(),(
      function.params.iter().map(|p|p.ty.clone()).collect(),
      function.output.clone()
     ));
    }else{
     if !symbol(&function.name)||function.type_params.iter().any(|p|
      !symbol(p)||builtin_type_name(p)||p.starts_with("__cel_")&&!celc_parser::is_inferred_lambda_type(p)
     ){
      return fail("generic type parameters require distinct non-scalar identifiers");
     }
     validate_template_signature(function,&state.types,&state.traits)?;
     state.templates.insert(function.name.clone(),function.clone());
    }
   }
   Item::Actor(_)=>{},
  }
 }
 // No generic declaration: preserve all existing non-generic
 // language paths byte-for-byte, including Actor, async and
 // aggregate-typed functions beyond the scalar profile.
 if state.templates.is_empty()&&!state.nominal{return Ok(program.clone());}
 let mut items=Vec::new();
 for item in &program.items{
  match item{
   Item::Function(f) if !f.type_params.is_empty()=>{},
   Item::Function(f)=>items.push(Item::Function(
    state.rewrite_function(f.clone(),state.nominal)?
   )),
   Item::Actor(actor)=>{
    if !actor.type_params.is_empty(){continue;}
    let mut actor=actor.clone();
    let state_type=format!("{PREFIX}actor_state_{}",actor.name);
    state.types.push(TypeDecl::Struct(celc_parser::StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:state_type.clone(),fields:actor.state.iter().map(|field|celc_parser::Parameter{name:field.name.clone(),ty:field.ty.clone()}).collect(),public:false}));
    if state.nominal{let initial_locals=actor.params.iter().map(|p|Ok((p.name.clone(),type_name(&p.ty)?))).collect::<Result<HashMap<_,_>>>()?;
     for field in &mut actor.state{field.initial=state.expr(&field.initial,&initial_locals,Some(&type_name(&field.ty)?))?;}
    }
    for handler in &mut actor.handlers{
     if !handler.type_params.is_empty(){return fail("Actor Handler signatures must remain concrete");}
     if state.nominal||contains_generic_call(&handler.body,&state.templates){
      let mut locals=handler.params.iter().map(|parameter|Ok((parameter.name.clone(),type_name(&parameter.ty)?))).collect::<Result<HashMap<_,_>>>()?;
      locals.insert("state".into(),state_type.clone());
      let returned=handler.output.as_ref().map(type_name).transpose()?;
      handler.body=state.body_tail(&handler.body,&mut locals,returned.as_deref(),true)?;
     }
    }
    if actor.upgrades.iter().any(|upgrade|contains_generic_call(&upgrade.body,&state.templates)){return fail("generic calls in native upgrade hooks remain unsupported");}
    items.push(Item::Actor(actor));
   },
  }
 }
 while let Some((name,bindings,generated))=state.todo.pop_front(){
  let original=state.templates.get(&name).ok_or_else(||
   Error("generic template vanished during specialization".into())
  )?.clone();
  let mut instance=original.clone();
  instance.name=generated;
  instance.type_params.clear();
  instance.type_bounds.clear();instance.where_clause.clear();
  instance.params=original.params.iter().map(|p|Ok(
   celc_parser::Parameter{name:p.name.clone(),
    ty:substitute(&p.ty,&bindings)?}
  )).collect::<Result<Vec<_>>>()?;
  instance.output=original.output.as_ref()
   .map(|ty|substitute(ty,&bindings)).transpose()?;
  fn substitute_expr_types(
   expr:&mut Expr,bindings:&HashMap<String,String>
  )->Result<()>{
   if let Expr::Typed{ty,expression}=expr{
    *ty=substitute(ty,bindings)?;
    return substitute_expr_types(expression,bindings);
   }
   if let Expr::Case{scrutinee,arms}=expr{
    substitute_expr_types(scrutinee,bindings)?;
    for arm in arms{substitute_body_types(&mut arm.body,bindings)?;}
    return Ok(());
   }
   if let Expr::Try(t)=expr{
    substitute_body_types(&mut t.body,bindings)?;
    if let Some((_,e))=&mut t.of_matcher{substitute_expr_types(e,bindings)?;}
    if let Some((_,_,e))=&mut t.catch_matcher{substitute_expr_types(e,bindings)?;}
    substitute_body_types(&mut t.after_body,bindings)?;
    return Ok(());
   }
   let mut err:Option<Error>=None;
   celc_parser::ast_walk::children(expr,&mut |child|{
    if err.is_none(){
     if let Err(e)=substitute_expr_types(child,bindings){err=Some(e);}
    }
   });
   if let Some(e)=err{return Err(e);}
   Ok(())
  }
  fn substitute_body_types(
   body:&mut [Statement],bindings:&HashMap<String,String>
  )->Result<()>{
   for stmt in body{
    match stmt{
      Statement::Let{ty,value,..}=>{
       if let Some(t)=ty{*t=substitute(t,bindings)?;}
       substitute_expr_types(value,bindings)?;
      }
     Statement::Expr(value)|Statement::Return(Some(value))=>
      substitute_expr_types(value,bindings)?,
     Statement::Block(body)=>substitute_body_types(body,bindings)?,
     Statement::While{condition,body}=>{
      substitute_expr_types(condition,bindings)?;
      substitute_body_types(body,bindings)?;
     }
     Statement::For{iterable,body,..}=>{
      substitute_expr_types(iterable,bindings)?;
      substitute_body_types(body,bindings)?;
     }
     Statement::If{condition,then_body,else_body}=>{
      substitute_expr_types(condition,bindings)?;
      substitute_body_types(then_body,bindings)?;
      substitute_body_types(else_body,bindings)?;
     }
     Statement::Match{scrutinee,arms}=>{
      substitute_expr_types(scrutinee,bindings)?;
      for arm in arms{substitute_body_types(&mut arm.body,bindings)?;}
     }
     Statement::Return(None)|Statement::Break|Statement::Continue=>{},
    }
   }
   Ok(())
  }
  if state.nominal{nominal::substitute_body(&mut instance.body,&bindings)?;}else{substitute_body_types(&mut instance.body,&bindings)?;}
  items.push(Item::Function(state.rewrite_function(instance,true)?));
 }
 // Keep entry source order, and append stable specialization discovery
 // order. Never leave template declarations unresolved in LLVM input.
 Ok(Program{aliases:Vec::new(),traits:program.traits.clone(),impls:program.impls.clone(),module:program.module.clone(),imports:program.imports.clone(),types:program.types.clone(),items,spans:program.spans.clone()})
}
#[cfg(test)]
mod tests{
 #[test]
 fn async_generic_instances_preserve_suspension_flags_bounds_and_reuse(){
  let program=celc_parser::parse("async echo<T>(value:T):T -> return value. async forward<T>(value:T):T -> return await echo(value). async main():String -> a=await forward(\"kept\"),b=await echo(\"second\"),return a.").unwrap();
  let output=specialize(&program).unwrap();
  let instances=output.items.iter().filter_map(|item|match item{Item::Function(function) if function.name.starts_with(PREFIX)=>Some(function),_=>None}).collect::<Vec<_>>();
  assert_eq!(instances.len(),2);assert!(instances.iter().all(|function|function.is_async&&function.type_params.is_empty()));
  for invalid in ["async integer<T:Integer>(value:T):T -> return value. async main():bool -> return await integer(true).","async free<T>():T -> return free(). async main() -> await free()."]{
   assert!(specialize(&celc_parser::parse(invalid).unwrap()).is_err());
  }
 }
 use super::*;
 use celc_parser::parse;
 #[test]
 fn scalar_generics_keep_array_lengths_slice_elements_and_literal_context(){
  let program=parse(r#"
   id<T>(value:T):T -> value.
   first<T>(values:[T;2]):T -> values[0].
   head<T>(values:[T]):T -> values[0].
   make():[u64;2] -> [id(7),id(9)].
   read(values:[u64]):u64 -> head(values).
   value():u64 -> first(make()).
  "#).unwrap();
  let expanded=specialize(&program).unwrap();
  for name in ["__cel_mono_id__u64","__cel_mono_first__u64","__cel_mono_head__u64"]{
   assert!(expanded.items.iter().any(|item|matches!(item,Item::Function(f) if f.name==name)),"{name}");
  }
  crate::nested::lower(&expanded).unwrap();
 }
 #[test]
 fn scalar_generics_preserve_nominal_declarations_and_field_context(){
  let program=parse(r#"
   struct Count{value:u64}
   enum Reading{Missing,Number(u64)}
   id<T>(value:T):T -> value.
   make():Count -> Count{value:id(7)}.
   reading():Reading -> Reading::Number(id(9)).
   read(count:Count):u64 -> id(count.value).
  "#).unwrap();
  let expanded=specialize(&program).unwrap();
  assert_eq!(expanded.types,program.types);
  assert!(expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__u64"
  )));
  assert!(!expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__i64"
  )));
  crate::nested::lower(&expanded).unwrap();
 }
 #[test]
 fn nested_generic_descriptors_round_trip_and_reject_unbalanced_types(){
  let nested=Type{
   name:"Option".into(),arguments:vec![Type{
    name:"Result".into(),arguments:vec![
     Type{name:"u64".into(),arguments:vec![]},
     Type{
      name:"Option".into(),
      arguments:vec![Type{name:"bool".into(),arguments:vec![]}]
     },
    ]
   }]
  };
  let descriptor=type_name(&nested).unwrap();
  assert_eq!(descriptor,"Option<Result<u64,Option<bool>>>");
  assert_eq!(concrete(&descriptor).unwrap(),nested);
  for invalid in [
   "Result<u64,Option<bool>",
   "Result<u64,Option<bool>>,bool>",
   "Result<u64>",
   "Option<Result<u64,bool>,i64>",
   "Option<void>",
   "Result<u64,,bool>",
  ]{
   assert!(concrete(invalid).is_err(),"{invalid}");
  }
 }
 #[test]
 fn nested_option_result_generics_preserve_concrete_type_tree(){
  let program=parse(
   "echo<T,E>(value:Option<Result<T,E>>):Option<Result<T,E>> -> return value. swap<T,E>(value:Result<Option<T>,E>):Result<Option<T>,E> -> return value. main():Option<Result<u64,bool>> -> value:Option<Result<u64,bool>>=Some(Ok(7)), other:Result<Option<u64>,bool>=Ok(Some(9)), copied:Result<Option<u64>,bool>=swap(other), return echo(value)."
  ).unwrap();
  let expanded=specialize(&program).unwrap();
  let function=expanded.items.iter().find_map(|item|match item{
   Item::Function(f) if f.name=="__cel_mono_echo__u64_bool"=>Some(f),
   _=>None,
  }).expect("nested Option<Result<T,E>> instance");
  assert_eq!(type_name(&function.params[0].ty).unwrap(),
   "Option<Result<u64,bool>>");
  assert_eq!(type_name(function.output.as_ref().unwrap()).unwrap(),
   "Option<Result<u64,bool>>");
  assert!(expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_swap__u64_bool"
  )));
 }
 #[test]
 fn nested_constructor_return_context_infers_scalar_variables(){
  let program=parse(
   "echo<T,E>(value:Option<Result<T,E>>):Option<Result<T,E>> -> return value. main():Option<Result<u64,bool>> -> return echo(Some(Ok(7)))."
  ).unwrap();
  let expanded=specialize(&program).unwrap();
  assert!(expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_echo__u64_bool"
  )));
 }
 #[test]
 fn generic_type_nesting_budget_is_explicit(){
  let depth=crate::sum_layout::max_type_depth();
  let mut ty="T".to_string();
  for _ in 0..=depth{ty=format!("Option<{ty}>");}
  let source=format!("deep<T>(value:{ty}):i64 -> return 1.");
  assert!(parse(&source).is_err()||specialize(&parse(&source).unwrap()).is_err());
 }
 #[test]
 fn shallow_option_result_templates_specialize_to_concrete_native_abi(){
  let program=parse(
   "wrap<T>(value:T):Option<T> -> return Some(value). forward<T>(value:Option<T>):Option<T> -> return value. propagate<T,E>(value:Result<T,E>):Result<T,E> -> return value. main():Option<i64> -> value:Option<i64>=wrap(7), next:Option<i64>=forward(value), response:Result<i64,bool>=Ok(9), ignored:Result<i64,bool>=propagate(response),return next."
  ).unwrap();
  let out=specialize(&program).unwrap();
  for (name,expected) in [
   ("__cel_mono_wrap__i64","Option"),
   ("__cel_mono_forward__i64","Option"),
   ("__cel_mono_propagate__i64_bool","Result"),
  ]{
   let f=out.items.iter().find_map(|item|match item{
    Item::Function(f) if f.name==name=>Some(f),_=>None
   }).unwrap_or_else(||panic!("missing specialization: {name}"));
   assert_eq!(f.output.as_ref().unwrap().name,expected);
   assert!(f.type_params.is_empty());
  }
  assert!(!out.items.iter().any(|item|matches!(item,
   Item::Function(f) if matches!(f.name.as_str(),"wrap"|"forward"|"propagate")
  )));
 }
 #[test]
 fn option_return_context_drives_u64_specialization_and_reuses_it(){
  let out=specialize(&parse(
   "box_value<T:Integer>(value:T):Option<T> -> return Some(value). main():Option<u64> -> n:Option<u64>=box_value(7),return box_value(8)."
  ).unwrap()).unwrap();
  assert_eq!(out.items.iter().filter(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_box_value__u64"
  )).count(),1);
  assert!(!out.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_box_value__i64"
  )));
 }
 #[test]
 fn constructor_literals_are_not_biased_by_generic_argument_order(){
  let source=
   "choose<T>(a:Option<T>,b:T):Option<T> -> return a. choose_reverse<T>(b:T,a:Option<T>):Option<T> -> return a. main() -> upper:u64=18446744073709551615, choose(Some(7),upper),choose_reverse(upper,Some(7)).";
  let expanded=specialize(&parse(source).unwrap()).unwrap();
  for name in ["__cel_mono_choose__u64","__cel_mono_choose_reverse__u64"]{
   assert!(expanded.items.iter().any(|item|matches!(item,
    Item::Function(f) if f.name==name
   )),"missing specialization: {name}");
  }
  assert!(!expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_choose__i64"
  )));
 }
 #[test]
 fn variant_bindings_supply_concrete_generic_arguments_per_arm(){
  let ast=parse("identity<T>(value:T):T -> return value.
   read(value:Result<u64,bool>):u64 ->
    case value of
     Ok(payload) -> begin return identity(payload) end;
     Err(payload) -> begin flag:bool=identity(payload),return 0 end
    end
   .
   optional(value:Option<u64>):u64 ->
    case value of Some(payload) -> begin return identity(payload) end; None -> begin return 0 end end
   .").unwrap();
  let output=specialize(&ast).unwrap();
  for name in ["__cel_mono_identity__u64","__cel_mono_identity__bool"]{
   assert_eq!(output.items.iter().filter(|item|matches!(item,
    Item::Function(f) if f.name==name)).count(),1);
  }
  crate::tagged::lower(&output).unwrap();
 }
 #[test]
 fn nested_variant_bindings_preserve_payload_types_without_leaking_scope(){
  let ast=parse("identity<T>(value:T):T -> return value.
   read(value:Option<Result<u64,bool>>):u64 ->
    case value of
     Some(inner) -> begin case inner of
      Ok(number) -> begin return identity(number) end;
      Err(reason) -> begin flag:bool=identity(reason),return 0 end
     end end; None -> begin return 0 end
    end
   .").unwrap();
  let output=specialize(&ast).unwrap();
  crate::nested::lower(&output).unwrap();
  let invalid=parse("identity<T>(value:T):T -> return value.
   read(value:Option<u64>):u64 ->
    case value of Some(payload) -> begin identity(payload) end; None -> begin end end,
    return identity(payload)
   .").unwrap();
  assert!(specialize(&invalid).is_err(),"arm binding must not escape");
 }
 #[test]
 fn shallow_sum_constructors_infer_from_context_without_temp_locals(){
  let source=
   "forward<T>(x:Option<T>):Option<T> -> return x. pass<T,E>(x:Result<T,E>):Result<T,E> -> return x. a():Option<i64> -> return forward(Some(7)). b():Option<u64> -> return forward(Some(7)). c():Option<bool> -> return forward(None()). d():Result<u64,bool> -> return pass(Ok(7)). e():Result<i64,bool> -> return pass(Err(true)).";
  let output=specialize(&parse(source).unwrap()).unwrap();
  for name in [
   "__cel_mono_forward__i64",
   "__cel_mono_forward__u64",
   "__cel_mono_forward__bool",
   "__cel_mono_pass__u64_bool",
   "__cel_mono_pass__i64_bool",
  ]{
   assert!(output.items.iter().any(|item|matches!(item,
    Item::Function(f) if f.name==name
   )),"missing contextual constructor specialization: {name}");
  }
 }
 #[test]
 fn generic_sum_templates_reject_invalid_types_or_inconsistent_payloads(){
  for invalid in [
   "bad<T>(x:Vec<T,bool>):Option<T> -> return None().",
   "bad<T>(x:Option<T,bool>):Option<T> -> return None().",
   "bad<T>(x:Result<T>):Option<T> -> return None().",
   "bad<T>(x:Option<String>):Option<String> -> return None().",
   "only_int<T:Integer>(x:Option<T>):Option<T> -> return x. main():Option<bool> -> v:Option<bool>=Some(true),return only_int(v).",
   "equal<T>(a:Option<T>,b:Option<T>):Option<T> -> return a. main():Option<i64> -> a:Option<i64>=Some(1), b:Option<bool>=Some(true),return equal(a,b).",
  ]{
   assert!(specialize(&parse(invalid).unwrap()).is_err(),"{invalid}");
  }
 }
 #[test]
 fn specializes_bool_i64_and_u64_into_distinct_real_functions(){
  let program=parse(
   "identity<T>(x:T):T -> return x .\ni(a:i64):i64 -> return identity(a) .\nu(a:u64):u64 -> return identity(a) .\nb(a:bool):bool -> return identity(a) ."
  ).unwrap();
  let result=specialize(&program).unwrap();
  let names=result.items.iter().filter_map(|item|match item{
   Item::Function(f)=>Some(f.name.as_str()),_=>None
  }).collect::<Vec<_>>();
  assert!(names.contains(&"__cel_mono_identity__i64"));
  assert!(names.contains(&"__cel_mono_identity__u64"));
  assert!(names.contains(&"__cel_mono_identity__bool"));
  assert!(!names.contains(&"identity"));
 }
 #[test]
 fn integer_generic_constraints_select_native_integer_only_instances(){
  let good=parse(
   "twice<T:Integer>(x:T):T -> return x+x. a(v:i64):i64 -> return twice(v). b(v:u64):u64 -> return twice(v)."
  ).unwrap();
  let program=specialize(&good).unwrap();
  assert!(program.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_twice__i64"
  )));
  assert!(program.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_twice__u64"
  )));
  for invalid in [
   "twice<T:Integer>(x:T):T -> return x. main():bool -> return twice(true).",
   "invert<T:Bool>(x:T):T -> return x. main():i64 -> return invert(3).",
   "unsupported<T:Hash>(x:T):T -> return x. main():i64 -> return 1.",
  ]{
   assert!(specialize(&parse(invalid).unwrap()).is_err(),
    "constraint error should reject: {invalid}");
  }
 }
 #[test]
 fn expected_u64_context_specializes_positive_literals_without_i64_casts(){
  let program=parse(
   "id<T>(x:T):T -> return x. u():u64 -> value:u64=id(7),return value. main():u64 -> return id(id(9))."
  ).unwrap();
  let result=specialize(&program).unwrap();
  assert!(result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__u64"
  )));
  assert!(!result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__i64"
  )));
 }
 #[test]
 fn implicit_tail_context_specializes_u64_literals_and_nested_calls(){
  let program=parse(
   "id<T>(x:T):T -> x. direct():u64 -> id(7). nested():u64 -> id(id(9))."
  ).unwrap();
  let result=specialize(&program).unwrap();
  assert_eq!(result.items.iter().filter(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__u64"
  )).count(),1);
  assert!(!result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__i64"
  )));
  crate::lower_functions(&result).unwrap();
 }
 #[test]
 fn implicit_option_tail_context_guides_nested_generic_calls(){
  let program=parse(
   "box_value<T:Integer>(value:T):Option<T> -> Some(value). forward<T>(value:Option<T>):Option<T> -> value. optional():Option<u64> -> box_value(7). forwarded():Option<u64> -> forward(box_value(9))."
  ).unwrap();
  let result=specialize(&program).unwrap();
  for name in ["__cel_mono_box_value__u64","__cel_mono_forward__u64"]{
   assert_eq!(result.items.iter().filter(|item|matches!(item,
    Item::Function(f) if f.name==name
   )).count(),1,"missing or duplicated specialization: {name}");
  }
  assert!(!result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name.ends_with("__i64")
  )));
  crate::tagged::lower(&result).unwrap();
 }
 #[test]
 fn nested_statement_blocks_do_not_inherit_implicit_tail_context(){
   let program=parse(
    "id<T>(x:T):T -> return x. \
     value(flag:bool):u64 -> \
      if flag -> begin id(1) end; _ -> begin id(2) end end, \
      begin id(3) end, \
      while false{id(4)}, \
      case flag of true -> begin id(5) end; false -> begin id(6) end end, \
      id(7)."
   ).unwrap();
   let result=specialize(&program).unwrap();
  for name in ["__cel_mono_id__i64","__cel_mono_id__u64"]{
   assert_eq!(result.items.iter().filter(|item|matches!(item,
    Item::Function(f) if f.name==name
   )).count(),1,"wrong block or tail context: {name}");
  }
  crate::lower_functions(&result).unwrap();
 }
 #[test]
 fn implicit_tail_context_does_not_coerce_a_signed_variable(){
  let program=parse(
   "id<T>(x:T):T -> return x. value(x:i64):u64 -> id(x)."
  ).unwrap();
  assert!(specialize(&program).is_err(),
   "an implicit u64 return must not reinterpret an i64 argument");
 }
 #[test]
 fn templates_used_only_in_while_condition_are_not_dropped(){
  let source="id<T>(x:T):T -> return x. main():i64 -> n:i64=0,while id(false){n+=1},return n.";
  let output=specialize(&parse(source).unwrap()).unwrap();
  assert!(output.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__bool"
  )));
 }
 #[test]
 fn outer_concrete_generic_argument_guides_nested_template_expansion(){
  let source="id<T>(x:T):T -> return x. same<T>(a:T,b:T):T -> return a. f(x:u64):u64 -> return same(id(7),x).";
  let result=specialize(&parse(source).unwrap()).unwrap();
  let names=result.items.iter().filter_map(|item|match item{
   Item::Function(f)=>Some(f.name.as_str()),_=>None
  }).collect::<Vec<_>>();
  assert!(names.contains(&"__cel_mono_id__u64"));
  assert!(names.contains(&"__cel_mono_same__u64"));
  assert!(!names.contains(&"__cel_mono_id__i64"));
 }
 #[test]
 fn generic_inference_is_not_biased_by_positive_literal_parameter_order(){
  let program=parse(
   "same<T>(a:T,b:T):T -> return a. first(x:u64):u64 -> return same(7,x). second(x:u64):u64 -> return same(x,7)."
  ).unwrap();
  let result=specialize(&program).unwrap();
  assert!(result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_same__u64"
  )));
  assert!(!result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_same__i64"
  )));
 }
 #[test]
 fn comparison_bool_result_must_not_force_numeric_generic_to_bool(){
  let program=parse(
   "id<T>(x:T):T -> return x. main():bool -> return id(7)==7."
  ).unwrap();
  let result=specialize(&program).unwrap();
  assert!(result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__i64"
  )));
  assert!(!result.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__bool"
  )));
 }
 #[test]
 fn specialization_is_memoized_for_nested_generic_calls(){
  let program=parse(
   "id<T>(x:T):T -> return x .\ncall(a:i64):i64 -> return id(id(a)) ."
  ).unwrap();
  let result=specialize(&program).unwrap();
  assert_eq!(result.items.iter().filter(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_id__i64"
  )).count(),1);
 }
 #[test]
 fn unused_generic_templates_must_still_have_valid_inferable_signatures(){
  for bad in [
   "f<T>(x:i64):i64 -> return x.",
   "f<T>(x:NotDeclared):i64 -> return 1.",
   "f<T>(x:Vec<T,bool>):T -> return x.",
   "f<i64>(x:i64):i64 -> return x.",
  ]{
   assert!(specialize(&parse(bad).unwrap()).is_err(),
    "unused unsafe generic declaration accepted: {bad}");
  }
 }
 #[test]
 fn modules_without_generics_preserve_the_existing_ast(){
  let program=parse(
   "text(x:String):String -> return x. async event(x:i64):i64 -> return x."
  ).unwrap();
  assert_eq!(specialize(&program).unwrap(),program);
 }
 #[test]
 fn rejects_unknown_inference_conflicts_and_unsupported_aggregates(){
  for source in [
   "choose<T>(x:T,y:T):T -> return x. f(a:i64,b:bool):i64 -> return choose(a,b).",
   "empty<T>():T -> return 1. f() -> empty().",
   "bad<T>(x:Vec<T>):T -> return x. f(a:i64):i64 -> return bad(a).",
   "async generic<T:Hash>(x:T):T -> return x.",
  ]{
   let parsed=parse(source).unwrap();
   assert!(specialize(&parsed).is_err(),"should fail closed: {source}");
  }
 }
}
