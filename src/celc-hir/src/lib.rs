//! Early semantic checking. Not yet full ownership/effect/borrow checking.
use std::collections::{HashMap,HashSet};
use std::{cell::RefCell,rc::Rc};
use celc_parser::{Actor,Expr,Function,Item,Program,Statement,Type,Parameter,Pattern,MatchArm,ComprehensionOutput,Qualifier,VOID_TYPE};
use celc_parser::narrow::{NarrowInt, integer_literal};
use celc_parser::float::{FloatKind, is_literal_expression};
use celc_parser::wide::{self,WideInt};
pub mod aggregates;
use aggregates::AggregateTypes;

#[derive(Debug,Clone,PartialEq,Eq,Hash)]
pub enum Ty{
 I64,U64,Narrow(NarrowInt),Wide(WideInt),Float(FloatKind),Bool,Atom,Char,String,Unit,
 Option(Box<Ty>),Result(Box<Ty>,Box<Ty>),
 Array(Box<Ty>,usize),Slice(Box<Ty>),Vec(Box<Ty>),
 Tuple(Vec<Ty>),
 Map(Box<Ty>,Box<Ty>),Binary,
 Other(String)
}
impl Ty{
 pub fn from_ast(t:&Type)->Self{
  match t.name.as_str(){
   "i64"=>Self::I64,"u64"=>Self::U64,"bool"=>Self::Bool,"atom"=>Self::Atom,"char"=>Self::Char,
   "String"|"string"|"Text"=>Self::String,VOID_TYPE=>Self::Unit,
   "Option" if t.arguments.len()==1=>
    Self::Option(Box::new(Self::from_ast(&t.arguments[0]))),
   "Result" if t.arguments.len()==2=>
    Self::Result(Box::new(Self::from_ast(&t.arguments[0])),
      Box::new(Self::from_ast(&t.arguments[1]))),
   "Array" if t.arguments.len()==2=>t.arguments[1].name.parse::<usize>()
    .map(|count|Self::Array(Box::new(Self::from_ast(&t.arguments[0])),count))
    .unwrap_or_else(|_|Self::Other("<error>".into())),
   "Slice" if t.arguments.len()==1=>Self::Slice(Box::new(Self::from_ast(&t.arguments[0]))),
   "Vec" if t.arguments.len()==1=>Self::Vec(Box::new(Self::from_ast(&t.arguments[0]))),
   "Map" if t.arguments.len()==2=>Self::Map(Box::new(Self::from_ast(&t.arguments[0])),Box::new(Self::from_ast(&t.arguments[1]))),
   "Binary" if t.arguments.is_empty()=>Self::Binary,
   celc_parser::TUPLE_TYPE=>Self::Tuple(t.arguments.iter().map(Self::from_ast).collect()),
   name=>NarrowInt::from_name(name).map(Self::Narrow)
    .or_else(||WideInt::from_name(name).map(Self::Wide))
    .or_else(||FloatKind::from_name(name).map(Self::Float)).unwrap_or_else(||Self::Other(name.into())),
  }
 }
 pub fn to_ast(&self)->Type{
  let (name,arguments)=match self{
   Self::I64=>("i64".into(),Vec::new()),Self::U64=>("u64".into(),Vec::new()),
   Self::Narrow(kind)=>(kind.name().into(),Vec::new()),
   Self::Wide(kind)=>(kind.name().into(),Vec::new()),
   Self::Float(kind)=>(kind.name().into(),Vec::new()),
   Self::Atom=>("atom".into(),Vec::new()),
   Self::Char=>("char".into(),Vec::new()),
   Self::Bool=>("bool".into(),Vec::new()),Self::String=>("String".into(),Vec::new()),
   Self::Unit=>(VOID_TYPE.into(),Vec::new()),Self::Other(name)=>(name.clone(),Vec::new()),
   Self::Option(inner)=>("Option".into(),vec![inner.to_ast()]),
   Self::Result(ok,error)=>("Result".into(),vec![ok.to_ast(),error.to_ast()]),
   Self::Array(inner,count)=>("Array".into(),vec![inner.to_ast(),Type{name:count.to_string(),arguments:Vec::new()}]),
   Self::Slice(inner)=>("Slice".into(),vec![inner.to_ast()]),
   Self::Vec(inner)=>("Vec".into(),vec![inner.to_ast()]),
   Self::Map(key,value)=>("Map".into(),vec![key.to_ast(),value.to_ast()]),
   Self::Binary=>("Binary".into(),Vec::new()),
   Self::Tuple(elements)=>(celc_parser::TUPLE_TYPE.into(),elements.iter().map(Self::to_ast).collect()),
  };
  Type{name,arguments}
 }
 fn is_integer(&self)->bool{matches!(self,Self::I64|Self::U64|Self::Narrow(_)|Self::Wide(_))}
 fn is_numeric(&self)->bool{self.is_integer()||matches!(self,Self::Float(_))}
}
impl std::fmt::Display for Ty{
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
  match self{
   Self::I64=>f.write_str("i64"),
   Self::U64=>f.write_str("u64"),
   Self::Narrow(kind)=>f.write_str(kind.name()),
   Self::Wide(kind)=>f.write_str(kind.name()),
   Self::Float(kind)=>f.write_str(kind.name()),
   Self::Bool=>f.write_str("bool"),
   Self::Atom=>f.write_str("atom"),
   Self::Char=>f.write_str("char"),
   Self::String=>f.write_str("String"),
   Self::Unit=>f.write_str(VOID_TYPE),
   Self::Option(inner)=>write!(f,"Option<{inner}>"),
   Self::Result(ok,err)=>write!(f,"Result<{ok}, {err}>"),
   Self::Array(inner,count)=>write!(f,"[{inner}; {count}]"),
   Self::Slice(inner)=>write!(f,"[{inner}]"),
   Self::Vec(inner)=>write!(f,"Vec<{inner}>"),
   Self::Map(key,value)=>write!(f,"Map<{key}, {value}>"),
   Self::Binary=>f.write_str("Binary"),
   Self::Tuple(elements)=>{
    f.write_str("(")?;
    for (i,el) in elements.iter().enumerate(){
     if i>0{f.write_str(", ")?;}
     write!(f,"{el}")?;
    }
    f.write_str(")")
   }
   Self::Other(name)=>f.write_str(name),
  }
 }
}
pub use celc_parser::comprehension::{ResultDemand, can_discard_comprehension};

#[derive(Debug,Clone,Copy,PartialEq,Eq,Default)]
pub enum Severity{
 #[default]
 Error,
 Warning,
 Note,
}
impl Severity{
 pub const fn as_str(self)->&'static str{
  match self{
   Self::Error=>"error",
   Self::Warning=>"warning",
   Self::Note=>"note",
  }
 }
 pub const fn is_error(self)->bool{matches!(self,Self::Error)}
 pub const fn is_warning(self)->bool{matches!(self,Self::Warning)}
}


#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Diagnostic{
 pub severity:Severity,
 pub code:&'static str,
 pub message:String,
 pub location:Option<celc_parser::SourceLoc>,
 pub file:Option<String>,
}
impl Diagnostic{
 pub fn error(code:&'static str,message:impl Into<String>)->Self{
  Self{severity:Severity::Error,code,message:message.into(),location:None,file:None}
 }
 pub fn warning(code:&'static str,message:impl Into<String>)->Self{
  Self{severity:Severity::Warning,code,message:message.into(),location:None,file:None}
 }
 pub const fn is_error(&self)->bool{self.severity.is_error()}
 pub const fn is_warning(&self)->bool{self.severity.is_warning()}
 pub fn format_location(&self)->Option<String>{
  let loc=self.location.filter(|l|l.line>0)?;
  match self.file.as_deref().filter(|f|!f.is_empty()){
   Some(file)=>Some(format!("{file}:{}:{}",loc.line,loc.column)),
   None=>Some(format!("{}:{}",loc.line,loc.column)),
  }
 }
}
pub fn has_errors(diagnostics:&[Diagnostic])->bool{
 diagnostics.iter().any(Diagnostic::is_error)
}
fn err(code:&'static str,message:impl Into<String>)->Diagnostic{
 Diagnostic::error(code,message)
}
fn stamp_diagnostics(
 diagnostics:&mut [Diagnostic],
 spans:Option<&celc_parser::FunctionSpans>,
 loc:Option<celc_parser::SourceLoc>,
){
 let loc=loc.filter(|l|l.line>0).or_else(||spans.map(|s|s.decl).filter(|l|l.line>0));
 let file=spans.filter(|s|!s.file.is_empty()).map(|s|s.file.as_str());
 for d in diagnostics{
  if d.location.is_none(){d.location=loc;}
  if d.file.is_none(){d.file=file.map(str::to_owned);}
 }
}
fn string_heap_limit()->usize{celc_parser::value_limits::max_heap_bytes().unwrap_or(celc_parser::value_limits::DEFAULT_MAX_HEAP_BYTES)}
// Constant text facts are an optimization, not a language capacity limit.
// Keep large heap strings as length facts instead of cloning compiler data.
const TRACKED_TEXT_LIMIT:usize=4096;
fn is_vec_intrinsic(name:&str)->bool{
 matches!(name,"vec_new"|"vec_with_capacity"|"vec_from"|"vec_clone"|
  "vec_capacity"|"vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove")
  ||matches!(name,"vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|"vec_is_empty")
}
fn is_string_mutation(name:&str)->bool{
 matches!(name,"str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear")
}
fn is_string_query(name:&str)->bool{
 matches!(name,"str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty")
}
fn is_collection_intrinsic(name:&str)->bool{
 matches!(name,"map_new"|"map_put"|"map_get"|"map_at"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
  "binary_new"|"binary_push"|"binary_concat"|"binary_slice"|"binary_extend"|"binary_clear")
}
/// Parse-time generic syntax is not sufficient to prove a valid
/// built-in sum type. Reject naked/incorrectly parameterized types
/// during semantic checking rather than silently erasing their ABI.
fn validate_type(ty:&Type,types:&AggregateTypes,errors:&mut Vec<Diagnostic>){
 if ty.name==VOID_TYPE{
  errors.push(err("VoidValueType","void can only be used as a return type"));
  return;
 }
 let count=match ty.name.as_str(){
  "Option"|"Slice"|"Vec"=>Some(1),"Result"|"Array"|"Map"=>Some(2),
  "i64"|"u64"|"i128"|"u128"|"f32"|"f64"|"bool"|"atom"|"char"|"String"|"string"|"Text"|"Binary"=>Some(0),
  name if NarrowInt::from_name(name).is_some()=>Some(0),
  celc_parser::TUPLE_TYPE if !ty.arguments.is_empty()=>Some(ty.arguments.len()),
  name if types.contains(name)=>Some(0),
  _=>{
   errors.push(err("UnknownType",format!("unknown type {}",ty.name)));
   None
  },
 };
 if let Some(expected)=count{
  if ty.arguments.len()!=expected{
   errors.push(err("TypeArity",format!(
    "type {} requires {expected} type arguments, got {}",
    ty.name,ty.arguments.len()
   )));
  }
 }
 for (index,arg) in ty.arguments.iter().enumerate(){
  if ty.name=="Array"&&index==1{
   if !arg.arguments.is_empty()||arg.name.parse::<usize>().ok().is_none_or(|n|n>isize::MAX as usize){
    errors.push(err("ArrayLength","array length must be a nonnegative representable integer"));
   }
  }else{validate_type(arg,types,errors);}
 }
 
 let resolved=Ty::from_ast(ty);
 if let Ty::Vec(element)=&resolved{
  if types.value_layout(&element.to_ast()).is_none_or(|layout|layout.size==0){
   errors.push(err("VectorElementType","Vec elements require supported nonzero values"));
  }
  if types.value_layout(ty).is_none(){
   errors.push(err("InvalidValueLayout","Vec element graph exceeds the native value depth/layout limits"));
  }
 }
 if matches!(resolved,Ty::Map(_,_)|Ty::Binary)&&types.value_layout(ty).is_none(){
  errors.push(err("MapBinaryLayout","Map requires primitive, String, or pure-value tuple/struct keys and nonzero aligned entries within the layout budget; Binary has no type arguments"));
 }
 if matches!(ty.name.as_str(),"Option"|"Result")&&types.value_layout(ty)
    .is_none(){
  errors.push(err("InvalidValueLayout","Option/Result value exceeds the configured layout budget or depth limit"));
 }
 let inline=match &resolved{
  Ty::Array(..)=>types.copy_layout(ty),
  Ty::Slice(_)|Ty::Tuple(_)=>types.value_layout(ty),
  Ty::Other(name) if types.contains(name)=>types.value_layout(ty),
  _=>return,
 };
 if inline.is_none(){
  errors.push(err("InvalidAggregateType",format!(
   "{} does not have a valid bounded value layout",ty.name
  )));
 }
}
fn compatible(expected:&Ty,actual:&Ty,expr:&Expr)->bool{
 expected==actual||
 (expected==&Ty::U64&&actual==&Ty::I64&&matches!(expr,Expr::Integer(n) if *n>=0))||
 matches!(expected,Ty::Narrow(kind) if integer_literal(expr).is_some_and(|value|kind.contains(value)))||
 matches!(expected,Ty::Wide(kind) if wide::literal(*kind,expr).is_some())
}
fn numeric_pair(lhs:&Ty,rhs:&Ty,left:&Expr,right:&Expr)->Option<Ty>{
 if lhs==rhs&&lhs.is_numeric(){return Some(lhs.clone());}
 if matches!(lhs,Ty::Wide(_))&&compatible(lhs,rhs,right){return Some(lhs.clone());}
 if matches!(rhs,Ty::Wide(_))&&compatible(rhs,lhs,left){return Some(rhs.clone());}
 if matches!(lhs,Ty::Narrow(_))&&compatible(lhs,rhs,right){return Some(lhs.clone());}
 if matches!(rhs,Ty::Narrow(_))&&compatible(rhs,lhs,left){return Some(rhs.clone());}
 if lhs==&Ty::U64&&compatible(lhs,rhs,right){return Some(Ty::U64);}
 if rhs==&Ty::U64&&compatible(rhs,lhs,left){return Some(Ty::U64);}
 None
}
/// Compilation-local type interner: no global lock or permanently retained
/// types. Speculative Context clones share the immutable canonical values.
#[derive(Clone,Default)]
struct TypePool(Rc<RefCell<HashSet<Rc<Ty>>>>);
impl TypePool{
 fn intern(&self,ty:Ty)->Rc<Ty>{
  let mut types=self.0.borrow_mut();
  if let Some(existing)=types.get(&ty){return existing.clone();}
  let value=Rc::new(ty);types.insert(value.clone());value
 }
}
/// Lexical rollback log instead of cloning all locals on every branch.
/// Rejected duplicate bindings still restore their previous types.
#[derive(Clone,Default)]
struct LocalBindings{
 values:HashMap<String,Rc<Ty>>,
 undo:Vec<(String,Option<Rc<Ty>>)>,
 depth:usize,
 pool:TypePool,
}
impl LocalBindings{
 fn with_pool(pool:TypePool)->Self{Self{pool,..Self::default()}}
 fn get(&self,name:&str)->Option<&Ty>{self.values.get(name).map(Rc::as_ref)}
 fn contains_key(&self,name:&str)->bool{self.values.contains_key(name)}
 fn insert(&mut self,name:String,ty:Ty)->Option<Rc<Ty>>{
  let value=self.pool.intern(ty);
  if self.depth==0{return self.values.insert(name,value);}
  let old=self.values.insert(name.clone(),value);
  self.undo.push((name,old.clone()));old
 }
 fn enter(&mut self)->usize{self.depth+=1;self.undo.len()}
 fn leave(&mut self,mark:usize){
  while self.undo.len()>mark{
   let (name,old)=self.undo.pop().expect("scope undo");
   if let Some(ty)=old{self.values.insert(name,ty);}else{self.values.remove(&name);}
  }
  self.depth-=1;
 }
}
#[derive(Clone)]
struct Context<'a>{
 locals:LocalBindings,
 fields:HashMap<String,Ty>,
 functions:&'a HashMap<String,(Vec<Ty>,Ty)>,
 types:&'a AggregateTypes,
 restricted_aggregates:bool,
 in_actor:bool,
 diagnostics:Vec<Diagnostic>,
 return_ty:Ty,
 loop_depth:usize,
 known:HashMap<String,KnownValue>,
 inferred_types:Option<HashMap<*const Statement,Type>>,
}
#[derive(Clone)]
enum KnownValue{Length(usize),Text(String)}
fn constant_integer(expr:&Expr)->Option<i128>{
 match expr{
  Expr::Integer(n)=>Some(i128::from(*n)),Expr::UnsignedInteger(n)=>Some(i128::from(*n)),
  Expr::Group(inner)=>constant_integer(inner),
  Expr::Unary{operator,operand} if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>constant_integer(operand),
  Expr::Unary{operator,operand} if operator=="-"=>constant_integer(operand)?.checked_neg(),
  _=>None,
 }
}
impl Context<'_>{
 fn known_text(&self,expr:&Expr)->Option<String>{
  match expr{
   Expr::String(value) if value.len()<=TRACKED_TEXT_LIMIT=>Some(value.clone()),
   Expr::Variable(name)=>match self.known.get(name)?{KnownValue::Text(value)=>Some(value.clone()),_=>None},
   Expr::Group(inner)=>self.known_text(inner),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if name=="str_concat")&&arguments.len()==2=>{
    let left=self.known_text(&arguments[0])?;let right=self.known_text(&arguments[1])?;
    if left.len()+right.len()>TRACKED_TEXT_LIMIT{return None;}
    Some(left+&right)
   }
   Expr::Binary{operator,left,right} if operator=="+"=>{
    let left=self.known_text(left)?;let right=self.known_text(right)?;
    if left.len()+right.len()>TRACKED_TEXT_LIMIT{return None;}
    Some(left+&right)
   }
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"str_clone"|"clone"))&&arguments.len()==1=>
    self.known_text(&arguments[0]),
   Expr::Slice{base,start,end}=>self.known_text_slice(base,start.as_deref(),end.as_deref()),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if name=="str_slice")&&arguments.len()==3=>
    self.known_text_slice(&arguments[0],Some(&arguments[1]),Some(&arguments[2])),
   _=>None,
  }
 }
 fn known_text_slice(&self,base:&Expr,start:Option<&Expr>,end:Option<&Expr>)->Option<String>{
  let text=self.known_text(base)?;
  let begin=match start{Some(value)=>usize::try_from(constant_integer(value)?).ok()?,None=>0};
  let end=match end{Some(value)=>usize::try_from(constant_integer(value)?).ok()?,None=>text.len()};
  text.get(begin..end).map(str::to_owned)
 }
 fn known_length(&self,expr:&Expr)->Option<usize>{
  if let Some(text)=self.known_text(expr){return Some(text.len());}
  match expr{
   Expr::String(value)=>Some(value.len()),
   Expr::Array(values)|Expr::BinaryLiteral(values)=>Some(values.len()),
   Expr::Variable(name)=>self.known.get(name).map(|value|match value{
    KnownValue::Length(n)=>*n,KnownValue::Text(value)=>value.len(),
   }).or_else(||match self.locals.get(name){Some(Ty::Array(_,n))=>Some(*n),_=>None}),
   Expr::Group(inner)=>self.known_length(inner),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"str_clone"|"vec_clone"|"vec_from"|"clone"))&&arguments.len()==1=>
    self.known_length(&arguments[0]),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if name=="vec_new")&&arguments.is_empty()=>Some(0),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if matches!(name.as_str(),"map_new"|"binary_new"))&&arguments.is_empty()=>Some(0),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if name=="vec_with_capacity")&&arguments.len()==1=>Some(0),
   Expr::Call{callee,arguments} if matches!(callee.as_ref(),Expr::Variable(name) if name=="str_concat")&&arguments.len()==2=>
    self.known_length(&arguments[0])?.checked_add(self.known_length(&arguments[1])?),
   Expr::Binary{operator,left,right} if operator=="+"=>
    self.known_length(left)?.checked_add(self.known_length(right)?),
   Expr::Slice{base,start,end}=>{
    let begin=match start{Some(value)=>usize::try_from(constant_integer(value)?).ok()?,None=>0};
    let end=match end{Some(value)=>usize::try_from(constant_integer(value)?).ok()?,None=>self.known_length(base)?};
    end.checked_sub(begin)
   }
   _=>None,
  }
 }
 fn sequence_type(&mut self,ty:&Ty){
  if matches!(ty,Ty::Map(_,_)|Ty::Binary)&&self.types.value_layout(&ty.to_ast()).is_none(){
   self.diagnostics.push(err("MapBinaryLayout","Map requires primitive, String, or pure-value tuple/struct keys and nonzero aligned entries within the layout budget"));
  }
  if let Ty::Vec(element)=ty{
   if self.types.value_layout(&element.to_ast()).is_none_or(|layout|layout.size==0){
    self.diagnostics.push(err("VectorElementType","Vec elements require supported nonzero values"));
   }
   if self.types.value_layout(&ty.to_ast()).is_none(){
    self.diagnostics.push(err("InvalidValueLayout","Vec element graph exceeds the native value depth/layout limits"));
   }
  }
  if matches!(ty,Ty::Array(..))&&self.types.copy_layout(&ty.to_ast()).is_none(){
   self.diagnostics.push(err("SequenceLayout",
    "arrays require nonzero Copy elements and a valid bounded layout"));
  }
  if matches!(ty,Ty::Slice(_))&&self.types.value_layout(&ty.to_ast()).is_none(){
   self.diagnostics.push(err("SequenceLayout",
    "slices require nonzero elements and a valid bounded layout"));
  }
 }
 fn array_value(&mut self,values:&[Expr],expected:Option<&Ty>)->Ty{
  if let Some(Ty::Vec(inner))=expected{
   for value in values{
    let actual=self.resolve_expected(value,Some(inner));
    if !compatible(inner,&actual,value){
     self.diagnostics.push(err("TypeMismatch",format!("Vec element must have type `{inner}`, but got `{actual}`")));
    }
   }
   let ty=Ty::Vec(inner.clone());
   self.sequence_type(&ty);self.reject_restricted_aggregate(&ty);
   return ty;
  }
  let context=match expected{Some(Ty::Array(inner,n))=>Some((inner.as_ref().clone(),*n)),_=>None};
  if let Some((_,n))=&context{
   if *n!=values.len(){self.diagnostics.push(err("ArrayLengthMismatch",format!("expected {n} array elements, got {}",values.len())));}
  }
  let mut element=context.as_ref().map(|(element,_)|element.clone());
  for value in values{
   let actual=self.resolve_expected(value,element.as_ref());
   if let Some(expected)=&element{
    if !compatible(expected,&actual,value){self.diagnostics.push(err("TypeMismatch",format!("array element must have type `{expected}`, but got `{actual}`")));}
   }else{element=Some(actual);}
  }
  let element=element.unwrap_or_else(||{
   self.diagnostics.push(err("ArrayContext","empty `[]` literal requires a `Vec<T>` / `[T; N]` type context or subsequent `.push(value)`"));
   Ty::Other("<error>".into())
  });
  // Unannotated `[e1, ...]` with valid non-Copy elements (e.g. `["alice", "bob"]`) automatically types as `Vec<T>`.
  if context.is_none()
   && !values.is_empty()
   && element != Ty::Other("<error>".into())
   && self.types.copy_layout(&element.to_ast()).is_none()
   && self.types.value_layout(&element.to_ast()).is_some_and(|l|l.size>0)
  {
   let ty=Ty::Vec(Box::new(element));
   self.sequence_type(&ty);self.reject_restricted_aggregate(&ty);
   return ty;
  }
  let ty=Ty::Array(Box::new(element),values.len());
  self.sequence_type(&ty);self.reject_restricted_aggregate(&ty);
  ty
 }
 fn contextual_value(&mut self,expr:&Expr,expected:Option<&Ty>)->Ty{
  let actual=self.resolve_expected(expr,expected);
  if let Some(expected)=expected{
   if !compatible(expected,&actual,expr){
    self.diagnostics.push(err("TypeMismatch",format!("type mismatch: expected `{expected}`, but got `{actual}`")));
   }
   expected.clone()
  }else{actual}
 }
 fn byte_value(&mut self,expr:&Expr){
  let actual=self.resolve_expected(expr,Some(&Ty::U64));
  if !matches!(actual,Ty::I64|Ty::U64){
   self.diagnostics.push(err("BinaryByteType","Binary byte expressions must be i64 or u64"));
  }
  if constant_integer(expr).is_some_and(|value|!(0..=255).contains(&value)){
   self.diagnostics.push(err("BinaryByteRange","Binary bytes must be in 0..255"));
  }
 }
 fn map_value(&mut self,entries:&[(Expr,Expr)],expected:Option<&Ty>)->Ty{
  let (mut key_type,mut value_type)=match expected{
   Some(Ty::Map(key,value))=>(Some(key.as_ref().clone()),Some(value.as_ref().clone())),
   _=>(None,None),
  };
  for (key,value) in entries{
   let key=self.contextual_value(key,key_type.as_ref());
   let value=self.contextual_value(value,value_type.as_ref());
   if key_type.is_none(){key_type=Some(key);}
   if value_type.is_none(){value_type=Some(value);}
  }
  let missing=||Ty::Other("<error>".into());
  if key_type.is_none()||value_type.is_none(){
   self.diagnostics.push(err("MapContext","empty Map literals require an expected Map<K,V> type"));
  }
  let result=Ty::Map(Box::new(key_type.unwrap_or_else(missing)),Box::new(value_type.unwrap_or_else(missing)));
  self.sequence_type(&result);self.reject_restricted_aggregate(&result);result
 }
 fn bind_qualifier(&mut self,name:&str,ty:Ty){
  if name=="_"{return;}
  if self.locals.contains_key(name){
   self.diagnostics.push(err("DuplicateBinding",format!("comprehension binding shadows existing local {name}")));
  }else{self.locals.insert(name.to_owned(),ty);}
 }
 fn comprehension(&mut self,output:&ComprehensionOutput,qualifiers:&[Qualifier],expected:Option<&Ty>)->Ty{
  if self.restricted_aggregates{
   self.diagnostics.push(err("ComprehensionBackendUnsupported","comprehensions require synchronous non-Actor functions"));
  }
  let mark=self.locals.enter();self.known.clear();
  for qualifier in qualifiers{
   match qualifier{
    Qualifier::Generate{name,iterable}=>{
     let source=self.resolve(iterable);
     let element=match source{
      Ty::Array(element,_)|Ty::Slice(element)|Ty::Vec(element)=>*element,
      _=>{
       self.diagnostics.push(err("GeneratorType","sequence generators require Array, Slice or Vec"));
       Ty::Other("<error>".into())
      }
     };
     self.bind_qualifier(name,element);
    }
    Qualifier::MapGenerate{key,value,iterable}=>{
     let source=self.resolve(iterable);
     let (key_type,value_type)=match source{
      Ty::Map(key,value)=>(*key,*value),
      _=>{
       self.diagnostics.push(err("GeneratorType","map generators require Map<K,V>"));
       (Ty::Other("<error>".into()),Ty::Other("<error>".into()))
      }
     };
     self.bind_qualifier(key,key_type);self.bind_qualifier(value,value_type);
    }
    Qualifier::BinaryGenerate{name,iterable}=>{
     if self.resolve(iterable)!=Ty::Binary{self.diagnostics.push(err("GeneratorType","binary generators require Binary"));}
     self.bind_qualifier(name,Ty::U64);
    }
    Qualifier::Filter(condition)=>{
     if self.resolve(condition)!=Ty::Bool{self.diagnostics.push(err("ComprehensionFilterType","comprehension filters must be bool"));}
    }
   }
  }
  let result=match output{
   ComprehensionOutput::List(head)=>{
    let hint=match expected{Some(Ty::Vec(element))=>Some(element.as_ref()),_=>None};
    Ty::Vec(Box::new(self.contextual_value(head,hint)))
   }
   ComprehensionOutput::Map{key,value}=>{
    let (key_hint,value_hint)=match expected{
     Some(Ty::Map(key,value))=>(Some(key.as_ref()),Some(value.as_ref())),_ =>(None,None),
    };
    let key=self.contextual_value(key,key_hint);let value=self.contextual_value(value,value_hint);
    Ty::Map(Box::new(key),Box::new(value))
   }
   ComprehensionOutput::Binary(bytes)=>{
    for byte in bytes{self.byte_value(byte);}
    Ty::Binary
   }
  };
  self.locals.leave(mark);self.known.clear();
  self.sequence_type(&result);self.reject_restricted_aggregate(&result);result
 }
 fn collection_call(&mut self,name:&str,arguments:&[Expr],expected:Option<&Ty>)->Ty{
  if self.restricted_aggregates{self.diagnostics.push(err("SequenceBackendUnsupported","Map/Binary intrinsics require synchronous non-Actor functions"));}
  let count=match name{"map_new"|"binary_new"=>0,"map_put"|"binary_slice"=>3,
   "map_clear"|"map_is_empty"|"binary_clear"=>1,_=>2};
  if arguments.len()!=count{self.diagnostics.push(err("ArgumentCount",format!("{name} expects {count} arguments")));}
  let result=match name{
   "map_new"=>{
    for argument in arguments{self.resolve(argument);}
    if let Some(map@Ty::Map(_,_))=expected{map.clone()}else{
     self.diagnostics.push(err("MapContext","map_new requires an expected Map<K,V> type"));Ty::Other("<error>".into())
    }
   }
   "binary_new"=>{for argument in arguments{self.resolve(argument);}Ty::Binary}
   "binary_push"=>{
    if arguments.first().map(|value|self.resolve(value))!=Some(Ty::Binary){self.diagnostics.push(err("TypeMismatch","binary_push requires a Binary receiver"));}
    if !arguments.first().is_some_and(|value|self.is_place(value)){self.diagnostics.push(err("CollectionMutationReceiver","Binary mutation requires a stable local place"));}
    for (index,argument) in arguments.iter().enumerate().skip(1){if index==1{self.byte_value(argument);}else{self.resolve(argument);}}
    self.known.clear();Ty::Unit
   }
   "binary_concat"|"binary_slice"|"binary_extend"|"binary_clear"=>{
    if arguments.first().map(|value|self.resolve(value))!=Some(Ty::Binary){
     self.diagnostics.push(err("TypeMismatch",format!("{name} requires a Binary receiver")));
    }
    let mutation=matches!(name,"binary_extend"|"binary_clear");
    if mutation&&!arguments.first().is_some_and(|value|self.is_place(value)){
     self.diagnostics.push(err("CollectionMutationReceiver","Binary mutation requires a stable local place"));
    }
    for argument in arguments.iter().skip(1){
     if name=="binary_slice"{self.bound(argument,None,true);}else if self.resolve(argument)!=Ty::Binary{
      self.diagnostics.push(err("TypeMismatch",format!("{name} requires Binary arguments")));
     }
    }
    if name=="binary_slice"{
     if let (Some(start),Some(end))=(arguments.get(1).and_then(constant_integer),arguments.get(2).and_then(constant_integer)){
      if start>end{self.diagnostics.push(err("IndexOutOfBounds","binary slice start exceeds end"));}
     }
    }
    if mutation{self.known.clear();Ty::Unit}else{Ty::Binary}
   }
   _=>{
    let source=arguments.first().map(|value|self.resolve(value));
    let (key,value)=match source{
     Some(Ty::Map(key,value))=>(Some(*key),Some(*value)),
     _=>{self.diagnostics.push(err("TypeMismatch",format!("{name} requires Map<K,V>")));(None,None)}
    };
    if matches!(name,"map_put"|"map_remove"|"map_clear")&&!arguments.first().is_some_and(|value|self.is_place(value)){
     self.diagnostics.push(err("CollectionMutationReceiver","Map mutation requires a stable local place"));
    }
    for (index,argument) in arguments.iter().enumerate().skip(1){
     if name=="map_at"&&index==1{
      self.bound(argument,None,false);
      continue;
     }
     let expected=match index{1=>key.as_ref(),2 if name=="map_put"=>value.as_ref(),_=>None};
     self.contextual_value(argument,expected);
    }
    match name{
     "map_put"|"map_clear"=>{self.known.clear();Ty::Unit},"map_has"|"map_is_empty"=>Ty::Bool,
     "map_remove"=>{self.known.clear();Ty::Option(Box::new(value.unwrap_or(Ty::Other("<error>".into()))))},
     "map_at"=>Ty::Tuple(vec![
      key.unwrap_or_else(||Ty::Other("<error>".into())),
      value.unwrap_or_else(||Ty::Other("<error>".into())),
     ]),
     _=>Ty::Option(Box::new(value.unwrap_or(Ty::Other("<error>".into())))),
    }
   }
  };
  self.sequence_type(&result);self.reject_restricted_aggregate(&result);result
 }
 fn bound(&mut self,expr:&Expr,maximum:Option<usize>,endpoint:bool)->Option<usize>{
  let actual=self.resolve(expr);
  if !matches!(actual,Ty::I64|Ty::U64){self.diagnostics.push(err("IndexType","indices and range bounds must be i64 or u64"));}
  let value=constant_integer(expr)?;
  let Ok(value)=usize::try_from(value) else{
   self.diagnostics.push(err("IndexOutOfBounds","index/range bound is negative or too large"));return None;
  };
  if maximum.is_some_and(|length|if endpoint{value>length}else{value>=length}){
   self.diagnostics.push(err("IndexOutOfBounds",format!("index/range bound {value} exceeds the known length")));
  }
  Some(value)
 }
 fn range(&mut self,base:&Expr,start:Option<&Expr>,end:Option<&Expr>,length:Option<usize>,string:bool){
  let begin=start.map(|value|self.bound(value,length,true)).unwrap_or(Some(0));
  let end=end.map(|value|self.bound(value,length,true)).unwrap_or(length);
  if let (Some(begin),Some(end))=(begin,end){
   if begin>end{self.diagnostics.push(err("InvalidSliceRange","slice start must not exceed its end"));}
  }
  if string{
   if let Some(text)=self.known_text(base){
    if begin.is_some_and(|n|n<=text.len()&&!text.is_char_boundary(n))||
       end.is_some_and(|n|n<=text.len()&&!text.is_char_boundary(n)){
     self.diagnostics.push(err("StringBoundary","String ranges must start and end at UTF-8 character boundaries"));
    }
   }
  }
 }
 fn vector_call(&mut self,name:&str,arguments:&[Expr],expected:Option<&Ty>)->Ty{
  if self.restricted_aggregates{
   self.diagnostics.push(err("SequenceBackendUnsupported","Vec operations require synchronous non-Actor functions"));
  }
  let count=match name{
   "vec_new"=>0,"vec_push"|"vec_remove"|"vec_reserve"|"vec_extend"|"vec_truncate"=>2,
   "vec_insert"|"vec_swap"=>3,_=>1,
  };
  if arguments.len()!=count{
   self.diagnostics.push(err("ArgumentCount",format!("{name} expects {count} arguments")));
  }
  let result=match name{
   "vec_new"|"vec_with_capacity"=>{
    for (index,argument) in arguments.iter().enumerate(){
     if name=="vec_with_capacity"&&index==0{self.bound(argument,None,true);}
     else{self.resolve(argument);}
    }
    if let Some(vector@Ty::Vec(_))=expected{vector.clone()}else{
     self.diagnostics.push(err("VectorContext",format!("{name} requires an expected Vec<T> element type")));
     Ty::Other("<error>".into())
    }
   }
   "vec_from"=>{
    if let [Expr::Array(values)]=arguments{
     let mut element=match expected{Some(Ty::Vec(inner))=>Some(inner.as_ref().clone()),_=>None};
     for value in values{
      let actual=self.resolve_expected(value,element.as_ref());
      if let Some(exp)=&element{
       if !compatible(exp,&actual,value){
        self.diagnostics.push(err("TypeMismatch",format!("vec_from element must have type `{exp}`, but got `{actual}`")));
       }
      }else{element=Some(actual);}
     }
     let element=element.unwrap_or_else(||{
      self.diagnostics.push(err("VectorContext","empty vec_from([]) requires an expected Vec<T> element type"));
      Ty::Other("<error>".into())
     });
     let ty=Ty::Vec(Box::new(element));
     self.sequence_type(&ty);self.reject_restricted_aggregate(&ty);
     ty
    }else{
     let mut source=None;
     for (index,argument) in arguments.iter().enumerate(){
      let actual=self.resolve(argument);
      if index==0{source=Some(actual);}
     }
     match source{
      Some(Ty::Array(element,_)|Ty::Slice(element))=>Ty::Vec(element),
      _=>{
       self.diagnostics.push(err("TypeMismatch","vec_from requires an array or inline snapshot slice; use vec_clone for a Vec"));
       Ty::Other("<error>".into())
      }
     }
    }
   }
   _=>{
    let receiver=arguments.first().map(|argument|self.resolve(argument));
    let element=match receiver{Some(Ty::Vec(element))=>Some(*element),_=>None};
    if element.is_none(){self.diagnostics.push(err("TypeMismatch",format!("{name} requires a Vec receiver")));}
    let mutating=!matches!(name,"vec_clone"|"vec_capacity"|"vec_is_empty");
    if mutating&&!arguments.first().is_some_and(|receiver|self.is_place(receiver)){
     self.diagnostics.push(err("VectorMutationReceiver","Vec mutation requires a stable local Variable/Field/Index place"));
    }
    let length=arguments.first().and_then(|argument|self.known_length(argument));
    for (index,argument) in arguments.iter().enumerate().skip(1){
     let payload=match name{"vec_push"=>index==1,"vec_insert"=>index==2,_=>false};
     if payload{
      let actual=self.resolve_expected(argument,element.as_ref());
      if let Some(expected)=&element{
       if !compatible(expected,&actual,argument){self.diagnostics.push(err("TypeMismatch",format!("`{name}` payload expects `{expected}`, but got `{actual}`")));}
      }
     }else if name=="vec_extend"&&index==1{
      let actual=self.resolve(argument);
      let source=match actual{Ty::Array(source,_)|Ty::Slice(source)|Ty::Vec(source)=>Some(*source),_=>None};
      if source.as_ref()!=element.as_ref(){self.diagnostics.push(err("TypeMismatch","vec_extend requires an array, slice or Vec with exactly the receiver's element type"));}
     }else if name=="vec_swap"&&index<=2{
      self.bound(argument,length,false);
     }else if index==1&&matches!(name,"vec_insert"|"vec_remove"){
      self.bound(argument,length,name=="vec_insert");
     }else if index==1&&matches!(name,"vec_reserve"|"vec_truncate"){
      self.bound(argument,None,true);
     }else{self.resolve(argument);}
    }
    if mutating{self.known.clear();}
    let element=element.unwrap_or(Ty::Other("<error>".into()));
    match name{
     "vec_clone"=>Ty::Vec(Box::new(element)),"vec_capacity"=>Ty::U64,"vec_is_empty"=>Ty::Bool,
     "vec_pop"=>Ty::Option(Box::new(element)),"vec_remove"=>element,_=>Ty::Unit,
    }
   }
  };
  self.sequence_type(&result);
  self.reject_restricted_aggregate(&result);
  result
 }
 fn clone_call(&mut self,arguments:&[Expr],expected:Option<&Ty>)->Ty{
  if self.restricted_aggregates{
   self.diagnostics.push(err("SequenceBackendUnsupported","clone requires the synchronous value profile"));
  }
  if arguments.len()!=1{self.diagnostics.push(err("ArgumentCount","clone expects one argument"));}
  let hint=if arguments.len()==1{expected}else{None};
  let mut result=Ty::Other("<error>".into());
  for (index,argument) in arguments.iter().enumerate(){
   let actual=self.resolve_expected(argument,hint);
   if index==0{
    // A contextual integer literal has the enclosing concrete type,
    // whereas an already typed i64 variable cannot widen to u64.
    let mut literal=argument;
    while let Expr::Group(inner)=literal{literal=inner;}
    result=hint.filter(|expected|compatible(expected,&actual,literal))
     .cloned().unwrap_or(actual);
   }
  }
  if self.types.value_layout(&result.to_ast()).is_none(){
   self.diagnostics.push(err("CloneValueType","clone requires a supported value type"));
  }
  result
 }
 fn string_mutation_call(&mut self,name:&str,arguments:&[Expr])->Ty{
  if self.restricted_aggregates{
   self.diagnostics.push(err("SequenceBackendUnsupported","String mutation requires the synchronous heap-value profile"));
  }
  let count=match name{
   "str_clear"=>1,"str_push"|"str_truncate"=>2,
   "str_insert"|"str_remove_range"=>3,_=>4,
  };
  if arguments.len()!=count{self.diagnostics.push(err("ArgumentCount",format!("{name} expects {count} arguments")));}
  let receiver=arguments.first();
  if receiver.map(|value|self.resolve(value))!=Some(Ty::String){
   self.diagnostics.push(err("TypeMismatch",format!("{name} requires a String receiver")));
  }
  if !receiver.is_some_and(|value|self.is_place(value)){
   self.diagnostics.push(err("StringMutationReceiver","String mutation requires a stable local Variable/Field/Index place"));
  }
  if arguments.len()==count{
   let receiver=&arguments[0];
   let length=self.known_length(receiver);
   match name{
    "str_insert"|"str_truncate"=>{
     // Truncating beyond the end is a no-op; insertion is bounded by
     // the actual length. Evaluate this single bound only once.
     let maximum=if name=="str_insert"{length}else{None};
     let index=self.bound(&arguments[1],maximum,true);
     if let (Some(index),Some(text))=(index,self.known_text(receiver)){
      let active=if name=="str_truncate"{index<text.len()}else{index<=text.len()};
      if active&&!text.is_char_boundary(index){
       self.diagnostics.push(err("StringBoundary","String mutation must use a UTF-8 character boundary"));
      }
     }
    }
    "str_remove_range"|"str_replace_range"=>{
     self.range(receiver,Some(&arguments[1]),Some(&arguments[2]),length,true);
    }
    _=>{}
   }
   let text_index=match name{"str_push"=>Some(1),"str_insert"=>Some(2),"str_replace_range"=>Some(3),_=>None};
   if let Some(index)=text_index{
    if self.resolve(&arguments[index])!=Ty::String{
     self.diagnostics.push(err("TypeMismatch",format!("{name} requires a String text argument")));
    }
   }
  }else{
   for argument in arguments.iter().skip(1){self.resolve(argument);}
  }
  self.known.clear();
  if name=="str_remove_range"{Ty::String}else{Ty::Unit}
 }
 /// Context-directed construction of algebraic values. Option and
 /// Result tags are semantically distinct; their inactive payloads
 /// can NEVER stand in for a successful value.
 fn float_literal(&mut self,text:&str,kind:FloatKind)->Ty{
  if kind.parse_literal(text).is_some(){return Ty::Float(kind);}
  self.diagnostics.push(err("FloatRange",format!("floating-point literal does not fit {}",kind.name())));
  Ty::Other("<error>".into())
 }
 fn resolve_expected(&mut self,expr:&Expr,expected:Option<&Ty>)->Ty{
  if let Expr::Call{callee,arguments}=expr{
   if matches!(callee.as_ref(),Expr::Variable(name) if name=="nif_call"){
    if arguments.len()<2{
     self.diagnostics.push(err("ArgumentCount","nif_call expects (module, function, ...args)"));
     return expected.cloned().unwrap_or(Ty::I64);
    }
    if !matches!(arguments[0],Expr::String(_))||!matches!(arguments[1],Expr::String(_)){
     self.diagnostics.push(err("TypeMismatch","nif_call module and function names must be string literals"));
    }
    for arg in &arguments[2..]{
     let _=self.resolve(arg);
    }
    return expected.cloned().unwrap_or(Ty::I64);
   }
  }
  if let Expr::Unary{operator,operand}=expr{
   if operator=="bnot"{return self.resolve_bit_not(operand,expected);}
  }
  if let (Some(kind),Expr::Binary{operator,left,right})=(expected.filter(|kind|kind.is_integer()),expr){
   if celc_parser::bitwise::Bitwise::from_operator(operator).is_some(){
    let lhs=self.resolve_expected(left,Some(kind));let rhs=self.resolve_expected(right,Some(kind));
    if compatible(kind,&lhs,left)&&compatible(kind,&rhs,right){return kind.clone();}
    self.diagnostics.push(err("TypeMismatch","bitwise operands must have the same integer type"));
    return Ty::Other("<error>".into());
   }
  }
  if let Expr::Record{name,fields}=expr{
   if name==celc_parser::TUPLE_TYPE{return self.tuple_value(fields,expected);}
  }
  if let Some(&Ty::Wide(kind))=expected{
   if wide::is_literal(expr){
    if wide::literal(kind,expr).is_some(){return Ty::Wide(kind);}
    self.diagnostics.push(err("IntegerRange",format!("integer literal does not fit {}",kind.name())));
    return Ty::Other("<error>".into());
   }
   if let Expr::Binary{operator,left,right}=expr{
    if matches!(operator.as_str(),"+"|"-"|"*"|"/"|"%"){
     let lhs=self.resolve_expected(left,expected);let rhs=self.resolve_expected(right,expected);
     if lhs==Ty::Wide(kind)&&rhs==lhs{return lhs;}
     self.diagnostics.push(err("TypeMismatch","128-bit operands must have the same integer type"));
     return Ty::Other("<error>".into());
    }
   }
  }
  if let Some(&Ty::Float(kind))=expected{
   match expr{
    Expr::Float(text)=>return self.float_literal(text,kind),
    Expr::Unary{operator,operand} if operator=="-"=>return self.resolve_expected(operand,expected),
    Expr::Binary{operator,left,right} if matches!(operator.as_str(),"+"|"-"|"*"|"/"|"%")=>{
     let lhs=self.resolve_expected(left,expected);let rhs=self.resolve_expected(right,expected);
     if lhs==Ty::Float(kind)&&rhs==lhs{return lhs;}
     self.diagnostics.push(err("TypeMismatch","floating-point operands must have the same type"));
     return Ty::Other("<error>".into());
    }
    _=>{}
   }
  }
  if let Some(&Ty::Narrow(kind))=expected{
   if let Some(value)=integer_literal(expr){
    if kind.contains(value){return Ty::Narrow(kind);}
    self.diagnostics.push(err("IntegerRange",format!("{value} does not fit {}",kind.name())));
    return Ty::Other("<error>".into());
   }
   if let Expr::Binary{operator,left,right}=expr{
    if matches!(operator.as_str(),"+"|"-"|"*"|"/"|"%"){
     let lhs=self.resolve_expected(left,expected);let rhs=self.resolve_expected(right,expected);
     if lhs==Ty::Narrow(kind)&&rhs==lhs{return lhs;}
     self.diagnostics.push(err("TypeMismatch","arithmetic operands must have the same integer type"));
     return Ty::Other("<error>".into());
    }
   }
  }
  if let Expr::Case{scrutinee,arms}=expr{return self.match_arms(scrutinee,arms,true,expected);}
  if let Expr::Try(t)=expr{return self.resolve_try(t,true,expected);}
  if let Expr::Array(values)=expr{return self.array_value(values,expected);}
  if let Expr::MapLiteral(entries)=expr{return self.map_value(entries,expected);}
  if let Expr::Comprehension{output,qualifiers}=expr{return self.comprehension(output,qualifiers,expected);}
  if let Expr::Group(inner)=expr{
   return self.resolve_expected(inner,expected);
  }
  // A bare `None` denotes the same nullary constructor as `None()`;
  // it takes its type from the enclosing expected type.
  if matches!(expr,Expr::Variable(name) if name=="None"){
   if let Some(option@Ty::Option(_))=expected{
    return option.clone();
   }
   self.diagnostics.push(err("UnknownName",
    "bare None requires an Option context; write None() here"));
   return Ty::Other("<error>".into());
  }
  if let Expr::Call{callee,arguments}=expr{
   if let Expr::Variable(name)=callee.as_ref(){
    if celc_parser::is_diverging_exception_intrinsic(name){
     self.check_diverging_exception_call(name,arguments);
     return expected.cloned().unwrap_or(Ty::Unit);
    }
    if is_vec_intrinsic(name){return self.vector_call(name,arguments,expected);}
    if is_collection_intrinsic(name){return self.collection_call(name,arguments,expected);}
    if name=="clone"{return self.clone_call(arguments,expected);}
    let payload=match (name.as_str(),expected){
     ("Some",Some(Ty::Option(value)))=>Some((Some(value.as_ref()),0usize)),
     ("None",Some(Ty::Option(_)))=>Some((None,0usize)),
     ("Ok",Some(Ty::Result(value,_)))=>Some((Some(value.as_ref()),0usize)),
     ("Err",Some(Ty::Result(_,error)))=>Some((Some(error.as_ref()),0usize)),
     _=>None,
    };
    if let Some((kind,_))=payload{
     let count=usize::from(kind.is_some());
     if arguments.len()!=count{
      self.diagnostics.push(err("VariantArity",format!(
       "{name} requires {count} arguments"
      )));
      return Ty::Other("<error>".into());
     }
     if let Some(payload)=kind{
      let actual=self.resolve_expected(&arguments[0],Some(payload));
      if !compatible(payload,&actual,&arguments[0]){
       self.diagnostics.push(err("TypeMismatch",format!(
        "`{name}` expects `{payload}`, but got `{actual}`"
       )));
      }
     }
     return expected.expect("constructor type checked").clone();
    }
    if matches!(name.as_str(),"Some"|"None"|"Ok"|"Err"){
     self.diagnostics.push(err("VariantContext",format!(
      "{name} needs an explicit Option<T> or Result<T,E> expected type"
     )));
     return Ty::Other("<error>".into());
    }
   }
  }
  if let Expr::Unary{operator,operand}=expr{
   if operator=="try"{
    // Nested construction, e.g. Some(5)?, can only infer its sum
    // discriminator from the current function's return family.
    // Ordinary calls still retain their own fully declared type.
    let operand_expected=match (&self.return_ty,expected){
     (Ty::Option(_),Some(exp))=>Some(Ty::Option(Box::new(exp.clone()))),
     (Ty::Result(_,outer_error),Some(exp))=>Some(Ty::Result(Box::new(exp.clone()),outer_error.clone())),
     _=>Some(self.return_ty.clone()),
    };
    let input=self.resolve_expected(operand,operand_expected.as_ref());
    return match (&self.return_ty,input){
     (Ty::Option(_),Ty::Option(value))=>*value,
     (Ty::Result(_,outer_error),Ty::Result(value,error))=>{
      if outer_error!=&error{
       self.diagnostics.push(err("TryErrorType",
        "Result ? error type must match the enclosing function error type"));
      }
      *value
     }
     (Ty::Option(_),_)|(Ty::Result(_,_),_)=>{
      self.diagnostics.push(err("TryOperand",
       "? requires the matching Option<T> or Result<T,E> operand"));
      Ty::Other("<error>".into())
     }
     _=>{
      self.diagnostics.push(err("TryReturn",
       "? may only be used inside an Option or Result returning function"));
      Ty::Other("<error>".into())
     }
    };
   }
  }
  self.resolve(expr)
 }
 fn resolve_bit_not(&mut self,mut operand:&Expr,expected:Option<&Ty>)->Ty{
  while let Expr::Group(inner)=operand{operand=inner;}
  let expected=expected.filter(|kind|kind.is_integer());
  let actual=self.resolve_expected(operand,expected);
  if let Some(kind)=expected.filter(|kind|compatible(kind,&actual,operand)){
   return kind.clone();
  }
  if actual.is_integer(){return actual;}
  self.diagnostics.push(err("TypeMismatch","bnot requires an integer operand"));
  Ty::Other("<error>".into())
 }
 fn tuple_value(&mut self,fields:&[(String,Expr)],expected:Option<&Ty>)->Ty{
  let expected=match expected{
   Some(Ty::Tuple(elements)) if elements.len()==fields.len()=>Some(elements),
   _=>None,
  };
  Ty::Tuple(fields.iter().enumerate().map(|(index,(_,value))|{
   let kind=expected.and_then(|elements|elements.get(index));
   let actual=self.resolve_expected(value,kind);
   kind.filter(|kind|compatible(kind,&actual,value)).cloned().unwrap_or(actual)
  }).collect())
 }
 fn reject_restricted_aggregate(&mut self,ty:&Ty){
  if self.restricted_aggregates&&self.types.contains_aggregate(ty){
   self.diagnostics.push(err("AggregateBackendUnsupported",
    "user-defined aggregates are only supported in synchronous non-Actor functions"));
  }
 }
 fn is_place(&self,expr:&Expr)->bool{
  match expr{
   Expr::Variable(name)=>self.in_actor&&name=="state"||self.locals.contains_key(name),
   Expr::Field{base,..}|Expr::Group(base)=>self.is_place(base),
   Expr::Index{base,..}=>self.is_place(base)&&!matches!(self.place_type(base),Some(Ty::Binary|Ty::Map(_,_))),
   _=>false,
  }
 }
 fn place_type(&self,expr:&Expr)->Option<Ty>{
  match expr{
   Expr::Variable(name)=>self.locals.get(name).cloned(),
   Expr::Group(inner)=>self.place_type(inner),
   Expr::Field{base,name} if self.in_actor&&matches!(base.as_ref(),Expr::Variable(value) if value=="state")=>self.fields.get(name).cloned(),
   Expr::Field{base,name}=>match self.place_type(base)?{
    Ty::Other(owner)=>{
     if owner=="Json"{return None;}
     self.types.field_type(&owner,name).map(Ty::from_ast)
    }
    Ty::Tuple(elements)=>name.parse::<usize>().ok().and_then(|idx|elements.get(idx).cloned()),
    _=>None,
   }
   Expr::Index{base,..}=>match self.place_type(base)?{
    Ty::Array(element,_)|Ty::Slice(element)|Ty::Vec(element)=>Some(*element),Ty::Binary=>Some(Ty::U64),_=>None,
   },
   _=>None,
  }
 }
 fn resolve(&mut self,expr:&Expr)->Ty{
  let ty=self.resolve_inner(expr);
  self.sequence_type(&ty);
  self.reject_restricted_aggregate(&ty);
  ty
 }
 fn resolve_inner(&mut self,expr:&Expr)->Ty{
  match expr{
   Expr::Case{scrutinee,arms}=>self.match_arms(scrutinee,arms,true,None),
   Expr::Try(t)=>self.resolve_try(t,true,None),
   Expr::Typed{..}=>{self.diagnostics.push(err("UnexpandedGeneric","nominal specialization must precede HIR"));Ty::Unit},
   Expr::Integer(_)=>Ty::I64,Expr::UnsignedInteger(_)=>Ty::U64,
   Expr::Float(text)=>self.float_literal(text,FloatKind::F64),
   Expr::WideInteger(_)=>Ty::Wide(WideInt::U128),
   Expr::Boolean(_)=>Ty::Bool,
   Expr::Atom(_)=>Ty::Atom,
   Expr::Char(_)=>Ty::Char,
   Expr::String(value)=>{
    if value.len()>string_heap_limit(){self.diagnostics.push(err("StringCapacity","String literal exceeds the configured heap resource limit"));}
    Ty::String
   }
   Expr::Array(values)=>self.array_value(values,None),
   Expr::MapLiteral(entries)=>self.map_value(entries,None),
   Expr::BinaryLiteral(bytes)=>{for byte in bytes{self.byte_value(byte);}Ty::Binary},
   Expr::Comprehension{output,qualifiers}=>self.comprehension(output,qualifiers,None),
   Expr::Index{base,index}=>{
    let base_ty=self.resolve(base);
    let length=self.known_length(base).or(match &base_ty{Ty::Array(_,n)=>Some(*n),_=>None});
    self.bound(index,length,false);
    match base_ty{
     Ty::Array(inner,_)|Ty::Slice(inner)|Ty::Vec(inner)=>*inner,
     Ty::Binary=>Ty::U64,
     Ty::String=>{self.diagnostics.push(err("StringIndexUnsupported","String supports byte ranges, not single-element indexing"));Ty::Other("<error>".into())},
     _=>{self.diagnostics.push(err("NotIndexable","indexing requires an array, snapshot slice or Vec"));Ty::Other("<error>".into())},
    }
   }
   Expr::Slice{base,start,end}=>{
    let base_ty=self.resolve(base);
    let length=self.known_length(base).or(match &base_ty{Ty::Array(_,n)=>Some(*n),_=>None});
    self.range(base,start.as_deref(),end.as_deref(),length,base_ty==Ty::String);
    match base_ty{
     Ty::Array(inner,_)|Ty::Slice(inner)=>Ty::Slice(inner),Ty::String=>Ty::String,
     Ty::Vec(inner)=>Ty::Vec(inner),Ty::Binary=>Ty::Binary,
     _=>{self.diagnostics.push(err("NotSliceable","ranges require an array, snapshot slice, Vec, Binary or String"));Ty::Other("<error>".into())},
    }
   }
   Expr::Variable(name)=>{
    if self.in_actor&&name=="state"{return Ty::Other("ActorState".into());}
    // Bare None with no expected type: report the missing context
    // instead of a confusing "undefined variable: None".
    if name=="None"{
     self.diagnostics.push(err("UnknownName",
      "bare None requires an annotation, e.g. x: Option<i64> = None;"));
     return Ty::Option(Box::new(Ty::Other("<error>".into())));
    }
    if let Some(variant)=self.types.constructor(name){
     if variant.payload.is_some(){
      self.diagnostics.push(err("VariantArity",format!("{name} requires one payload argument")));
     }
     return Ty::Other(variant.enum_name.to_owned());
    }
    if name.rsplit_once("::").is_some_and(|(owner,_)|self.types.contains(owner)){
     self.diagnostics.push(err("UnknownVariant",format!("unknown enum constructor {name}")));
     return Ty::Other("<error>".into());
    }
    self.locals.get(name).cloned().unwrap_or_else(||{
     self.diagnostics.push(err("UnknownName",format!("undefined variable: {name}")));
     Ty::Other("<error>".into())
    })
   }
   Expr::Field{base,name}=>{
    if self.in_actor&&matches!(base.as_ref(),Expr::Variable(s) if s=="state"){
     self.fields.get(name).cloned().unwrap_or_else(||{
      self.diagnostics.push(err("UnknownField",format!("unknown Actor field: {name}")));
      Ty::Other("<error>".into())
     })
    }else{match self.resolve(base){
    Ty::Tuple(elements)=>{
     let arity=elements.len();
     elements.into_iter().enumerate().find_map(|(index,ty)|
      (*name==celc_parser::tuple_field(arity,index)).then_some(ty)
     ).unwrap_or_else(||{
      self.diagnostics.push(err("TupleArity","tuple does not match the destructuring pattern"));
      Ty::Other("<error>".into())
     })
    }
    Ty::Other(record)=>{
     if record=="Json"{self.diagnostics.push(err("PrivateField","Json representation is private; use std::json functions"));return Ty::Other("<error>".into());}
     self.types.struct_fields(&record).and_then(|fields|fields.iter()
      .find(|field|field.name==*name)).map(|field|Ty::from_ast(&field.ty))
      .unwrap_or_else(||{
       self.diagnostics.push(err("UnknownField",format!("unknown field {record}.{name}")));
       Ty::Other("<error>".into())
      })
    }
    _=>{
     self.diagnostics.push(err("UnsupportedField","field access requires a declared struct value"));
     Ty::Other("<error>".into())
    }}}
   }
   Expr::Record{name,fields}=>{
    if name==celc_parser::TUPLE_TYPE{return self.tuple_value(fields,None);}
    if name=="Json"{self.diagnostics.push(err("ReservedType","construct Json through std::json functions"));return Ty::Other("<error>".into());}
    let declared=self.types.struct_fields(name).map(|fields|fields.to_vec());
    let mut seen=HashSet::new();
    if declared.is_none(){
     self.diagnostics.push(err("UnknownStruct",format!("unknown or invalid struct {name}")));
    }
    for (key,value) in fields{
     if !seen.insert(key.as_str()){
      self.diagnostics.push(err("DuplicateField",format!("duplicate initializer {name}.{key}")));
     }
     let expected=declared.as_ref().and_then(|fields|fields.iter()
      .find(|field|field.name==*key)).map(|field|Ty::from_ast(&field.ty));
     let actual=self.resolve_expected(value,expected.as_ref());
     if let Some(expected)=expected{
      if !compatible(&expected,&actual,value){
       self.diagnostics.push(err("TypeMismatch",format!("field `{name}.{key}` expects `{expected}`, but got `{actual}`")));
      }
     }else{
      self.diagnostics.push(err("UnknownField",format!("unknown initializer {name}.{key}")));
     }
    }
    if let Some(declared)=declared{
     for field in declared{
      if !seen.contains(field.name.as_str()){
       self.diagnostics.push(err("MissingField",format!("missing initializer {name}.{}",field.name)));
      }
     }
     Ty::Other(name.clone())
    }else{Ty::Other("<error>".into())}
   }
   Expr::Group(inner)=>self.resolve_expected(inner,None),
   Expr::Unary{operator,operand}=>{
    if celc_parser::list_patterns::pack_word_endian(operator).is_some(){
     if !matches!(self.resolve(operand),Ty::I64|Ty::U64){
      self.diagnostics.push(err("BinaryByteType","64-bit binary segments require i64 or u64"));
     }
     self.sequence_type(&Ty::Binary);self.reject_restricted_aggregate(&Ty::Binary);return Ty::Binary;
    }
    if celc_parser::list_patterns::is_to_u64_bits(operator){
     if !matches!(self.resolve(operand),Ty::I64|Ty::U64|Ty::Narrow(_)|Ty::Wide(_)){
      self.diagnostics.push(err("BinaryByteType","integer binary segments require a fixed-width integer"));
     }
     return Ty::U64;
    }
    if let Some(target)=celc_parser::narrow::typed_int_literal_target(operator){
     let target_ty=match target{
      "i64"=>Ty::I64,
      "u64"=>Ty::U64,
      "i128"=>Ty::Wide(WideInt::I128),
      "u128"=>Ty::Wide(WideInt::U128),
      other=>Ty::Narrow(NarrowInt::from_name(other).expect("validated narrow literal target")),
     };
     let _=self.resolve_expected(operand,Some(&target_ty));
     return target_ty;
    }
    if let Some(target)=celc_parser::narrow::checked_cast_target(operator){
     let value=self.resolve(operand);
     if !matches!(value,Ty::I64|Ty::U64|Ty::Narrow(_)|Ty::Wide(_)){
      self.diagnostics.push(err("TypeMismatch",format!("`as? {target}` requires a fixed-width integer operand, but got `{value}`")));
     }
     let target_ty=match target{
      "i64"=>Ty::I64,
      "u64"=>Ty::U64,
      "i128"=>Ty::Wide(WideInt::I128),
      "u128"=>Ty::Wide(WideInt::U128),
      other=>Ty::Narrow(NarrowInt::from_name(other).expect("validated narrow target")),
     };
     return Ty::Option(Box::new(target_ty));
    }
    if operator=="bnot"{return self.resolve_bit_not(operand,None);}
    if operator=="try"{return self.resolve_expected(expr,None);}
    if let Some(kind)=wide::inferred_kind(expr){
     return self.resolve_expected(expr,Some(&Ty::Wide(kind)));
    }
    let value=self.resolve(operand);
    if operator=="await"{
     // Type the immediate result of a known awaitable call. A future typed
     // effect system will distinguish synchronous values from Future<T>.
     // For the bootstrap continuation pass, this is only provisional.
     return value;
    }
    if operator=="&"{
     if self.types.contains_aggregate(&value){
      self.diagnostics.push(err("UnsupportedAggregateReference",
       "references to inline user-defined aggregates are not supported"));
     }
     return Ty::Other("<borrowed-reference>".into());
    }
    let expected=if operator=="!"{Ty::Bool}else if matches!(value,Ty::Float(_)|Ty::Wide(WideInt::I128))||matches!(value,Ty::Narrow(kind) if kind.signed()){value.clone()}else{Ty::I64};
    if value!=expected{self.diagnostics.push(err("TypeMismatch",format!("operator `{operator}` requires `{expected}`, but got `{value}`")));}
    expected
   }
   Expr::Call{callee,arguments}=>{
    if matches!(callee.as_ref(),Expr::Variable(name) if
     matches!(name.as_str(),"Some"|"None"|"Ok"|"Err")){
     return self.resolve_expected(expr,None);
    }
    let Expr::Variable(name)=callee.as_ref() else{
     if let Expr::Field{base,name:method}=callee.as_ref(){
      let base_ty=self.resolve(base);
      for arg in arguments{let _=self.resolve(arg);}
      let is_vec_method=matches!(method.as_str(),"push"|"pop"|"insert"|"remove"|"reserve"|"clear"|"extend"|"truncate"|"reverse"|"swap"|"capacity"|"is_empty"|"clone");
      match &base_ty{
       Ty::Array(elem,len) if is_vec_method=>{
        self.diagnostics.push(err("FixedArrayMutation",format!(
         "cannot call `.{method}()` on fixed-size array `[{elem}; {len}]`; remove the `: [{elem}; {len}]` annotation or use `: Vec<{elem}>` for a growable Vec"
        )));
        return Ty::Other("<error>".into());
       }
       Ty::Slice(elem) if is_vec_method=>{
        self.diagnostics.push(err("SliceMutation",format!(
         "cannot call `.{method}()` on immutable slice `Slice<{elem}>`; convert to `Vec<{elem}>` first"
        )));
        return Ty::Other("<error>".into());
       }
       _=>{}
      }
     }
     self.diagnostics.push(err("InvalidCall","call target must be a function name"));return Ty::Other("<error>".into());
    };
    if name==celc_parser::list_patterns::VARIANT_PROBE{
     if let [value]=arguments.as_slice(){
      return self.resolve(value);
     }
     self.diagnostics.push(err("PatternTypeMismatch","variant probe requires a single subject"));
     return Ty::Other("<error>".into());
    }
    if name==celc_parser::list_patterns::MATCH_UNWRAP{
     if let Some((value,variant))=celc_parser::list_patterns::unwrap_arguments(arguments){
      let ty=self.resolve(value);
      let qualified;
      let variant=if let Ty::Other(owner)=&ty{
       qualified=format!("{owner}::{variant}");&qualified
      }else{variant};
      if let Some(Some(child))=self.variant_payload(&ty,variant){return child;}
     }
     self.diagnostics.push(err("PatternTypeMismatch","pattern extraction requires a variant with a payload"));
     return Ty::Other("<error>".into());
    }
    use celc_parser::list_patterns::{MATCH_INDEXED_ITEM,MATCH_INDEXED_TAIL};
    if matches!(name.as_str(),MATCH_INDEXED_ITEM|MATCH_INDEXED_TAIL){
     if let [value,offset]=arguments.as_slice(){
      let source=self.resolve(value);
      if let Some(result)=celc_parser::list_patterns::indexed_pattern_type(&source.to_ast(),name==MATCH_INDEXED_TAIL){
       // Length guards precede both compiler-generated extractions. An
       // impossible pattern can fall through even for a known short literal.
       self.bound(offset,None,true);
       return Ty::from_ast(&result);
      }
     }
     self.diagnostics.push(err("PatternTypeMismatch","indexed pattern extraction requires a sequence and an offset"));
     return Ty::Other("<error>".into());
    }
    if is_vec_intrinsic(name){return self.vector_call(name,arguments,None);}
    if is_collection_intrinsic(name){return self.collection_call(name,arguments,None);}
    if is_string_mutation(name){return self.string_mutation_call(name,arguments);}
    if name=="clone"{return self.clone_call(arguments,None);}
    if is_string_query(name)||matches!(name.as_str(),"len"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"){
     if self.restricted_aggregates{
      self.diagnostics.push(err("SequenceBackendUnsupported","sequence/String operations are only supported in synchronous non-Actor functions"));
     }
     let count=match name.as_str(){
      "str_eq"|"str_concat"|"str_contains"|"str_starts_with"|"str_ends_with"|"str_find"=>2,
      "str_slice"=>3,_=>1,
     };
     if arguments.len()!=count{self.diagnostics.push(err("ArgumentCount",format!("{name} expects {count} arguments")));}
     for (index,argument) in arguments.iter().enumerate(){
      // str_slice bounds are resolved once by range() below.
      if name=="str_slice"&&arguments.len()==3&&index>0{continue;}
      let actual=self.resolve(argument);
      let valid=if name=="len"{matches!(actual,Ty::Array(..)|Ty::Slice(_)|Ty::Vec(_)|Ty::Map(_,_)|Ty::Binary|Ty::String)}
       else if name=="str_slice"&&index>0{matches!(actual,Ty::I64|Ty::U64)}
       else{actual==Ty::String};
      if !valid{self.diagnostics.push(err("TypeMismatch",format!("invalid argument {index} for {name}")));}
     }
     if name=="str_slice"&&arguments.len()==3{
      let length=self.known_length(&arguments[0]);
      self.range(&arguments[0],Some(&arguments[1]),Some(&arguments[2]),length,true);
     }
     if name=="str_concat"&&arguments.len()==2{
      if let (Some(left),Some(right))=(self.known_length(&arguments[0]),self.known_length(&arguments[1])){
       if left.checked_add(right).is_none_or(|length|length>string_heap_limit()){self.diagnostics.push(err("StringCapacity","str_concat exceeds the configured heap resource limit"));}
      }
     }
     return match name.as_str(){
      "str_eq"|"str_contains"|"str_starts_with"|"str_ends_with"|"str_is_empty"=>Ty::Bool,
      "str_find"=>Ty::Option(Box::new(Ty::U64)),
      "str_concat"|"str_slice"|"str_clone"=>Ty::String,_=>Ty::U64,
     };
    }
    if let Some(variant)=self.types.constructor(name){
     let result=Ty::Other(variant.enum_name.to_owned());
     let expected=variant.payload.map(Ty::from_ast);
     if arguments.len()!=usize::from(expected.is_some()){
      self.diagnostics.push(err("VariantArity",format!("wrong payload argument count for {name}")));
     }
     for argument in arguments{
      let actual=self.resolve_expected(argument,expected.as_ref());
      if let Some(expected)=&expected{
       if !compatible(expected,&actual,argument){
        self.diagnostics.push(err("TypeMismatch",format!("`{name}` expects `{expected}`, but got `{actual}`")));
       }
      }
     }
     return result;
    }
    if name.rsplit_once("::").is_some_and(|(owner,_)|self.types.contains(owner)){
     self.diagnostics.push(err("UnknownVariant",format!("unknown enum constructor {name}")));
     for argument in arguments{self.resolve(argument);}
     return Ty::Other("<error>".into());
    }
    // Typed output. Overloading `print` on the static argument
    // type would need name resolution after inference; separate
    // intrinsic names keep every call unambiguously typed.
    if name=="std::debug::stacktrace"{
     if !arguments.is_empty(){
      self.diagnostics.push(err("ArgumentCount","std::debug::stacktrace expects no arguments"));
      for arg in arguments{self.resolve(arg);}
     }
     return Ty::String;
    }
    if matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"){
     let expected=match name.as_str(){
      "print"=>Ty::String,"print_i64"=>Ty::I64,"print_u64"=>Ty::U64,_=>Ty::Bool,
     };
     if arguments.len()!=1{
      self.diagnostics.push(err("ArgumentCount",format!("{name} expects one argument")));
     }
     for arg in arguments{
      let actual=self.resolve_expected(arg,Some(&expected));
      if !compatible(&expected,&actual,arg){
       self.diagnostics.push(err("TypeMismatch",
        format!("`{name}` expects `{expected}`, but got `{actual}`")));
      }
     }
     return Ty::Unit;
    }
    if name=="assert"{
     if arguments.len()!=1{self.diagnostics.push(err("ArgumentCount","assert expects one argument"));}
     for arg in arguments{
      if self.resolve(arg)!=Ty::Bool{self.diagnostics.push(err("TypeMismatch","assert expects bool"));}
     }
     return Ty::Unit;
    }
    if celc_parser::is_diverging_exception_intrinsic(name){
     self.check_diverging_exception_call(name,arguments);
     return Ty::Unit;
    }
    if name=="nif_call"{
     if arguments.len()<2{
      self.diagnostics.push(err("ArgumentCount","nif_call expects (module, function, ...args)"));
      return Ty::I64;
     }
     if !matches!(arguments[0],Expr::String(_))||!matches!(arguments[1],Expr::String(_)){
      self.diagnostics.push(err("TypeMismatch","nif_call module and function names must be string literals"));
     }
     for arg in &arguments[2..]{
      let _=self.resolve(arg);
     }
     return Ty::I64;
    }
    let Some((params,return_ty))=self.functions.get(name).cloned().or_else(||celc_parser::value_builtins::signature(name).map(|(params,result)|(params.iter().map(Ty::from_ast).collect(),Ty::from_ast(&result)))) else{
     self.diagnostics.push(err("UnknownFunction",format!("unknown function: {name}")));
     return Ty::Other("<error>".into());
    };
    let result=return_ty;
    if params.len()!=arguments.len(){self.diagnostics.push(err("ArgumentCount",format!("{name} expects {} arguments",params.len())));}
    for (index,arg) in arguments.iter().enumerate(){
     // Tagged constructors inside calls must inherit the formal
     // parameter type: pass(Some(7)) is just as well-typed as
     // let value:Option<i64>=Some(7);pass(value).
     let actual=self.resolve_expected(arg,params.get(index));
     if let Some(expected)=params.get(index){
      if !compatible(expected,&actual,arg){
       self.diagnostics.push(err("TypeMismatch",format!("argument {} expects `{expected}`, but got `{actual}`",index+1)));
      }
     }
    }
    result
   }
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     self.known.clear();
     if !self.is_place(left){
      self.diagnostics.push(err("InvalidAssignment","assignment target is not a place"));
     }
     let lhs=self.resolve(left);
     // Assignment inherits its destination's concrete type, just like
     // let/return/call arguments. Without this, a typed Option local
     // rejects 'value = Some(3)' as an untyped constructor.
     let rhs=self.resolve_expected(right,Some(&lhs));
     if !compatible(&lhs,&rhs,right){
      self.diagnostics.push(err("TypeMismatch","incompatible assignment types"));
     }
     if operator!="="&&!lhs.is_numeric(){
      self.diagnostics.push(err("CompoundAssignmentType",
       "compound assignment requires a numeric type"));
     }
     return lhs;
    }
    let mut left_ty=self.resolve(left);let mut right_ty=self.resolve(right);
    if left_ty!=right_ty{
     if matches!(right_ty,Ty::Float(_))&&is_literal_expression(left){
      left_ty=self.resolve_expected(left,Some(&right_ty));
     }else if matches!(left_ty,Ty::Float(_))&&is_literal_expression(right){
      right_ty=self.resolve_expected(right,Some(&left_ty));
     }
    }
    match operator.as_str(){
     "band"|"bor"|"bxor"|"bsl"|"bsr"=>{
      if let Some(kind)=numeric_pair(&left_ty,&right_ty,left,right).filter(Ty::is_integer){kind}
      else{
       self.diagnostics.push(err("TypeMismatch","bitwise operands must have the same integer type"));
       Ty::Other("<error>".into())
      }
     }
     "+"|"-"|"*"|"/"|"%"=>{
      if operator=="+"&&left_ty==Ty::String&&right_ty==Ty::String{
       if self.restricted_aggregates{self.diagnostics.push(err("SequenceBackendUnsupported","String concatenation requires the synchronous heap-value profile"));}
       if self.known_length(expr).is_some_and(|length|length>string_heap_limit()){
        self.diagnostics.push(err("StringCapacity","String concatenation exceeds the configured heap resource limit"));
       }
       return Ty::String;
      }
      if let Some(ty)=numeric_pair(&left_ty,&right_ty,left,right){ty}
      else{
       self.diagnostics.push(err("TypeMismatch",
        "arithmetic expects numeric operands of the same type"));
       Ty::Other("<error>".into())
      }
     }
     "=="|"!="=>{
      if self.restricted_aggregates&&(left_ty==Ty::String||right_ty==Ty::String){
       self.diagnostics.push(err("SequenceBackendUnsupported","String comparisons are only supported in synchronous non-Actor functions"));
      }
      if self.types.contains_aggregate(&left_ty)||self.types.contains_aggregate(&right_ty){
       self.diagnostics.push(err("UnsupportedAggregateEquality",
        "aggregate equality is not supported in the inline Copy profile"));
      }
      if left_ty!=right_ty&&numeric_pair(&left_ty,&right_ty,left,right).is_none(){
       self.diagnostics.push(err("TypeMismatch","comparison requires compatible types"));
      }
      Ty::Bool
     }
     "=:="|"=/="=>{
      if left_ty==right_ty&&(self.types.contains_aggregate(&left_ty)||self.types.contains_aggregate(&right_ty)){
       self.diagnostics.push(err("UnsupportedAggregateEquality",
        "aggregate equality is not supported in the inline Copy profile"));
      }
      Ty::Bool
     }
     "<"|"<="|">"|">="=>{
      if !(left_ty==Ty::Char&&right_ty==Ty::Char)&&numeric_pair(&left_ty,&right_ty,left,right).is_none(){
       self.diagnostics.push(err("TypeMismatch","ordering expects matching numeric types"));
      }
      Ty::Bool
     }
     "&&"|"||"=>{
      if left_ty!=Ty::Bool||right_ty!=Ty::Bool{
       self.diagnostics.push(err("TypeMismatch","logic expects bool operands"));
      }
      Ty::Bool
     }
     _=>{self.diagnostics.push(err("UnknownOperator","unknown operator"));Ty::Other("<error>".into())}
    }
   }
  }
 }
 fn stmt(&mut self,s:&Statement){
  match s{
   Statement::Let{name,ty,value}=>{
    if let Some(ty)=ty{
     validate_type(ty,self.types,&mut self.diagnostics);
     self.reject_restricted_aggregate(&Ty::from_ast(ty));
    }
    let expected=ty.as_ref().map(Ty::from_ast);
    let actual=self.resolve_expected(value,expected.as_ref());
    let selected=expected.unwrap_or_else(||actual.clone());
    if let Some(inferred)=&mut self.inferred_types{if selected!=Ty::Unit{inferred.insert(std::ptr::from_ref(s),selected.to_ast());}}
    if !compatible(&selected,&actual,value){
     self.diagnostics.push(err("TypeMismatch",format!("variable `{name}` has type `{selected}` and cannot hold a value of type `{actual}`")));
    }
    if self.locals.insert(name.clone(),selected).is_some(){
     self.diagnostics.push(err("DuplicateBinding",format!("duplicate binding {name}")));
    }
    let known=self.known_text(value).map(KnownValue::Text)
     .or_else(||self.known_length(value).map(KnownValue::Length));
    if let Some(known)=known{self.known.insert(name.clone(),known);}
   }
   Statement::Return(expr)=>{
    let result_type=self.return_ty.clone();
    let actual=expr.as_ref().map(|e|self.resolve_expected(e,Some(&result_type)))
     .unwrap_or(Ty::Unit);
    let accepted=expr.as_ref().is_some_and(|e|compatible(&self.return_ty,&actual,e))||
      (expr.is_none()&&self.return_ty==Ty::Unit);
    if !accepted{
     let message=if self.return_ty==Ty::Unit{"void function cannot return a value".into()}
      else if expr.is_none(){format!("missing return value: this function must return `{}`",self.return_ty)}
      else{format!("return type mismatch: expected `{}`, but got `{actual}`",self.return_ty)};
     self.diagnostics.push(err("ReturnType",message));
    }
   }
   Statement::Expr(Expr::Case{scrutinee,arms})=>{self.match_arms(scrutinee,arms,false,None);}
   Statement::Expr(Expr::Try(t))=>{self.resolve_try(t,false,None);}
   Statement::Expr(expr)=>{self.resolve(expr);}
   Statement::Block(body)=>{
    self.known.clear();
    let mark=self.locals.enter();
    for s in body{self.stmt(s);}
    self.locals.leave(mark);
    self.known.clear();
   }
   Statement::If{condition,then_body,else_body}=>{
    if self.resolve(condition)!=Ty::Bool{
     self.diagnostics.push(err("TypeMismatch","if condition must be bool"));
    }
    let mark=self.locals.enter();
    self.known.clear();
    for s in then_body{self.stmt(s);}
    self.locals.leave(mark);
    self.known.clear();
    let mark=self.locals.enter();
    for s in else_body{self.stmt(s);}
    self.locals.leave(mark);
    self.known.clear();
   }
   Statement::While{condition,body}=>{
    if self.resolve(condition)!=Ty::Bool{
     self.diagnostics.push(err("TypeMismatch","while condition must be bool"));
    }
    let mark=self.locals.enter();
    self.known.clear();
    self.loop_depth+=1;
    for s in body{self.stmt(s);}
    self.loop_depth-=1;
    self.locals.leave(mark);
    self.known.clear();
   }
   Statement::For{name,iterable,body}=>{
    if self.restricted_aggregates{
     self.diagnostics.push(err("ForBackendUnsupported","collection for loops require synchronous non-Actor functions"));
    }
    // The iterable is evaluated once into an independent snapshot;
    // the loop variable has the actual element type, never a borrow.
    let source=self.resolve(iterable);
    let element=match source{
     Ty::Array(element,_)|Ty::Slice(element)|Ty::Vec(element)=>*element,
     _=>{
      self.diagnostics.push(err("ForIterableType","for requires an Array, Slice or Vec; String and ranges are not iterable"));
      Ty::Other("<error>".into())
     }
    };
    let mark=self.locals.enter();
    self.known.clear();
    if name!="_"{
     if self.locals.contains_key(name){
      self.diagnostics.push(err("DuplicateBinding",format!("for binding shadows existing local {name}")));
     }else{self.locals.insert(name.clone(),element);}
    }
    self.loop_depth+=1;
    for statement in body{self.stmt(statement);}
    self.loop_depth-=1;
    self.locals.leave(mark);
    self.known.clear();
   }
   Statement::Break|Statement::Continue=>{
    if self.loop_depth==0{
     self.diagnostics.push(err("LoopControlOutsideLoop",
      "break and continue are only permitted inside while or for loops"));
    }
   }
   Statement::Match{scrutinee,arms}=>{
    self.match_arms(scrutinee,arms,false,None);
   }
  }
 }
 fn check_case_body(&mut self,body:&[Statement],value:bool,result:&mut Option<Ty>){
     if value {
      let (tail,prefix)=body.split_last().map_or((None,&[][..]),|(tail,prefix)|(Some(tail),prefix));
      for stmt in prefix{self.stmt(stmt);}
      if let Some(Statement::Expr(expr))=tail{
       if expr_diverges(expr){
        let _=self.resolve_expected(expr,result.as_ref());
       }else{
        let actual=if is_assignment(expr){self.resolve(expr);Ty::Unit}else{self.resolve_expected(expr,result.as_ref())};
        if let Some(expected)=result.as_ref(){
         if !compatible(expected,&actual,expr){
          self.diagnostics.push(err("TypeMismatch",format!("`case` branch expects `{expected}`, but got `{actual}`")));
         }
        }else{*result=Some(actual);}
       }
      }else if let Some(statement)=tail{
       self.stmt(statement);
       if !block_returns(body,self.types) && !matches!(statement,Statement::Break|Statement::Continue){
        self.diagnostics.push(err("CaseValue","a case branch must produce a value"));
       }
      }else{
       self.diagnostics.push(err("CaseValue","a case branch must produce a value"));
      }
     }else{
      for stmt in body{self.stmt(stmt);}
     }
 }
 fn match_arms(&mut self,scrutinee:&Expr,arms:&[MatchArm],value:bool,result_hint:Option<&Ty>)->Ty{
    if let Some(body)=celc_parser::unconditional_block(scrutinee,arms){
     let mark=self.locals.enter();self.known.clear();
     let mut result=result_hint.cloned();
     self.check_case_body(body,value,&mut result);
     self.locals.leave(mark);self.known.clear();
     return result.unwrap_or(Ty::Unit);
    }
    // A directly constructed sum has no intrinsic Result/Option type.
    // Match the same strict contextual convention as tagged MIR: only
    // the current function's explicit sum return type can provide it.
    // Grouping is transparent to contextual type propagation.
    fn direct_variant(expr:&Expr)->bool{
     match expr{
      Expr::Group(inner)=>direct_variant(inner),
      Expr::Call{callee,..}=>matches!(callee.as_ref(),
       Expr::Variable(name) if matches!(
        name.as_str(),"Some"|"None"|"Ok"|"Err"
       )),
      _=>false,
     }
    }
    let coalescing=celc_parser::coalesce::fallback(arms).is_some();
    let expected=if let Some(hint)=celc_parser::coalesce::constructor_hint(scrutinee,arms){
     let payload=result_hint.cloned().unwrap_or_else(||self.clone().resolve(hint));
     if payload==Ty::Unit{
      self.diagnostics.push(err("CoalescingType","?? requires an Option payload and a fallback value"));
      return Ty::Other("<error>".into());
     }
     Some(Ty::Option(Box::new(payload)))
    }else if direct_variant(scrutinee)&&!coalescing&&
     matches!(self.return_ty,Ty::Option(_)|Ty::Result(_,_)){
     Some(self.return_ty.clone())
    }else{None};
    let scrutinee_ty=self.resolve_expected(scrutinee,expected.as_ref());
    if coalescing&&!matches!(scrutinee_ty,Ty::Option(_)){
     self.diagnostics.push(err("CoalescingType","left operand of ?? must be Option<T>"));
     return Ty::Other("<error>".into());
    }
    let mut bool_seen=HashSet::new();
    let mut integers=HashSet::new();
    let mut wide_integers=HashSet::new();
    let mut atoms=HashSet::new();
    let mut wildcard=false;
    let mut variants=HashSet::new();
    let mut result=result_hint.cloned();
    self.known.clear();
    for (index,arm) in arms.iter().enumerate(){
     let mark=self.locals.enter();
     self.known.clear();
     let already_complete=match &scrutinee_ty{
      Ty::Bool=>bool_seen.len()==2,
      Ty::Option(_)=>variants.contains("Some")&&variants.contains("None"),
      Ty::Result(_,_)=>variants.contains("Ok")&&variants.contains("Err"),
      Ty::Other(name)=>self.types.enum_variants(name).is_some_and(|all|
       all.iter().all(|variant|variants.contains(&format!("{name}::{}",variant.name)))),
      _=>false,
     };
     let is_synth_fallback=matches!(
      (&arm.pattern,arm.body.as_slice()),
      (Pattern::Wildcard,[Statement::Expr(Expr::Call{callee,..})])
       if matches!(callee.as_ref(),Expr::Variable(n) if matches!(n.as_str(),celc_parser::TRY_CLAUSE_INTRINSIC|celc_parser::RETHROW_INTRINSIC))
     );
     if (wildcard||already_complete)&&!is_synth_fallback{
      self.diagnostics.push(err("UnreachablePattern",
       format!("case branch {index} is unreachable")));
     }
     match &arm.pattern{
      Pattern::Wildcard=>{
       wildcard=true;
      }
      Pattern::Atom(name)=>{
       if scrutinee_ty!=Ty::Atom{
        self.diagnostics.push(err("PatternTypeMismatch",
         format!("atom pattern `:{name}` cannot match a value of type `{scrutinee_ty}`")));
       }
       if !atoms.insert(name){
        self.diagnostics.push(err("UnreachablePattern",
         format!("duplicate atom pattern {name:?}")));
       }
      }
      Pattern::Bool(value)=>{
       if scrutinee_ty!=Ty::Bool{
        self.diagnostics.push(err("PatternTypeMismatch",
         format!("boolean pattern cannot match a value of type `{scrutinee_ty}`")));
       }
       if !bool_seen.insert(*value){
        self.diagnostics.push(err("UnreachablePattern",
         format!("duplicate boolean pattern {value}")));
       }
      }
      Pattern::Integer(value)=>{
       if !scrutinee_ty.is_integer()
        || (matches!(scrutinee_ty,Ty::U64|Ty::Wide(WideInt::U128))&&*value<0)
        || matches!(scrutinee_ty,Ty::Narrow(kind) if !kind.contains(i128::from(*value))){
        self.diagnostics.push(err("PatternTypeMismatch",
         format!("integer pattern `{value}` cannot match a value of type `{scrutinee_ty}`")));
       }
       if !integers.insert(*value){
        self.diagnostics.push(err("UnreachablePattern",
         format!("duplicate integer pattern {value}")));
       }
      }
      Pattern::UnsignedInteger(value)=>{
       if !matches!(scrutinee_ty,Ty::U64|Ty::Wide(WideInt::U128|WideInt::I128)){
        self.diagnostics.push(err("PatternTypeMismatch",
         format!("unsigned integer pattern `{value}` cannot match a value of type `{scrutinee_ty}`")));
       }
       if !wide_integers.insert(*value){
        self.diagnostics.push(err("UnreachablePattern",
         format!("duplicate unsigned integer pattern {value}")));
       }
      }
      Pattern::Variant{name,binding}=>{
       let payload=self.variant_payload(&scrutinee_ty,name);
       if let Some(payload)=payload{
        if !variants.insert(name.clone()){
         self.diagnostics.push(err("UnreachablePattern",
          format!("duplicate variant pattern {name}")));
        }
        if payload.is_some()!=binding.is_some(){
         self.diagnostics.push(err("PatternTypeMismatch",
          format!("wrong variant binding arity for {name}")));
        }
        if let (Some(ty),Some(var))=(payload,binding){
         // A payload wildcard accepts the variant but does not add
         // an accessible variable to the arm's lexical scope.
         if var!="_"{
          if self.locals.contains_key(var){
           self.diagnostics.push(err("DuplicateBinding",
            format!("pattern binding shadows existing local {var}")));
          }else{
           self.locals.insert(var.clone(),ty);
          }
         }
        }
       }else{
        self.diagnostics.push(err("PatternTypeMismatch",
         format!("variant `{name}` cannot match a value of type `{scrutinee_ty}`")));
       }
      }
     }
     self.check_case_body(&arm.body,value,&mut result);
     self.locals.leave(mark);
     self.known.clear();
    }
    let sum_complete=match &scrutinee_ty{
     Ty::Option(_)=>variants.contains("Some")&&variants.contains("None"),
     Ty::Result(_,_)=>variants.contains("Ok")&&variants.contains("Err"),
     Ty::Other(name)=>self.types.enum_variants(name).is_some_and(|all|
      all.iter().all(|variant|variants.contains(&format!("{name}::{}",variant.name)))),
     _=>false,
    };
    if !(wildcard||sum_complete||scrutinee_ty==Ty::Bool&&bool_seen.len()==2){
     self.diagnostics.push(err("NonExhaustiveMatch",
      "case requires exhaustive patterns or a final wildcard"));
    }
    result.unwrap_or(Ty::Unit)
 }
 fn check_diverging_exception_call(&mut self,name:&str,arguments:&[Expr]){
  match name{
   n if celc_parser::is_throw_intrinsic_name(n)=>{
    if arguments.len()!=1{
     self.diagnostics.push(err("ArgumentCount","throw expects 1 atom argument"));
    }
    for arg in arguments{
     let actual=self.resolve_expected(arg,Some(&Ty::Atom));
     if actual!=Ty::Atom{
      self.diagnostics.push(err("TypeMismatch",format!("throw expects `atom`, got `{actual}`")));
     }
    }
   }
   n if celc_parser::is_raise_intrinsic_name(n)=>{
    if arguments.len()!=2{
     self.diagnostics.push(err("ArgumentCount","raise expects 2 atom arguments (class, reason)"));
    }
    if let Some(Expr::Atom(cls))=arguments.first(){
     if !matches!(cls.as_str(),"error"|"exit"|"throw"){
      self.diagnostics.push(err("InvalidExceptionClass",format!("raise class must be 'error', 'exit', or 'throw', got '{cls}'")));
     }
    }
    for arg in arguments{
     let actual=self.resolve_expected(arg,Some(&Ty::Atom));
     if actual!=Ty::Atom{
      self.diagnostics.push(err("TypeMismatch",format!("raise expects `atom`, got `{actual}`")));
     }
    }
   }
   _=>{
    if !arguments.is_empty(){
     self.diagnostics.push(err("ArgumentCount",format!("{name} takes no arguments")));
    }
   }
  }
 }
 fn resolve_try(&mut self,t:&celc_parser::TryCatchExpr,value:bool,expected:Option<&Ty>)->Ty{
  let mark_body=self.locals.enter();
  self.known.clear();
  let mut body_res=if t.of_matcher.is_some(){None}else{expected.cloned()};
  let body_wants_val=t.of_matcher.is_some()||value;
  self.check_case_body(&t.body,body_wants_val,&mut body_res);
  self.locals.leave(mark_body);
  self.known.clear();
  let mut result_ty=expected.cloned();
  if let Some((of_var,of_expr))=&t.of_matcher{
   let mark_of=self.locals.enter();
   self.known.clear();
   self.locals.insert(of_var.clone(),body_res.unwrap_or(Ty::Unit));
   if value{
    if expr_diverges(of_expr){
     let _=self.resolve_expected(of_expr,result_ty.as_ref());
    }else{
     let actual=self.resolve_expected(of_expr,result_ty.as_ref());
     if let Some(exp)=&result_ty{
      if !compatible(exp,&actual,of_expr){
       self.diagnostics.push(err("TypeMismatch",format!("`try ... of` branch expects `{exp}`, but got `{actual}`")));
      }
     }else{
      result_ty=Some(actual);
     }
    }
   }else if let Expr::Case{scrutinee,arms}=of_expr.as_ref(){
    self.match_arms(scrutinee,arms,false,None);
   }else{
    let _=self.resolve(of_expr);
   }
   self.locals.leave(mark_of);
   self.known.clear();
  }else if value&&!block_diverges(&t.body){
   result_ty=body_res;
  }
  if let Some((catch_var,has_trace,catch_expr))=&t.catch_matcher{
   let mark_catch=self.locals.enter();
   self.known.clear();
   let tup_ty=if *has_trace{
    Ty::Tuple(vec![Ty::Atom,Ty::Atom,Ty::String])
   }else{
    Ty::Tuple(vec![Ty::Atom,Ty::Atom])
   };
   self.locals.insert(catch_var.clone(),tup_ty);
   if value{
    if expr_diverges(catch_expr){
     let _=self.resolve_expected(catch_expr,result_ty.as_ref());
    }else{
     let actual=self.resolve_expected(catch_expr,result_ty.as_ref());
     if let Some(exp)=&result_ty{
      if !compatible(exp,&actual,catch_expr){
       self.diagnostics.push(err("TypeMismatch",format!("`catch` branch expects `{exp}`, but got `{actual}`")));
      }
     }else{
      result_ty=Some(actual);
     }
    }
   }else if let Expr::Case{scrutinee,arms}=catch_expr.as_ref(){
    self.match_arms(scrutinee,arms,false,None);
   }else{
    let _=self.resolve(catch_expr);
   }
   self.locals.leave(mark_catch);
   self.known.clear();
  }
  if !t.after_body.is_empty(){
   let mark_after=self.locals.enter();
   self.known.clear();
   for s in &t.after_body{self.stmt(s);}
   self.locals.leave(mark_after);
   self.known.clear();
  }
  result_ty.unwrap_or(Ty::Unit)
 }
 fn variant_payload(&self,ty:&Ty,name:&str)->Option<Option<Ty>>{
  match (ty,name){
   (Ty::Option(child),"Some")|(Ty::Result(child,_),"Ok")|(Ty::Result(_,child),"Err")=>
    Some(Some((**child).clone())),
   (Ty::Option(_),"None")=>Some(None),
   (Ty::Other(owner),qualified)=>self.types.constructor(qualified)
    .filter(|variant|variant.enum_name==owner)
    .map(|variant|variant.payload.map(Ty::from_ast)),
   _=>None,
  }
 }
}
/// Conservative CFG return coverage for all syntax currently emitted
/// by the scalar and Actor frontends. A while loop never proves a
/// return (its condition might be false), and a nonexhaustive integer
/// match cannot prove a value even if all listed arms return.
fn block_returns(body:&[Statement],types:&AggregateTypes)->bool{
 for statement in body{
  if statement_returns(statement,types){return true;}
 }
 false
}
fn statement_returns(statement:&Statement,types:&AggregateTypes)->bool{
 match statement{
  Statement::Return(_)=>true,
  Statement::Block(body)=>block_returns(body,types),
  Statement::If{then_body,else_body,..}=>!else_body.is_empty()&&
   block_returns(then_body,types)&&block_returns(else_body,types),
  Statement::Match{arms,..}=>{
   let exhaustive=arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Wildcard))||
    (arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Bool(true)))&&
     arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Bool(false))))||
    (arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Variant{name,..} if name=="Some"))&&
     arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Variant{name,..} if name=="None")))||
    (arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Variant{name,..} if name=="Ok"))&&
     arms.iter().any(|arm|matches!(&arm.pattern,Pattern::Variant{name,..} if name=="Err")))||
    types.enum_patterns_complete(arms.iter().filter_map(|arm|match &arm.pattern{
     Pattern::Variant{name,..}=>Some(name.as_str()),_=>None,
    }));
   exhaustive&&!arms.is_empty()&&arms.iter().all(|arm|block_returns(&arm.body,types))
  }
  Statement::Expr(expr)=>expr_diverges(expr),
  Statement::Let{..}|Statement::While{..}|Statement::For{..}|
  Statement::Break|Statement::Continue=>false,
 }
}
fn expr_diverges(expr:&Expr)->bool{
 match expr{
  Expr::Group(inner)=>expr_diverges(inner),
  Expr::Call{callee,..}=>matches!(callee.as_ref(),Expr::Variable(n) if celc_parser::is_diverging_exception_intrinsic(n)),
  Expr::Case{arms,..}=>!arms.is_empty()&&arms.iter().all(|a|block_diverges(&a.body)),
  Expr::Try(t)=>{
   let normal_div=block_diverges(&t.body)||t.of_matcher.as_ref().is_some_and(|(_,e)|expr_diverges(e));
   let catch_div=t.catch_matcher.as_ref().is_none_or(|(_,_,e)|expr_diverges(e));
   (normal_div&&catch_div)||block_diverges(&t.after_body)
  }
  _=>false,
 }
}
fn block_diverges(body:&[Statement])->bool{
 body.iter().any(|s|match s{
  Statement::Return(_)=>true,
  Statement::Expr(e)=>expr_diverges(e),
  Statement::Block(inner)=>block_diverges(inner),
  Statement::If{then_body,else_body,..}=>!else_body.is_empty()&&block_diverges(then_body)&&block_diverges(else_body),
  Statement::Match{arms,..}=>!arms.is_empty()&&arms.iter().all(|a|block_diverges(&a.body)),
  _=>false,
 })
}
fn has_try_expr(expr:&Expr)->bool{
 match expr{
  Expr::Case{scrutinee,arms}=>has_try_expr(scrutinee)||arms.iter().any(|arm|has_try_statements(&arm.body)),
  Expr::Try(t)=>has_try_statements(&t.body)
   ||t.of_matcher.as_ref().is_some_and(|(_,e)|has_try_expr(e))
   ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|has_try_expr(e))
   ||has_try_statements(&t.after_body),
  Expr::Unary{operator,operand}=>operator=="try"||has_try_expr(operand),
  Expr::Binary{left,right,..}=>has_try_expr(left)||has_try_expr(right),
  Expr::Group(inner)|Expr::Field{base:inner,..}=>has_try_expr(inner),
  Expr::Call{callee,arguments}=>has_try_expr(callee)||
   arguments.iter().any(has_try_expr),
  Expr::Record{fields,..}=>fields.iter().any(|(_,value)|has_try_expr(value)),
  Expr::Array(values)=>values.iter().any(has_try_expr),
  Expr::MapLiteral(entries)=>entries.iter().any(|(key,value)|has_try_expr(key)||has_try_expr(value)),
  Expr::BinaryLiteral(values)=>values.iter().any(has_try_expr),
  Expr::Comprehension{output,qualifiers}=>{
   let output=match output{
    ComprehensionOutput::List(head)=>has_try_expr(head),
    ComprehensionOutput::Map{key,value}=>has_try_expr(key)||has_try_expr(value),
    ComprehensionOutput::Binary(bytes)=>bytes.iter().any(has_try_expr),
   };
   output||qualifiers.iter().any(|qualifier|match qualifier{
    Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}=>has_try_expr(iterable),
    Qualifier::Filter(condition)=>has_try_expr(condition),
   })
  }
  Expr::Index{base,index}=>has_try_expr(base)||has_try_expr(index),
  Expr::Slice{base,start,end}=>has_try_expr(base)||start.as_deref().is_some_and(has_try_expr)||
   end.as_deref().is_some_and(has_try_expr),
  _=>false,
 }
}
fn has_try_statements(body:&[Statement])->bool{
 body.iter().any(|statement|match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>has_try_expr(value),
  Statement::Return(value)=>value.as_ref().is_some_and(has_try_expr),
  Statement::Block(body)=>has_try_statements(body),
  Statement::If{condition,then_body,else_body}=>has_try_expr(condition)||
   has_try_statements(then_body)||has_try_statements(else_body),
  Statement::While{condition,body}=>has_try_expr(condition)||
   has_try_statements(body),
  Statement::For{iterable,body,..}=>has_try_expr(iterable)||has_try_statements(body),
  Statement::Break|Statement::Continue=>false,
  Statement::Match{scrutinee,arms}=>has_try_expr(scrutinee)||
   arms.iter().any(|arm|has_try_statements(&arm.body)),
 })
}
fn is_sum_type(ty:&Type)->bool{
 matches!(ty.name.as_str(),"Option"|"Result")||
 ty.arguments.iter().any(is_sum_type)
}
fn has_aggregate_expr(expr:&Expr,types:&AggregateTypes,
 functions:&HashMap<String,(Vec<Ty>,Ty)>
)->bool{
 match expr{
  Expr::Case{scrutinee,arms}=>has_aggregate_expr(scrutinee,types,functions)||
   arms.iter().any(|arm|has_aggregate_statements(&arm.body,types,functions)),
  Expr::Try(t)=>t.catch_matcher.is_some()
   ||has_aggregate_statements(&t.body,types,functions)
   ||t.of_matcher.as_ref().is_some_and(|(_,e)|has_aggregate_expr(e,types,functions))
   ||has_aggregate_statements(&t.after_body,types,functions),
  Expr::Record{..}|Expr::Array(_)|Expr::Slice{..}|Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>true,
  Expr::Unary{operator,..} if celc_parser::list_patterns::pack_word_endian(operator).is_some()=>true,
  Expr::Index{base,index}=>has_aggregate_expr(base,types,functions)||has_aggregate_expr(index,types,functions),
  Expr::Variable(name)=>types.constructor(name).is_some(),
  Expr::Group(inner)|Expr::Field{base:inner,..}|Expr::Unary{operand:inner,..}=>
   has_aggregate_expr(inner,types,functions),
  Expr::Binary{left,right,..}=>has_aggregate_expr(left,types,functions)||
   has_aggregate_expr(right,types,functions),
  Expr::Call{callee,arguments}=>matches!(callee.as_ref(),Expr::Variable(name) if
    is_vec_intrinsic(name)||is_string_mutation(name)||is_string_query(name)||is_collection_intrinsic(name)||
    matches!(name.as_str(),"len"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|"clone"))||
   has_aggregate_expr(callee,types,functions)||
   matches!(callee.as_ref(),Expr::Variable(name) if functions.get(name)
    .is_some_and(|(_,result)|types.contains_aggregate(result)))||
   arguments.iter().any(|arg|has_aggregate_expr(arg,types,functions)),
  _=>false,
 }
}
fn has_aggregate_statements(body:&[Statement],types:&AggregateTypes,
 functions:&HashMap<String,(Vec<Ty>,Ty)>
)->bool{
 body.iter().any(|statement|match statement{
  Statement::Let{ty,value,..}=>ty.as_ref().is_some_and(|ty|
   types.contains_aggregate(&Ty::from_ast(ty)))||has_aggregate_expr(value,types,functions),
  Statement::Expr(value)=>has_aggregate_expr(value,types,functions),
  Statement::Return(value)=>value.as_ref().is_some_and(|expr|has_aggregate_expr(expr,types,functions)),
  Statement::Block(body)=>has_aggregate_statements(body,types,functions),
  Statement::If{condition,then_body,else_body}=>has_aggregate_expr(condition,types,functions)||
   has_aggregate_statements(then_body,types,functions)||has_aggregate_statements(else_body,types,functions),
  Statement::While{condition,body}=>has_aggregate_expr(condition,types,functions)||
   has_aggregate_statements(body,types,functions),
  // Iteration itself belongs to the collection-value profile, even if
  // its source/body do not contain another explicit collection form.
  Statement::For{..}=>true,
  Statement::Match{scrutinee,arms}=>has_aggregate_expr(scrutinee,types,functions)||
   arms.iter().any(|arm|has_aggregate_statements(&arm.body,types,functions)),
  Statement::Break|Statement::Continue=>false,
 })
}
fn check_fn(
 f:&Function, fields:&HashMap<String,Ty>,
 functions:&HashMap<String,(Vec<Ty>,Ty)>,types:&AggregateTypes,mode:CheckMode,
 spans:Option<&celc_parser::FunctionSpans>
)->Vec<Diagnostic>{
 check_fn_locals(f,fields,functions,types,mode,spans,None)
}
enum LocalInference<'a>{Roots(&'a mut Vec<(usize,Type)>),All(&'a mut HashMap<*const Statement,Type>)}
struct CheckMode{in_actor:bool,native_entry:bool,managed_vm:bool,pool:TypePool}
fn check_fn_locals(
 f:&Function, fields:&HashMap<String,Ty>,
 functions:&HashMap<String,(Vec<Ty>,Ty)>,types:&AggregateTypes,mode:CheckMode,
 spans:Option<&celc_parser::FunctionSpans>,
 mut inferred:Option<LocalInference<'_>>
)->Vec<Diagnostic>{
 let CheckMode{in_actor,native_entry,managed_vm,pool}=mode;
 let mut diagnostics=Vec::new();
 let has_aggregate_signature=f.params.iter().any(|parameter|
  types.contains_aggregate(&Ty::from_ast(&parameter.ty)))||
  f.output.as_ref().is_some_and(|ty|types.contains_aggregate(&Ty::from_ast(ty)));
 if (f.is_async||in_actor)&&!managed_vm&&(has_aggregate_signature||
    has_aggregate_statements(&f.body,types,functions)){
  diagnostics.push(err("AggregateBackendUnsupported",
   "user-defined aggregates are only supported in synchronous non-Actor functions"));
 }
 if native_entry&&f.name=="main"{
  if let Err(error)=celc_parser::native_entry::validate_return(f.output.as_ref()){
   diagnostics.push(err(error.code,error.message));
  }
 }
 // Native Actor continuations and async functions do not yet have
 // a tagged value frame ABI or rollback-safe ? early-return lowering.
 // Reject explicitly at HIR instead of accepting and silently
 // generating a scalar/old-frame continuation.
 if (f.is_async||in_actor)&&!managed_vm&&(
  has_try_statements(&f.body)||
  f.output.as_ref().is_some_and(is_sum_type)||
  f.params.iter().any(|parameter|is_sum_type(&parameter.ty))
 ){
  diagnostics.push(err("SumBackendUnsupported",
   "Option/Result and ? are not yet supported in Actor/async code generation"));
 }
 let mut locals=LocalBindings::with_pool(pool);
 for param in &f.params{
  validate_type(&param.ty,types,&mut diagnostics);
  if locals.insert(param.name.clone(),Ty::from_ast(&param.ty)).is_some(){
   diagnostics.push(err("DuplicateParameter",format!("duplicate parameter {}",param.name)));
  }
 }
 if let Some(output)=&f.output{validate_type(output,types,&mut diagnostics);}
 let mut ctx=Context{locals,fields:fields.clone(),functions,types,diagnostics,
  restricted_aggregates:(f.is_async||in_actor)&&!managed_vm,in_actor,
  return_ty:f.output.as_ref().map(Ty::from_ast).unwrap_or(Ty::Unit),
  loop_depth:0,known:HashMap::new(),
  inferred_types:if matches!(&inferred,Some(LocalInference::All(_))){Some(HashMap::new())}else{None}};
 // The final expression of a value-returning function is an implicit
 // return, so it is checked against the declared return type instead
 // of being resolved without context. Without this, `None` and `Some`
 // in tail position could not infer their payload type.
 stamp_diagnostics(&mut ctx.diagnostics,spans,spans.map(|s|s.decl));
 let total=f.body.len();
 for (index,stmt) in f.body.iter().enumerate(){
  let before=ctx.diagnostics.len();
  let stmt_loc=spans.and_then(|s|s.body_statements.get(index).or_else(||s.statements.get(index)).copied());
  if index+1==total&&f.output.is_some(){
   if let Statement::Expr(expr)=stmt{
    let expected=ctx.return_ty.clone();
    let actual=ctx.resolve_expected(expr,Some(&expected));
    if !compatible(&expected,&actual,expr){
     ctx.diagnostics.push(err("ReturnType",format!(
      "function tail expression has type `{actual}`, which does not match declared return type `{expected}`")));
    }
    stamp_diagnostics(&mut ctx.diagnostics[before..],spans,stmt_loc);
    continue;
   }
  }
  ctx.stmt(stmt);
  stamp_diagnostics(&mut ctx.diagnostics[before..],spans,stmt_loc);
  if let (Some(LocalInference::Roots(inferred)),Statement::Let{name,ty:None,..})=(inferred.as_mut(),stmt){
   if let Some(ty)=ctx.locals.get(name){inferred.push((index,ty.to_ast()));}
  }
 }
 // A non-unit function must return on EVERY reachable control-flow
 // path. Previously a branch-only return could fall through the
 // native LLVM function, which is an ABI and type-safety hazard.
 // A trailing expression is the implicit return value, so it counts
 // as a return path here; its type is enforced during MIR lowering.
 let tail_returns=matches!(f.body.last(),Some(Statement::Expr(_)));
 if f.output.is_some()&&ctx.return_ty!=Ty::Unit&&
    !block_returns(&f.body,types)&&!tail_returns{
  let before=ctx.diagnostics.len();
  ctx.diagnostics.push(err("MissingReturn",format!(
   "function `{}` must return `{}` on every code path, but can reach the end without returning",f.name,ctx.return_ty
  )));
  stamp_diagnostics(&mut ctx.diagnostics[before..],spans,spans.map(|s|s.decl));
 }
 if let Some(LocalInference::All(inferred))=inferred{*inferred=ctx.inferred_types.take().unwrap_or_default();}
 ctx.diagnostics
}
fn check_actor(actor:&Actor,funcs:&HashMap<String,(Vec<Ty>,Ty)>,types:&AggregateTypes,actor_vm:bool,pool:&TypePool,spans:&HashMap<String,celc_parser::FunctionSpans>)->Vec<Diagnostic>{
 let mut errs=Vec::new();let mut fields=HashMap::new();
 if actor_vm&&(!actor.params.is_empty()||!actor.upgrades.is_empty()){
  errs.push(err("ActorVmProfileUnsupported","Actor VM constructor parameters and source upgrade blocks are not supported"));
 }
 for parameter in &actor.params{
  validate_type(&parameter.ty,types,&mut errs);
  if !actor_vm&&types.contains_aggregate(&Ty::from_ast(&parameter.ty)){
   errs.push(err("AggregateBackendUnsupported","Actor constructor parameters cannot contain user-defined aggregates"));
  }
 }
 let mut field_ids=HashSet::new();
 for field in &actor.state{
  if let Some(id)=field.id{
   if id==0||!field_ids.insert(id){
    errs.push(err("InvalidStateFieldId",
     format!("zero or duplicate state field ID {id}")));
   }
  }
  validate_type(&field.ty,types,&mut errs);
  let ty=Ty::from_ast(&field.ty);
  if !actor_vm&&types.contains_aggregate(&ty){
   errs.push(err("AggregateBackendUnsupported","Actor state cannot contain user-defined aggregates"));
  }
  if fields.insert(field.name.clone(),ty.clone()).is_some(){
   errs.push(err("DuplicateField",format!("duplicate field {}",field.name)));
  }
  let literal_ty=if actor_vm{
   let mut initial=Context{locals:LocalBindings::with_pool(pool.clone()),fields:HashMap::new(),functions:funcs,types,
    diagnostics:Vec::new(),restricted_aggregates:false,in_actor:false,return_ty:Ty::Unit,
    loop_depth:0,known:HashMap::new(),inferred_types:None};
   let actual=initial.resolve_expected(&field.initial,Some(&ty));
   errs.extend(initial.diagnostics);actual
  }else{match &field.initial{
   Expr::Unary{operator,..} if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>{
    Ty::from_ast(&Type{name:celc_parser::narrow::typed_int_literal_target(operator).unwrap().into(),arguments:vec![]})
   }
   Expr::Integer(_)=>Ty::I64,Expr::UnsignedInteger(_)=>Ty::U64,
   Expr::WideInteger(_)=>Ty::Wide(WideInt::U128),
   Expr::Char(_)=>Ty::Char,
   Expr::Float(text)=>match ty{
    Ty::Float(kind) if kind.parse_literal(text).is_some()=>Ty::Float(kind),
    _=>Ty::Other("<invalid float>".into()),
   },
   Expr::Boolean(_)=>Ty::Bool,
   Expr::Atom(_)=>Ty::Atom,
   Expr::String(_)=>Ty::String,_=>Ty::Other("<expression>".into()),
  }};
  if !compatible(&ty,&literal_ty,&field.initial){
   errs.push(err("TypeMismatch",format!("invalid initializer for {}",field.name)));
  }
 }
 let mut handler_ids=HashSet::new();
 for handler in &actor.handlers{
  if let Some(id)=handler.message_id{
   if id==0||!handler_ids.insert(id){
    errs.push(err("InvalidHandlerId",
     format!("zero or duplicate handler message ID {id}")));
   }
  }
  if actor_vm&&handler.is_async{
   errs.push(err("ActorVmAsyncUnsupported","Owned Actor VM handlers must be synchronous; async uses a separate frame profile"));
  }
  let handler_spans=spans.get(&celc_parser::actor_handler_span_key(&actor.name,&handler.name));
  errs.extend(check_fn(handler,&fields,funcs,types,CheckMode{in_actor:true,native_entry:!actor_vm,managed_vm:actor_vm&&!handler.is_async,pool:pool.clone()},handler_spans));
 }
 let mut edges=HashSet::new();
 for upgrade in &actor.upgrades{
  if has_aggregate_statements(&upgrade.body,types,funcs){
   errs.push(err("AggregateBackendUnsupported","Actor upgrades cannot contain user-defined aggregates"));
  }
  if upgrade.from==0||upgrade.from>=upgrade.to||
     !edges.insert((upgrade.from,upgrade.to))||
     actor.state_version.is_some_and(|version|upgrade.to>version){
   errs.push(err("InvalidUpgrade",
    format!("invalid, duplicate or out-of-range upgrade {} -> {} for declared {:?}",upgrade.from,upgrade.to,actor.state_version)));
  }
 }
 errs
}
/// Infer a concrete, parameterless snippet's final expression before its
/// normal full semantic check. Call after generic specialization. This is
/// the same Context used for ordinary functions, not a second type system.
pub fn infer_tail(program:&Program,name:&str)->Result<Option<Type>,Vec<Diagnostic>>{
 infer_tail_profile(program,name,false)
}
/// Infer a parameterless snippet using the same Context while permitting
/// its async declaration; full Owned async validation follows separately.
pub fn infer_async_tail(program:&Program,name:&str)->Result<Option<Type>,Vec<Diagnostic>>{
 infer_tail_profile(program,name,true)
}
/// Annotate root-scope lets in a concrete ordinary async function using the
/// same checking context and declared return type as normal HIR validation.
/// Nested scopes remain unchanged; they cannot become carried frame locals.
/// Link and specialize first, and inject any host/builtin signatures. Full
/// program, effect and ownership validation is still required by the caller.
pub fn infer_async_locals(program:&Program,name:&str)->Result<Function,Vec<Diagnostic>>{
 infer_async_function(program,name,false)
}
/// Annotate lets in every lexical scope for structured async control flow.
/// Types are recorded by the normal scoped checker in source traversal order.
pub fn infer_async_body(program:&Program,name:&str)->Result<Function,Vec<Diagnostic>>{
 infer_async_function(program,name,true)
}
fn infer_async_function(program:&Program,name:&str,all:bool)->Result<Function,Vec<Diagnostic>>{
 let normalized=celc_parser::local_infer::normalize_program(program);
 let program=normalized.as_ref().unwrap_or(program);
 if !program.imports.is_empty(){
  return Err(vec![err("UnlinkedImports","link async imports before inferring locals")]);
 }
 let (types,mut errors)=AggregateTypes::build(program);
 let mut functions=HashMap::new();
 for item in &program.items{
  if let Item::Function(function)=item{
   if functions.insert(function.name.clone(),(function.params.iter().map(|p|Ty::from_ast(&p.ty)).collect(),
    function.output.as_ref().map(Ty::from_ast).unwrap_or(Ty::Unit))).is_some(){
    errors.push(err("DuplicateItem",format!("duplicate function {}",function.name)));
   }
  }
 }
 if !errors.is_empty(){return Err(errors);}
 let Some(function)=program.items.iter().find_map(|item|match item{
  Item::Function(function) if function.name==name=>Some(function),_=>None,
 })else{return Err(vec![err("AsyncEntry","unknown async function")]);};
 if !function.is_async||!function.type_params.is_empty(){
  return Err(vec![err("AsyncEntry","async local inference requires a concrete async function")]);
 }
 let mut inferred=Vec::new();
 let mut all_types=HashMap::new();
 let mut function=function.clone();
 let collector=if all{LocalInference::All(&mut all_types)}else{LocalInference::Roots(&mut inferred)};
 let diagnostics=check_fn_locals(&function,&HashMap::new(),&functions,&types,
  CheckMode{in_actor:false,native_entry:false,managed_vm:true,pool:TypePool::default()},program.spans.get(&function.name),Some(collector));
 if !diagnostics.is_empty(){return Err(diagnostics);}
 // Expression branches may check their locals while inferring an enclosing
 // statement. Annotate statement bodies by identity rather than visit order.
 fn annotate_expr(expr:&mut Expr,types:&mut HashMap<*const Statement,Type>){
  if let Expr::Case{scrutinee,arms}=expr{
   annotate_expr(scrutinee,types);
   for arm in arms{annotate(&mut arm.body,types);}
   return;
  }
  if let Expr::Try(t)=expr{
   annotate(&mut t.body,types);
   if let Some((_,e))=&mut t.of_matcher{annotate_expr(e,types);}
   if let Some((_,_,e))=&mut t.catch_matcher{annotate_expr(e,types);}
   annotate(&mut t.after_body,types);
   return;
  }
  celc_parser::ast_walk::children(expr,&mut |child|annotate_expr(child,types));
 }
 fn annotate(body:&mut [Statement],types:&mut HashMap<*const Statement,Type>){
  for statement in body{
   let key=std::ptr::from_ref(&*statement);
   match statement{
    Statement::Let{ty,value,..}=>{
     if ty.is_none(){*ty=types.remove(&key);}
     annotate_expr(value,types);
    }
    Statement::Expr(value)|Statement::Return(Some(value))=>annotate_expr(value,types),
    Statement::Block(body)=>annotate(body,types),
    Statement::While{condition,body}=>{annotate_expr(condition,types);annotate(body,types);}
    Statement::For{iterable,body,..}=>{annotate_expr(iterable,types);annotate(body,types);}
    Statement::If{condition,then_body,else_body}=>{
     annotate_expr(condition,types);
     annotate(then_body,types);
     annotate(else_body,types);
    }
    Statement::Match{scrutinee,arms}=>{
     annotate_expr(scrutinee,types);
     for arm in arms{annotate(&mut arm.body,types);}
    }
    Statement::Return(None)|Statement::Break|Statement::Continue=>{},
   }
  }
 }
 if all{annotate(&mut function.body,&mut all_types);}
 for (index,ty) in inferred{
  if let Statement::Let{ty:annotation,..}=&mut function.body[index]{*annotation=Some(ty);}
 }
 Ok(function)
}
/// Infer one concrete synchronous Shell entry and its final root-scope
/// bindings. Existing session values are ordinary typed parameters; new
/// root-level lets follow them in declaration order. Nested scopes do not
/// escape. A trailing assignment is a unit statement, not a returned value.
/// Call after specialization, then run the full semantic/effect/
/// ownership checks with the inferred output before executing or committing
/// bindings. This helper does not validate moves or waive duplicate bindings.
pub fn infer_shell(program:&Program,name:&str)->Result<(Option<Type>,Vec<Parameter>),Vec<Diagnostic>>{
 infer_shell_profile(program,name,false)
}
/// Infer an async Shell entry with typed session parameters and retained root
/// bindings. Inject standard-library signatures before this call; complete
/// Owned async type/effect/ownership checks must follow output inference.
pub fn infer_async_shell(program:&Program,name:&str)->Result<(Option<Type>,Vec<Parameter>),Vec<Diagnostic>>{
 infer_shell_profile(program,name,true)
}
fn is_assignment(expr:&Expr)->bool{
 match expr{
  Expr::Group(inner)=>is_assignment(inner),
  Expr::Binary{operator,..}=>matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="),
  _=>false,
 }
}
fn infer_shell_profile(program:&Program,name:&str,allow_async:bool)->Result<(Option<Type>,Vec<Parameter>),Vec<Diagnostic>>{
 let normalized=celc_parser::local_infer::normalize_program(program);
 let program=normalized.as_ref().unwrap_or(program);
 let (types,errors)=AggregateTypes::build(program);
 if !errors.is_empty(){return Err(errors);}
 let Some(function)=program.items.iter().find_map(|item|match item{
  Item::Function(function) if function.name==name=>Some(function),_=>None,
 })else{return Err(vec![err("EvalEntry","unknown Shell entry")]);};
 if !function.type_params.is_empty()||function.is_async&&!allow_async{
  return Err(vec![err("EvalEntry",if allow_async{"Shell entry must be concrete"}else{"Shell entry must be concrete and synchronous"})]);
 }
 let functions=program.items.iter().filter_map(|item|match item{
  Item::Function(f)=>Some((f.name.clone(),(f.params.iter().map(|p|Ty::from_ast(&p.ty)).collect(),
   f.output.as_ref().map(Ty::from_ast).unwrap_or(Ty::Unit)))),_=>None,
 }).collect();
 let mut context=Context{locals:LocalBindings::default(),fields:HashMap::new(),functions:&functions,
  types:&types,restricted_aggregates:false,in_actor:false,diagnostics:Vec::new(),
  return_ty:Ty::Unit,loop_depth:0,known:HashMap::new(),inferred_types:None};
 let mut ordered=Vec::new();let mut seen=HashSet::new();
 for parameter in &function.params{
  context.locals.insert(parameter.name.clone(),Ty::from_ast(&parameter.ty));
  if seen.insert(parameter.name.clone()){ordered.push(parameter.name.clone());}
 }
 let tail=function.body.last().and_then(|statement|match statement{
  Statement::Expr(expr)|Statement::Return(Some(expr))=>Some(expr),_=>None,
 });
 let prefix=if tail.is_some(){function.body.len().saturating_sub(1)}else{function.body.len()};
 for statement in &function.body[..prefix]{
  context.stmt(statement);
  if let Statement::Let{name,..}=statement{
   if seen.insert(name.clone()){ordered.push(name.clone());}
  }
 }
 // As with infer_tail, the return context is not known until inference
 // finishes. Full checking must revisit the original body, including all
 // parameter and prefix diagnostics, before synthesizing a state return.
 context.diagnostics.clear();
 let result=match function.body.last(){
  Some(statement @ Statement::Expr(expr)) if is_assignment(expr)=>{context.stmt(statement);Ty::Unit},
  _=>tail.map(|expr|context.resolve(expr)).unwrap_or(Ty::Unit),
 };
 if !context.diagnostics.is_empty(){
  let fn_spans=program.spans.get(&function.name);
  let tail_loc=fn_spans.and_then(|s|s.body_statements.last().or_else(||s.statements.last()).copied());
  stamp_diagnostics(&mut context.diagnostics,fn_spans,tail_loc);
  return Err(context.diagnostics);
 }
 let bindings=ordered.into_iter().filter_map(|name|context.locals.get(&name)
  .map(|ty|Parameter{name,ty:ty.to_ast()})).collect();
 Ok((if result==Ty::Unit{None}else{Some(result.to_ast())},bindings))
}
fn infer_tail_profile(program:&Program,name:&str,allow_async:bool)->Result<Option<Type>,Vec<Diagnostic>>{
 let normalized=celc_parser::local_infer::normalize_program(program);
 let program=normalized.as_ref().unwrap_or(program);
 let (types,errors)=AggregateTypes::build(program);
 if !errors.is_empty(){return Err(errors);}
 let Some(function)=program.items.iter().find_map(|item|match item{
  Item::Function(function) if function.name==name=>Some(function),_=>None,
 })else{return Err(vec![err("EvalEntry","unknown snippet entry")]);};
 if !function.params.is_empty()||!function.type_params.is_empty()||function.is_async&&!allow_async{
  return Err(vec![err("EvalEntry","snippet entry must be concrete, synchronous and parameterless")]);
 }
 let functions=program.items.iter().filter_map(|item|match item{
  Item::Function(f)=>Some((f.name.clone(),(f.params.iter().map(|p|Ty::from_ast(&p.ty)).collect(),
   f.output.as_ref().map(Ty::from_ast).unwrap_or(Ty::Unit)))),_=>None,
 }).collect();
 let mut context=Context{locals:LocalBindings::default(),fields:HashMap::new(),functions:&functions,
  types:&types,restricted_aggregates:false,in_actor:false,diagnostics:Vec::new(),
  return_ty:Ty::Unit,loop_depth:0,known:HashMap::new(),inferred_types:None};
 let tail=function.body.last().and_then(|statement|match statement{
  Statement::Expr(expr)|Statement::Return(Some(expr))=>Some(expr),_=>None,
 });
 let prefix=if tail.is_some(){function.body.len().saturating_sub(1)}else{function.body.len()};
 for statement in &function.body[..prefix]{context.stmt(statement);}
 // Prefix checking builds the lexical environment, but its return context
 // is not known yet. Full check_dynamic runs again with the inferred result
 // and reports ALL prefix diagnostics, including invalid early returns.
 context.diagnostics.clear();
 let result=tail.map(|expr|context.resolve(expr)).unwrap_or(Ty::Unit);
 if !context.diagnostics.is_empty(){
  let fn_spans=program.spans.get(&function.name);
  let tail_loc=fn_spans.and_then(|s|s.body_statements.last().or_else(||s.statements.last()).copied());
  stamp_diagnostics(&mut context.diagnostics,fn_spans,tail_loc);
  return Err(context.diagnostics);
 }
 Ok(if result==Ty::Unit{None}else{Some(result.to_ast())})
}
pub fn check_unused_vars(program:&Program)->Vec<Diagnostic>{
 celc_parser::dead_bindings::collect_unused_warnings(program).into_iter().map(|w|Diagnostic{
  severity:Severity::Warning,
  code:"W_UNUSED_VAR",
  message:w.message(),
  location:w.location,
  file:w.file,
 }).collect()
}
pub fn check(program:&Program)->Vec<Diagnostic>{check_profile(program,true,false,false)}
/// The dynamic entry returns a typed value rather than a C process status.
/// All ordinary type/effect/ownership and Actor/async restrictions remain.
pub fn check_dynamic(program:&Program)->Vec<Diagnostic>{check_profile(program,false,false,false)}
/// Rich synchronous Actor values for the managed MIR interpreter only.
/// Native Actor and async entry points keep their previous restrictions.
pub fn check_actor_vm(program:&Program)->Vec<Diagnostic>{check_profile(program,false,true,false)}
/// Rich ordinary async values for the explicitly managed async interpreter.
/// Actor handlers keep their existing native/async restrictions.
pub fn check_owned_async_vm(program:&Program)->Vec<Diagnostic>{check_profile(program,false,false,true)}
fn check_profile(program:&Program,native_entry:bool,actor_vm:bool,owned_async_vm:bool)->Vec<Diagnostic>{
 if let Err(e)=celc_parser::ast_budget::validate_program(program){return vec![err("AstBudget",e.message)];}
 let normalized=celc_parser::local_infer::normalize_program(program);
 let program=normalized.as_ref().unwrap_or(program);
 let (types,mut errors)=AggregateTypes::build(program);
 let pool=TypePool::default();
 let mut functions=HashMap::new();let mut names=HashSet::new();
 for name in celc_parser::value_builtins::NAMES{let(params,result)=celc_parser::value_builtins::signature(name).unwrap();functions.insert((*name).to_owned(),(params.iter().map(Ty::from_ast).collect(),Ty::from_ast(&result)));names.insert((*name).to_owned());}
 if !program.imports.is_empty(){
  errors.push(err("UnlinkedImports",
   "module imports must be resolved with the project linker before HIR"));
 }
 for item in &program.items{
  let name=match item{Item::Function(f)=>&f.name,Item::Actor(a)=>&a.name};
  if !names.insert(name.clone()){errors.push(err("DuplicateItem",format!("duplicate item {name}")));}
  if let Item::Function(f)=item{
   // Constructors are contextual language forms. A user function
   // cannot shadow one and silently change the shape of a tagged sum.
   if matches!(f.name.as_str(),"Some"|"None"|"Ok"|"Err"){
    errors.push(err("ReservedConstructor",format!(
     "{} is a reserved tagged variant constructor",f.name
    )));
   }
   if is_vec_intrinsic(&f.name)||is_string_mutation(&f.name)||is_string_query(&f.name)||is_collection_intrinsic(&f.name)||
    matches!(f.name.as_str(),"len"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|"clone"|
    "print"|"print_i64"|"print_u64"|"print_bool"|"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC){
    errors.push(err("ReservedIntrinsic",format!("{} is a reserved intrinsic",f.name)));
   }
   functions.insert(f.name.clone(),(f.params.iter().map(|p|Ty::from_ast(&p.ty)).collect(),
    f.output.as_ref().map(Ty::from_ast).unwrap_or(Ty::Unit)));
  }
 }
 for item in &program.items{
  match item{
   Item::Function(f)=>{
    if !f.type_params.is_empty(){
     errors.push(err("GenericNotSpecialized",format!(
      "function {} must be specialized before HIR type checking",f.name
     )));
    }else{
     errors.extend(check_fn(f,&HashMap::new(),&functions,&types,CheckMode{in_actor:false,native_entry,managed_vm:owned_async_vm&&f.is_async,pool:pool.clone()},program.spans.get(&f.name)));
    }
   },
   Item::Actor(actor)=>errors.extend(check_actor(actor,&functions,&types,actor_vm,&pool,&program.spans)),
  }
 }
 errors
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn arrays_snapshot_slices_and_nested_field_index_assignments_are_typed(){
  let source=r#"
   struct Point{x:i64}
   struct Grid{rows:[[Point;2];2],flags:[bool]}
   edit(mutator:Grid):i64 ->
    mutator.rows[1][0].x += 4,
    mutator.flags[0]=false,
    return mutator.rows[1][0].x
   .
   count(values:[i64]):u64 -> return len(values).
   run():u64 ->
    values=[1,2,3],
    values[1]+=2,
    part=values[1..],
    part[0]=9,
    nested:[[i64;2];2]=[[1,2],[3,4]],
    nested[1][0]=7,
    empty:[i64;0]=[],
    sums:[Option<i64>;2]=[Some(1),None],
    return len(empty)+len(sums)+count(part)
   .
  "#;
  let errors=check(&parse(source).unwrap());
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn arrays_need_copy_elements_homogeneous_types_and_empty_context(){
  for (body,code) in [
   ("a=[]","ArrayContext"),
   ("a:[i64;2]=[1]","ArrayLengthMismatch"),
   ("a=[1,true]","TypeMismatch"),
   ("a:[i64;2]=[1,2],a.push(3)","FixedArrayMutation"),
   ("a:[String;1]=[\"x\"]","InvalidAggregateType"),
   ("a:[[i64;0];1]=[[]]","InvalidAggregateType"),
   ("a:[i64]=[1,2]","TypeMismatch"),
  ]{
   let source=format!("f() -> {body}.");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
  assert!(check(&parse("f(a:[[i64;2];17]) -> {}.").unwrap()).is_empty());
 }
 #[test]
 fn constant_indices_and_ranges_reject_bounds_types_and_invalid_utf8_boundaries(){
  for (body,code) in [
   ("a=[1,2],x=a[-1]","IndexOutOfBounds"),
   ("a=[1,2],x=a[2]","IndexOutOfBounds"),
   ("a=[1,2],x=a[true]","IndexType"),
   ("a=[1,2],x=a[0..3]","IndexOutOfBounds"),
   ("a=[1,2],x=a[2..1]","InvalidSliceRange"),
   ("a:[i64;0]=[],x=a[0]","IndexOutOfBounds"),
   ("a=[1,2],s=a[0..1],x=s[1]","IndexOutOfBounds"),
   ("s=\"你好\",x=s[0]","StringIndexUnsupported"),
   ("s=\"你好\",x=s[1..3]","StringBoundary"),
   ("s=\"你好\",x=str_slice(s,0,4)","StringBoundary"),
   ("x=str_slice(\"x\",-1,1)","IndexOutOfBounds"),
  ]{
   let source=format!("f() -> {body}.");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
  let valid=r#"f(index:u64) -> a=[1,2],x=a[index],text="你好",first=text[..3],tail=str_slice(text,3,6)."#;
  assert!(check(&parse(valid).unwrap()).is_empty());
 }
 #[test]
 fn strings_and_sequence_intrinsics_have_exact_argument_and_result_types(){
  let good=r#"
   text():String ->
    source="你好",
    length:u64=len(source)+str_len(source),
    equal:bool=str_eq(source,"你好") andalso (source=="你好") andalso (source!="other"),
    result:String=str_concat(source,str_slice(source,0,3)),
    print(result),
    return result
   .
  "#;
  assert!(check(&parse(good).unwrap()).is_empty());
  for body in ["len(1)","str_len(true)","str_eq(\"x\")",
   "str_eq(\"x\",1)","str_concat(\"x\",false)","str_slice(\"x\",true,1)",
   "str_slice(\"x\",0)","len(\"x\",\"y\")"]{
   assert!(!check(&parse(&format!("f() -> {body}.")).unwrap()).is_empty(),"{body}");
  }
  for name in ["len","str_len","str_eq","str_concat","str_slice","print","print_i64"]{
   let source=format!("{name}() -> {{}}.");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="ReservedIntrinsic"));
  }
 }
 #[test]
 fn heap_strings_accept_utf8_values_beyond_the_former_inline_limit(){
  let formerly_at_limit="你".repeat(80);
  assert!(check(&parse(&format!("f() -> s=\"{formerly_at_limit}\".")).unwrap()).is_empty());
  let formerly_over_limit="你".repeat(81);
  assert!(check(&parse(&format!("f() -> s=\"{formerly_over_limit}\".")).unwrap()).is_empty());
  let source=format!("f() -> s=\"{formerly_at_limit}\",extra=str_concat(s,\"x\").");
  assert!(check(&parse(&source).unwrap()).is_empty());
 }
 #[test]
 fn sequence_layouts_keep_snapshot_headers_and_element_storage_bounded(){
  let program=parse("struct Flags{values:[bool]} struct Data{values:[i64;32]}").unwrap();
  let (types,errors)=AggregateTypes::build(&program);
  assert!(errors.is_empty(),"{errors:?}");
  let ty=|source:&str|{
   let p=parse(&format!("f(value:{source}) -> {{}}.")).unwrap();
   let Item::Function(f)=&p.items[0] else{panic!()};f.params[0].ty.clone()
  };
  assert_eq!(types.value_layout(&ty("[i64]")).unwrap().size,8);
  assert_eq!(types.value_layout(&ty("[bool]")).unwrap().size,8);
  assert_eq!(types.copy_layout(&ty("[i64;0]")).unwrap().size,0);
  assert!(types.value_layout(&ty("[[i64;0]]")).is_none());
  assert!(types.copy_layout(&ty("[[i64];1]")).is_none());
  assert!(check(&parse("struct Snapshot{values:[i64]}").unwrap()).is_empty());
  assert!(check(&parse("struct Owned{values:[String;1]}").unwrap()).iter().any(|e|e.code=="NonCopySequenceElement"));
  assert!(check(&parse("struct Owned{values:[String]}").unwrap()).is_empty());
  assert!(check(&parse("struct Owned{values:Vec<String>}").unwrap()).is_empty());
 }
 #[test]
 fn sequence_profiles_reject_actor_async_and_direct_main_returns(){
  for source in [
   "async f(a:[i64;2]) -> {}.",
   "async f() -> a=[1,2].",
   "async f(s:String) -> n=str_len(s).",
   "actor A{state{} F(a:[bool]) -> {}.}",
   "actor A{state{a:[i64;1]=[1]}}",
   "main():[i64;1] -> return [1].",
   "main():[bool] -> a=[true],return a[..].",
   "main():String -> return \"text\".",
  ]{
   let errors=check(&parse(source).unwrap());
   assert!(errors.iter().any(|e|matches!(e.code,"AggregateBackendUnsupported"|"SequenceBackendUnsupported"|"MainAggregateReturn")),"{source}: {errors:?}");
  }
 }
 #[test]
 fn assignments_and_branches_invalidate_static_slice_length_facts(){
  let source=r#"
   f(flag:bool) ->
    a=[1,2,3],s=a[..1],s=a[..],x=s[2],
    text="x",text="long",part=text[0..4],
    t=a[..1],if flag -> begin t=a[..] end end, value=t[2]
   .
  "#;
  let errors=check(&parse(source).unwrap());
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn inline_structs_enums_and_nested_sums_keep_nominal_field_types(){
  let source=r#"
   struct Point { x:i64, active:bool }
   struct Packet { point:Point, count:Option<Result<u64,bool>> }
   enum Choice { Empty, Value(Packet), Failed(bool) }
   forward(value:Choice):Choice -> return value .
   run():u64 ->
    point=Point { active:true, x:4 },
    point.x += 1,
    packet=Packet { point:point, count:Some(Ok(9)) },
    packet.point.x = 7,
    selected=forward(Choice::Value(packet)),
    case selected of
     Choice::Empty -> begin return 0 end;
     Choice::Value(value) -> begin
      case value.count of
       Some(sum) -> begin case sum of Ok(n) -> begin return n end; Err(e) -> begin return 1 end end end;
       None -> begin return 2 end
      end
     end;
     Choice::Failed(reason) -> begin return 3 end
    end
   .
  "#;
  let errors=check(&parse(source).unwrap());
  assert!(errors.is_empty(),"{errors:?}");
  assert!(check(&parse("struct P{x:i64} f(state:P):i64 -> return state.x.").unwrap()).is_empty());
 }
 #[test]
 fn struct_initializers_access_and_assignment_reject_invalid_fields(){
  for (body,code) in [
   ("p=Point{x:1}","MissingField"),
   ("p=Point{x:1,enabled:true,other:2}","UnknownField"),
   ("p=Point{x:true,enabled:true}","TypeMismatch"),
   ("p=Point{x:1,enabled:true},p.missing=2","UnknownField"),
   ("p=Point{x:1,enabled:true},p.enabled=2","TypeMismatch"),
   ("Point{x:1,enabled:true}.x=2","InvalidAssignment"),
   ("p=Missing{x:1}","UnknownStruct"),
  ]{
   let source=format!("struct Point{{x:i64,enabled:bool}} f() -> {body}.");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
  // Exercise semantic duplicate checks even for a programmatically built AST.
  let mut program=parse("struct Point{x:i64} f() -> p=Point{x:1}.").unwrap();
  let Item::Function(f)=&mut program.items[0] else{panic!()};
  let Statement::Let{value:Expr::Record{fields,..},..}=&mut f.body[0] else{panic!()};
  fields.push(fields[0].clone());
  assert!(check(&program).iter().any(|e|e.code=="DuplicateField"));
 }
 #[test]
 fn declared_aggregate_names_are_nominal_and_unknown_types_are_rejected(){
  for source in [
   "struct A{x:i64} struct B{x:i64} f(value:A):B -> return value.",
   "f(value:Missing) -> {}.",
   "f():Missing -> return 1.",
   "f() -> value:Missing=1.",
   "struct A{x:i64} f(value:A<i64>) -> {}.",
  ]{
   let errors=check(&parse(source).unwrap());
   assert!(!errors.is_empty(),"invalid nominal type admitted: {source}");
  }
 }
 #[test]
 fn enum_constructor_and_match_validation_is_exhaustive(){
  for (body,code) in [
   ("c=Choice::Value","VariantArity"),
   ("c=Choice::Value()","VariantArity"),
   ("c=Choice::Empty(1)","VariantArity"),
   ("c=Choice::Value(true)","TypeMismatch"),
   ("c=Choice::Missing","UnknownVariant"),
   ("c=Choice::Missing(1)","UnknownVariant"),
   ("case c of Choice::Empty -> begin end end","NonExhaustiveMatch"),
   ("case c of Choice::Empty -> begin end; Choice::Value(n) -> begin end; Choice::Value(m) -> begin end end","UnreachablePattern"),
   ("case c of Other::Value(n) -> begin end; _ -> begin end end","PatternTypeMismatch"),
   ("case c of Choice::Value -> begin end; Choice::Empty -> begin end end","PatternTypeMismatch"),
   ("case c of Choice::Empty(n) -> begin end; Choice::Value(v) -> begin end end","PatternTypeMismatch"),
  ]{
   let source=format!("enum Choice{{Empty,Value(i64)}} enum Other{{Value(i64)}} f(c:Choice) -> {body}.");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
  let valid=parse("enum E{Empty,Value(i64)} f(e:E):i64 -> case e of E::Empty -> begin return 0 end; E::Value(n) -> begin return n end end.").unwrap();
  assert!(check(&valid).is_empty());
 }
 #[test]
 fn aggregate_declarations_accept_owned_and_reject_invalid_payloads(){
  for source in ["struct A{x:String}","enum A{Value(Result<i64,String>)}"]{
   assert!(check(&parse(source).unwrap()).is_empty(),"{source}");
  }
  for (source,code) in [
   ("struct A{x:void}","UnsupportedAggregateField"),
   ("struct A{x:Missing}","UnknownType"),
   ("struct A{x:A}","RecursiveAggregate"),
   ("struct A{x:B} enum B{Value(Option<A>)}","RecursiveAggregate"),
   ("struct A{x:i64<bool>}","TypeArity"),
  ]{
   let errors=check(&parse(source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
 }
 #[test]
 fn aggregate_layout_limits_include_transitive_fields_and_sum_wrappers(){
  let fields=|count:usize|(0..count).map(|i|format!("f{i}:i64")).collect::<Vec<_>>().join(",");
  let valid=parse(&format!("struct Fits{{{}}}",fields(32))).unwrap();
  let (types,errors)=AggregateTypes::build(&valid);
  assert!(errors.is_empty(),"{errors:?}");
  assert_eq!(types.layout("Fits").unwrap().size,256);
  let large=parse(&format!("struct Large{{{}}}",fields(128))).unwrap();
  let (large_types,errors)=AggregateTypes::build(&large);
  assert!(errors.is_empty(),"{errors:?}");
  assert_eq!(large_types.layout("Large").unwrap().size,1024);
  let count=celc_parser::value_limits::max_inline_bytes().unwrap()/8+1;
  let oversized=parse(&format!("struct Large{{a:[i64;{count}]}}")).unwrap();
  assert!(check(&oversized).iter().any(|e|e.code=="AggregateSize"));
  let wrapped=parse(&format!("struct Fits{{{}}} f(x:Option<Fits>) -> {{}}.",fields(32))).unwrap();
  // A built-in sum may add its tag to a 256-byte Copy payload.
  assert!(check(&wrapped).is_empty());
  let depth=celc_parser::value_limits::max_type_depth().unwrap();
  let mut source=String::from("struct N0{x:i64}");
  for i in 1..depth{source.push_str(&format!(" struct N{i}{{x:N{}}}",i-1));}
  assert!(check(&parse(&source).unwrap()).is_empty());
  source.push_str(&format!(" struct N{depth}{{x:N{}}}",depth-1));
  assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="AggregateDepth"));
 }
 #[test]
 fn aggregate_async_actor_equality_and_direct_main_returns_fail_explicitly(){
  for (body,code) in [
   ("async f(p:P) -> {}.","AggregateBackendUnsupported"),
   ("async f() -> p=P{x:1}.","AggregateBackendUnsupported"),
   ("actor A(p:P){state{}}","AggregateBackendUnsupported"),
   ("actor A{state{p:P=P{x:1}}}","AggregateBackendUnsupported"),
   ("actor A{state{} F(p:P) -> {}.}","AggregateBackendUnsupported"),
   ("actor A version 2{state{} code_change(1, old) -> p=P{x:1}, old.}","AggregateBackendUnsupported"),
   ("f(p:P,q:P):bool -> return p==q.","UnsupportedAggregateEquality"),
   ("f(p:P) -> borrowed=&p.","UnsupportedAggregateReference"),
   ("main():P -> return P{x:1}.","MainAggregateReturn"),
  ]{
   let source=format!("struct P{{x:i64}} {body}");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code==code),"{source}: {errors:?}");
  }
  assert!(check(&parse("struct P{x:i64} main():Option<P> -> return Some(P{x:1}).").unwrap()).is_empty());
 }
 #[test]
 fn native_entry_rejects_float_atom_and_char_but_managed_entry_can_return_them(){
  for (source,code) in [
   ("main(): f64 -> 42.5.","MainFloatReturn"),
   ("main() :f64 -> 42.5.","MainFloatReturn"),
   ("type Real = f32. main():Real -> 42.5.","MainFloatReturn"),
   ("main(): atom -> 'ready'.","MainAtomReturn"),
   ("main(): char -> c'x'.","MainCharReturn"),
  ]{
   let program=parse(source).unwrap();
   assert!(check_dynamic(&program).is_empty(),"{source}");
   let errors=check(&program);
   assert_eq!(errors.iter().map(|error|error.code).collect::<Vec<_>>(),[code],"{source}");
  }
  let program=parse("mina() :f64 -> 42.5. main(): Option<f64> -> Some(mina()).").unwrap();
  assert!(check(&program).is_empty());
 }
 #[test]
 fn nested_option_result_construction_and_pattern_binding_keep_types(){
  let source=r#"
   identity(x:Option<Result<u64,bool>>):Option<Result<u64,bool>> ->
    case x of
     Some(inner) -> begin
      case inner of
       Ok(number) -> begin return Some(Ok(number)) end;
       Err(reason) -> begin return Some(Err(reason)) end
      end
     end;
     None -> begin return None() end
    end
   .
   main():Option<Result<u64,bool>> ->
    original:Option<Result<u64,bool>>=Some(Ok(18446744073709551615)),
    return identity(original)
   .
  "#;
  let ast=parse(source).unwrap();
  assert!(check(&ast).is_empty(),"{:?}",check(&ast));
 }
 #[test]
 fn nested_sum_constructor_rejects_inner_payload_or_family_mismatch(){
  for source in [
   "main():Option<Result<u64,bool>> -> return Some(Ok(false)).",
   "main():Option<Result<u64,bool>> -> return Some(Some(7)).",
   "main():Result<Option<i64>,bool> -> return Err(7).",
   "main():Option<Result<u64,bool>> -> return Ok(7).",
  ]{
   let ast=parse(source).unwrap();
   assert!(!check(&ast).is_empty(),"{source}");
  }
 }
 #[test]
 fn full_width_u64_match_patterns_are_typed_and_deduplicated(){
  let ok=parse("main(x:u64):u64 -> case x of 18446744073709551615 -> begin return 1 end; _ -> begin return 0 end end.").unwrap();
  assert!(check(&ok).is_empty());
  let bad=parse("main(x:i64):i64 -> case x of 18446744073709551615 -> begin return 1 end; _ -> begin return 0 end end.").unwrap();
  assert!(!check(&bad).is_empty());
  let dupe=parse("main(x:u64):u64 -> case x of 18446744073709551615 -> begin return 1 end; 18446744073709551615 -> begin return 2 end; _ -> begin return 0 end end.").unwrap();
  assert!(!check(&dupe).is_empty());
 }
 #[test]
 fn full_width_u64_is_typed_unsigned_and_rejects_signed_returns(){
  let accepted=parse("main():u64 -> return 18446744073709551615.").unwrap();
  assert!(check(&accepted).is_empty());
  let rejected=parse("main():i64 -> return 18446744073709551615.").unwrap();
  assert!(!check(&rejected).is_empty());
 }

 #[test]
 fn allows_u64_arithmetic_with_unsigned_literal(){
  let ast=parse("actor Account { state { balance:u64 = 50 } Add(delta:u64):u64 -> state.balance += 1, state.balance += delta, return state.balance . }").unwrap();
  assert!(check(&ast).is_empty());
 }
 #[test]
 fn actor_versions_and_stable_ids_are_semantically_checked(){
  let valid=parse("actor A version 2 { state { n:u64=0, active:bool=true } Read():u64 -> return state.n . code_change(1, old) -> old. }").unwrap();
  assert!(check(&valid).is_empty());
  let mut duplicate=parse("actor A version 2 { state { n:u64=0, m:u64=0 } Read() -> {}. Write() -> {}. code_change(1, old) -> old. }").unwrap();
  let Item::Actor(actor)=&mut duplicate.items[0]else{panic!("expected Actor");};
  actor.state[1].id=actor.state[0].id;
  actor.handlers[1].message_id=actor.handlers[0].message_id;
  actor.upgrades[0].to=3;
  let diagnostics=check(&duplicate);
  assert!(diagnostics.iter().any(|d|d.code=="InvalidStateFieldId"));
  assert!(diagnostics.iter().any(|d|d.code=="InvalidHandlerId"));
  assert!(diagnostics.iter().any(|d|d.code=="InvalidUpgrade"));
 }
 #[test]
 fn typed_sum_assignment_uses_lhs_context_and_checks_compound_ops(){
  let valid=parse(r#"
   main():Option<i64> ->
    count:i64=0,
    maybe:Option<i64>=None(),
    if true -> begin count+=1,maybe=Some(count) end;
     _ -> begin count=2,maybe=None() end end,
    return maybe
   .
  "#).unwrap();
  assert!(check(&valid).is_empty());
  let invalid=parse(r#"
   main():Option<i64> ->
    maybe:Option<i64>=None(),
    maybe+=Some(3),
    return maybe
   .
  "#).unwrap();
  assert!(check(&invalid).iter().any(|d|
   d.code=="CompoundAssignmentType"));
 }
 #[test]
 fn direct_sum_constructor_match_infers_only_declared_return_family(){
  let valid=parse(r#"
   choose():Option<i64> ->
    case (Some(4)) of
     Some(value) -> begin return Some(value+1) end;
     None -> begin return None() end
    end
   .
   fail():Result<i64,bool> ->
    case Err(false) of
     Ok(value) -> begin return Ok(value) end;
     Err(reason) -> begin return Err(reason) end
    end
   .
  "#).unwrap();
  assert!(check(&valid).is_empty());
  let ambiguous=parse(r#"
   main():i64 ->
    case Some(7) of
     Some(value) -> begin return value end;
     None -> begin return 0 end
    end
   .
  "#).unwrap();
  assert!(check(&ambiguous).iter().any(|d|d.code=="VariantContext"));
  let wrong=parse(r#"
   f():Result<i64,bool> ->
    case Some(5) of
     Ok(value) -> begin return Ok(value) end;
     Err(value) -> begin return Err(value) end
    end
   .
  "#).unwrap();
  assert!(check(&wrong).iter().any(|d|d.code=="VariantContext"));
 }
 #[test]
 fn match_exhaustiveness_type_and_unreachable_diagnostics(){
  let good=parse("choose(v:bool):i64 -> case v of true -> begin return 1 end; false -> begin return 2 end end .").unwrap();
  assert!(check(&good).is_empty());
  let incomplete=parse("choose(v:i64) -> case v of 1 -> begin return end end .").unwrap();
  assert!(check(&incomplete).iter().any(|d|d.code=="NonExhaustiveMatch"));
  let duplicate=parse("choose(v:bool) -> case v of true -> begin return end; true -> begin return end; _ -> begin return end end .").unwrap();
  assert!(check(&duplicate).iter().any(|d|d.code=="UnreachablePattern"));
  let mismatch=parse("choose(v:u64) -> case v of -1 -> begin return end; _ -> begin return end end .").unwrap();
  assert!(check(&mismatch).iter().any(|d|d.code=="PatternTypeMismatch"));
 }
 #[test]
 fn option_result_constructors_and_try_have_distinct_hir_types(){
  let valid=celc_parser::parse(
   "maybe(flag:bool):Option<i64> -> if flag -> begin return Some(7) end; _ -> begin return None() end end .     calc(flag:bool):Result<i64,bool> -> return Ok(9).     use_maybe():Option<i64> -> n:i64=maybe(true)?,return Some(n).     use_result():Result<i64,bool> -> n:i64=calc(true)?,return Ok(n)."
  ).unwrap();
  let errors=check(&valid);
  assert!(errors.is_empty(),"unexpected sum diagnostics: {errors:?}");
 }
 #[test]
 fn asynchronous_actor_sum_effects_fail_explicitly_before_native_lowering(){
  for source in [
   "async task():Result<i64,bool> -> return Ok(4).",
   "actor A { state {} Get():Option<i64> -> return None(). }",
   "actor A { state {} async Get():Result<i64,bool> -> return Ok(3). }",
  ]{
   let ast=parse(source).unwrap();
   assert!(check(&ast).iter().any(|d|d.code=="SumBackendUnsupported"),
    "unsupported async/actor tagged ABI was admitted: {source}");
  }
 }
 #[test]
 fn sum_constructors_are_not_shadowable_functions(){
  let ast=parse(
   "Some(n:i64):i64 -> return n. main():i64 -> return Some(7)."
  ).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="ReservedConstructor"));
 }
 #[test]
 fn sum_constructor_arguments_use_known_function_parameter_types(){
  let ast=parse(
   "forward(value:Option<i64>):Option<i64> -> return value. main():Option<i64> -> return forward(Some(7))."
  ).unwrap();
  let diagnostics=check(&ast);
  assert!(diagnostics.is_empty(),
   "tagged actual should inherit formal type: {diagnostics:?}");
  let bad=parse(
   "forward(value:Result<i64,bool>):Result<i64,bool> -> return value. main():Result<i64,bool> -> return forward(Some(7))."
  ).unwrap();
  assert!(!check(&bad).is_empty(),
   "wrong tagged constructor family must be rejected");
 }
 #[test]
 fn nested_variant_propagation_infers_enclosing_sum_family(){
  let ast=parse(
   "value():Option<i64> -> x:i64=Some(9)?,return Some(x).     error():Result<i64,bool> -> x:i64=Ok(7)?,return Ok(x)."
  ).unwrap();
  let d=check(&ast);
  assert!(d.is_empty(),"variant propagation: {d:?}");
 }
 #[test]
 fn contextual_constructors_work_inside_groups_and_nested_sum_values(){
  let ast=celc_parser::parse(
   "outer():Option<Result<i64,bool>> -> return (Some(Ok(7))).     no_value():Option<i64> -> return (None()).     error():Result<i64,bool> -> return (Err(true))."
  ).unwrap();
  let errors=check(&ast);
  assert!(errors.is_empty(),"nested tagged types: {errors:?}");
 }
 #[test]
 fn try_catch_after_isolates_scopes_and_types_diverging_exceptions(){
  let ok_prog=parse(r#"
   recover(x: i64): i64 ->
    outer = 10,
    res = try
     inner = 100 / x,
     inner + outer
    of
     0 -> throw('zero_val');
     v -> v
    catch
     _ -> -1
    after
     cleanup_local = outer + 1
    end,
    res + outer.
  "#).expect("parse ok_prog");
  let diags=check_dynamic(&ok_prog);
  assert!(diags.is_empty(),"expected clean HIR check, got {diags:?}");

  let leak_prog=parse("f(): i64 -> (try inner = 1, inner catch _ -> inner end).").expect("parse leak");
  let leak_diags=check_dynamic(&leak_prog);
  assert!(leak_diags.iter().any(|d|d.code=="UnknownName"),"inner must not leak to catch: {leak_diags:?}");

  let bad_cls=parse("f(): i64 -> raise('bogus', 'reason').").expect("parse bad_cls");
  let cls_diags=check_dynamic(&bad_cls);
  assert!(cls_diags.iter().any(|d|d.code=="InvalidExceptionClass"),"expected InvalidExceptionClass: {cls_diags:?}");
 }
 #[test]
 fn try_rejects_mismatched_error_types_and_unwrapped_scalar(){
  let cases=[
   ("a():Result<i64,bool> -> return Ok(1). b():Result<i64,i64> -> n:i64=a()?,return Ok(n).",
     "TryErrorType"),
   ("a():i64 -> return 1. b():Result<i64,bool> -> return Ok(a()?).",
     "TryOperand"),
   ("a():Result<i64,bool> -> return Ok(1). b():i64 -> return a()?.",
     "TryReturn"),
   ("a():Option<i64> -> return Some(true).",
     "TypeMismatch"),
   ("a():Result<i64,bool> -> return None().",
     "VariantContext"),
   ("a():Option -> return None().",
     "TypeArity"),
  ];
  for (source,expected) in cases{
   let ast=celc_parser::parse(source).unwrap();
   let diagnostics=check(&ast);
   assert!(diagnostics.iter().any(|d|d.code==expected),
    "{expected} missing in {diagnostics:?}");
  }
 }
 #[test]
 fn hir_rejects_unlinked_imports(){
  let ast=parse(
   "module app.main. import app.math. main():i64 -> return 1."
  ).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="UnlinkedImports"));
 }
 #[test]
 fn hir_rejects_unspecialized_generic_templates(){
  let raw=parse("id<T>(x:T):T -> return x. main():i64 -> return id(5).")
   .unwrap();
  assert!(check(&raw).iter().any(|d|d.code=="GenericNotSpecialized"));
 }
 #[test]
 fn nonunit_return_is_required_on_every_control_flow_path(){
  let accepted=[
   "f(b:bool):i64 -> if b  -> begin  return 1  end;   _ -> begin  return 2  end end  .",
   "f(b:bool):i64 -> case b of true -> begin return 1 end; false -> begin return 2 end end .",
   "f(v:i64):i64 -> case v of 1 -> begin return 1 end; _ -> begin return 2 end end .",
  ];
  for source in accepted{
   let program=parse(source).unwrap();
   assert!(check(&program).iter().all(|e|e.code!="MissingReturn"),
    "all-path return was rejected: {source}");
  }
  let rejected=[
   "f(b:bool):i64 -> if b  -> begin  return 1  end end  .",
   "f(v:i64):i64 -> case v of 1 -> begin return 1 end; _ -> begin x=2 end end .",
   "f(b:bool):i64 -> while b { return 1 } .",
   "f():i64 -> n:i64=3 .",
  ];
  for source in rejected{
   let program=parse(source).unwrap();
   assert!(check(&program).iter().any(|e|e.code=="MissingReturn"),
    "missing return was accepted: {source}");
  }
 }
 #[test]
 fn hir_validates_sum_match_exhaustiveness_and_binding_scope(){
  let source="f(input:Result<i64,bool>):Result<i64,bool> -> case input of Ok(n) -> begin return Ok(n+1) end; Err(e) -> begin return Err(e) end end.";
  let diagnostics=check(&parse(source).unwrap());
  assert!(diagnostics.is_empty(),"valid variant match: {diagnostics:?}");
  let bad=[
   ("f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end end.","NonExhaustiveMatch"),
   ("f(x:Option<i64>):Option<i64> -> case x of Err(n) -> begin return None() end; _ -> begin return None() end end.","PatternTypeMismatch"),
   ("f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end; None() -> begin return None() end end, return Some(n).","UnknownVariable"),
  ];
  for (src,_expected) in bad{
   assert!(!check(&parse(src).unwrap()).is_empty(),"bad pattern accepted: {src}");
  }
 }
 #[test]
 fn variant_payload_wildcard_is_not_an_accessible_binding(){
  let source=
   "f(v:Result<i64,bool>):Result<i64,bool> -> case v of Ok(_) -> begin return Ok(1) end; Err(_) -> begin return Err(false) end end.";
  assert!(check(&parse(source).unwrap()).is_empty());
  let wrong=
   "f(v:Option<i64>):Option<i64> -> case v of Some(_) -> begin return Some(_) end; None -> begin return None() end end.";
  assert!(!check(&parse(wrong).unwrap()).is_empty());
 }
 #[test]
 fn match_rejects_redundant_boolean_and_sum_wildcards(){
  for source in [
   "f(x:bool):i64 -> case x of true -> begin return 1 end; false -> begin return 2 end; _ -> begin return 3 end end.",
   "f(x:Option<i64>):i64 -> case x of Some(n) -> begin return n end; None() -> begin return 0 end; _ -> begin return 9 end end.",
   "f(x:Result<i64,bool>):i64 -> case x of Err(e) -> begin return 0 end; Ok(n) -> begin return n end; _ -> begin return 9 end end.",
  ]{
   let d=check(&parse(source).unwrap());
   assert!(d.iter().any(|d|d.code=="UnreachablePattern"),"{d:?}");
  }
 }
 #[test]
 fn invalid_variant_arm_does_not_inherit_previous_binding(){
  let src="f(x:Option<i64>):i64 -> case x of Some(n) -> begin return n end; Err(e) -> begin return n end; _ -> begin return 0 end end.";
  let d=check(&parse(src).unwrap());
  assert!(!d.is_empty(),"invalid branch unexpectedly passed HIR");
 }
 #[test]
 fn break_continue_require_enclosing_loop_scope(){
  for source in [
   "main():i64 -> break,return 0.",
   "main():i64 -> continue,return 0.",
   "main():i64 -> if true -> begin break end end, return 0."
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|diagnostic|
    diagnostic.code=="LoopControlOutsideLoop"),"{diagnostics:?}");
  }
  let valid=parse(r#"
   main():i64 ->
    x:i64=0,
    while x<5{
     if x==1 -> begin continue end end,
     while x<3{break},
     break
    },
    return 1
   .
  "#).unwrap();
  assert!(!check(&valid).iter().any(|diagnostic|
   diagnostic.code=="LoopControlOutsideLoop"));
 }
 #[test]
 fn print_accepts_one_string_literal_or_typed_value(){
  let ast=parse(r#"
   emit(value:String) -> print(value).
   text():String -> return "returned".
   main() -> print("literal"),emit("forwarded"),print(text()).
  "#).unwrap();
  let diagnostics=check(&ast);
  assert!(diagnostics.is_empty(),"valid print calls: {diagnostics:?}");
 }
 #[test]
 fn print_rejects_missing_or_extra_arguments(){
  for source in [
   "main() -> print().",
   "main() -> print(\"first\",\"second\").",
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="ArgumentCount"),
    "invalid print arity accepted: {source}: {diagnostics:?}");
  }
 }
 #[test]
 fn print_rejects_non_string_literals_and_parameters(){
  for source in [
   "main() -> print(1).",
   "main() -> print(true).",
   "emit(value:u64) -> print(value).",
   "emit(value:Option<i64>) -> print(value).",
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="TypeMismatch"),
    "invalid print type accepted: {source}: {diagnostics:?}");
  }
 }
 #[test]
 fn invalid_print_arity_still_checks_every_argument(){
  let diagnostics=check(&parse(
   "main() -> print(\"first\",missing)."
  ).unwrap());
  assert!(diagnostics.iter().any(|d|d.code=="ArgumentCount"),
   "missing print arity diagnostic: {diagnostics:?}");
  assert!(diagnostics.iter().any(|d|d.code=="UnknownName"),
   "extra print argument was not resolved: {diagnostics:?}");
 }
 #[test]
 fn async_shell_inference_keeps_parameters_and_root_await_bindings() {
  let ast=parse("async advance(value:i64):i64 -> return value+1. async entry(saved:i64) -> next=await advance(saved), {hidden:i64=9}, next.").unwrap();
  assert!(infer_shell(&ast,"entry").is_err());
  let (result,bindings)=infer_async_shell(&ast,"entry").unwrap();
  assert_eq!(result.unwrap().name,"i64");
  assert_eq!(bindings.iter().map(|binding|binding.name.as_str()).collect::<Vec<_>>(),vec!["saved","next"]);
  assert!(bindings.iter().all(|binding|binding.ty.name=="i64"));
 }
 #[test]
 fn async_shell_inference_handles_unit_await_and_rejects_generic_entry() {
  let ast=parse("async pause() -> {}. async entry(saved:String) -> await pause().").unwrap();
  let (result,bindings)=infer_async_shell(&ast,"entry").unwrap();
  assert!(result.is_none());
  assert_eq!(bindings.len(),1);
  assert_eq!(bindings[0].name,"saved");
  assert_eq!(bindings[0].ty.name,"String");
  let generic=parse("async entry<T>(saved:T) -> saved.").unwrap();
  assert!(infer_async_shell(&generic,"entry").is_err());
 }
 #[test]
 fn async_local_inference_preserves_types_scopes_and_original_source() {
  let ast=parse(r#"
   struct Message { text:String }
   async get():Result<Message,String> -> return Err("unavailable").
   async entry(value:u64):Result<Message,String> ->
    count=value+1,
    explicit:Option<u64>=Some(count),
    {hidden=true},
    answer=await get(),
    return answer
   .
  "#).unwrap();
  let inferred=infer_async_locals(&ast,"entry").unwrap();
  let Statement::Let{ty:Some(count),..}=&inferred.body[0] else{panic!()};
  assert_eq!(count.name,"u64");
  let Statement::Let{ty:Some(answer),..}=&inferred.body[3] else{panic!()};
  assert_eq!(answer.name,"Result");
  assert_eq!(answer.arguments[0].name,"Message");
  let Statement::Block(nested)=&inferred.body[2] else{panic!()};
  assert!(matches!(&nested[0],Statement::Let{ty:None,..}));
  let Item::Function(original)=&ast.items[1] else{panic!()};
  assert!(matches!(&original.body[0],Statement::Let{ty:None,..}));
  let mut annotated=ast.clone();
  annotated.items[1]=Item::Function(inferred.clone());
  assert_eq!(infer_async_locals(&annotated,"entry").unwrap(),inferred);
 }
 #[test]
 fn structured_async_inference_keeps_sibling_scopes_independent(){
  let ast=parse(r#"async entry(flag:bool):i64 ->
   answer=0,
   if flag -> begin local=1,answer=local end; _ -> begin local="text",print(local) end end,
   for item in [1,2]{nested=item+1,answer+=nested},
   return answer
  ."#).unwrap();
  let inferred=infer_async_body(&ast,"entry").unwrap();
  let Statement::If{then_body,else_body,..}=&inferred.body[1] else{panic!()};
  let Statement::Let{ty:Some(yes),..}=&then_body[0] else{panic!()};
  let Statement::Let{ty:Some(no),..}=&else_body[0] else{panic!()};
  assert_eq!(yes.name,"i64");assert_eq!(no.name,"String");
  let Statement::For{body,..}=&inferred.body[2] else{panic!()};
  assert!(matches!(&body[0],Statement::Let{ty:Some(ty),..} if ty.name=="i64"));
 }
 #[test]
 fn async_local_inference_keeps_prefix_return_and_scope_errors() {
  for source in [
   "async entry():i64 -> broken=missing,return 1.",
   "async entry():i64 -> broken:bool=1,return 1.",
   "async entry(value:i64):i64 -> value:bool=false,return value.",
   "async entry():i64 -> if true -> begin return false end end, return 1.",
   "async entry():i64 -> {hidden=1},return hidden.",
   "async entry():i64 -> contextual=None(),return 1.",
   "async entry():i64 -> value=1.",
   "entry():i64 -> 1.",
   "async entry<T>(value:T):T -> value.",
  ]{
   assert!(infer_async_locals(&parse(source).unwrap(),"entry").is_err(),"{source}");
  }
 }
 #[test]
 fn rejects_type_error(){
  let ast=parse("main(): i64 -> n: bool = 5, return 3 .").unwrap();
  assert!(check(&ast).iter().any(|e|e.code=="TypeMismatch"));
 }
}

#[cfg(test)]
mod large_dynamic_element_tests {
 use super::*;
 use celc_parser::parse;
 #[test]
 fn vec_and_map_accept_values_beyond_256_bytes(){
  let source="struct Large{data:[i64;64]} struct Containers{items:Vec<Large>,table:Map<u64,Large>} use_large(items:Vec<Large>,table:Map<u64,Large>) -> {}.";
  let errors=check(&parse(source).unwrap());
  assert!(errors.is_empty(),"{errors:?}");
 }

 #[test]
 fn type_diagnostics_include_line_column_and_surface_type_names(){
  let source="main(): i64 ->\n    x: i64 = true,\n    return x\n.\n";
  let ast=parse(source).unwrap();
  let errors=check(&ast);
  assert!(!errors.is_empty());
  let diag=&errors[0];
  let loc=diag.location.expect("HIR diagnostic should carry line and column");
  assert_eq!(loc.line,2);
  assert!(loc.column>=1,"expected 1-based column, got {}",loc.column);
  assert!(diag.message.contains("`i64`")&&diag.message.contains("`bool`"),
   "expected readable surface types in message, got: {}",diag.message);
  assert!(!diag.message.contains("I64")&&!diag.message.contains("Bool"),
   "message should not leak raw Rust Debug type names: {}",diag.message);
 }
}
