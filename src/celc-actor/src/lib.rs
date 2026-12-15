//! Bootstrap native Actor compiler: converts a deliberately restricted
//! synchronous .cer Actor into a real Rust cdylib implementing cel_guest_v1.
//! This backend is NOT the long-term direct LLVM Actor backend. Reject unsupported
//! syntax instead of emitting code with silently different semantics.
use std::collections::{BTreeMap,HashMap,HashSet};
use std::fmt::Write;
use std::path::Path;
use sha2::{Digest,Sha256};
use cel_schema::{encode,Field,Kind,Schema,Value};
use cel_wire::{MessageCatalog,MessageDescriptor};
use celc_parser::{Actor,Expr,Function,Item,Program,Statement,Type};
pub mod nested_contract;
pub mod nested_plan;
pub mod owned_actor;
pub mod async_actor;
pub mod local_actor;
pub mod select;

#[derive(Debug,Clone,PartialEq,Eq)]
pub struct CodegenError(pub String);
type Result<T>=std::result::Result<T,CodegenError>;
fn reject<T>(msg:impl Into<String>)->Result<T>{Err(CodegenError(msg.into()))}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Scalar{I64,U64,Bool}
impl Scalar{
 fn of(ty:&Type)->Result<Self>{
  if !ty.arguments.is_empty(){return reject("generic type unavailable in native Actor subset");}
  match ty.name.as_str(){
   "i64"=>Ok(Self::I64),"u64"=>Ok(Self::U64),"bool"=>Ok(Self::Bool),
   _=>reject(format!("unsupported Actor state/parameter type: {}",ty.name)),
  }
 }
 fn rust(self)->&'static str{
  match self{Self::I64=>"i64",Self::U64=>"u64",Self::Bool=>"bool"}
 }
 fn kind(self)->Kind{
  match self{Self::I64=>Kind::I64,Self::U64=>Kind::U64,Self::Bool=>Kind::Bool}
 }
 fn variant(self)->&'static str{
  match self{Self::I64=>"I64",Self::U64=>"U64",Self::Bool=>"Bool"}
 }
}
fn ident(name:&str)->Result<String>{
 if name.is_empty()||!name.is_ascii()||
  !name.as_bytes()[0].is_ascii_alphabetic()&&name.as_bytes()[0]!=b'_'||
  !name.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_'){
  return reject(format!("native Actor subset requires ASCII identifier: {name}"));
 }
 Ok(name.into())
}
fn literal(expr:&Expr,kind:Scalar)->Result<(String,Value)>{
 match (kind,expr){
  (Scalar::I64,Expr::Integer(n))=>Ok((format!("{n}i64"),Value::I64(*n))),
  (Scalar::U64,Expr::Integer(n)) if *n>=0=>
   Ok((format!("{n}u64"),Value::U64(*n as u64))),
  (Scalar::U64,Expr::UnsignedInteger(n))=>
   Ok((format!("{n}u64"),Value::U64(*n))),
  (Scalar::Bool,Expr::Boolean(n))=>Ok((n.to_string(),Value::Bool(*n))),
  (Scalar::I64,Expr::Unary{operator,operand}) if operator=="-"=>{
   if let Expr::Integer(n)=operand.as_ref(){
    let v=n.checked_neg().ok_or_else(||CodegenError("signed literal overflow".into()))?;
    Ok((format!("{v}i64"),Value::I64(v)))
   }else{reject("state default must be a scalar literal")}
  }
  _=>reject("state default must be a scalar literal of matching type"),
 }
}
struct FieldSpec{
 name:String,id:u32,ty:Scalar,default:String,
}
struct Generator<'a>{
 fields:&'a [FieldSpec],
 locals:HashMap<String,Scalar>,
 result:Option<Scalar>,
 loop_depth:usize,
}
impl<'a> Generator<'a>{
 fn new(fields:&'a [FieldSpec],f:&Function)->Result<Self>{
  let result=f.output.as_ref().map(Scalar::of).transpose()?;
  Ok(Self{fields,locals:HashMap::new(),result,loop_depth:0})
 }
 fn field(&self,name:&str)->Result<&FieldSpec>{
  self.fields.iter().find(|f|f.name==name)
   .ok_or_else(||CodegenError(format!("unknown state field: {name}")))
 }
 fn place(&self,expr:&Expr)->Result<(String,Scalar)>{
  match expr{
   Expr::Variable(name)=>{
    let ty=*self.locals.get(name).ok_or_else(||CodegenError(format!("unknown local: {name}")))?;
    Ok((format!("loc_{name}"),ty))
   }
   Expr::Field{base,name} if matches!(base.as_ref(),Expr::Variable(s) if s=="state")=>{
    let field=self.field(name)?;
    Ok((format!("field_{name}"),field.ty))
   }
   _=>reject("only local variables and state.field are assignable"),
  }
 }
 fn expression_as(&self,expr:&Expr,expected:Scalar)->Result<String>{
  if let Expr::Group(inner)=expr{return Ok(format!("({})",self.expression_as(inner,expected)?));}
  if let Expr::Unary{operator,operand}=expr{
   if operator=="bnot"{
    if !matches!(expected,Scalar::I64|Scalar::U64){return reject("bnot requires an integer operand");}
    return Ok(format!("(!({}))",self.expression_as(operand,expected)?));
   }
  }
  if let Expr::Binary{operator,left,right}=expr{
   if let Some(bits)=celc_parser::bitwise::Bitwise::from_operator(operator){
    if !matches!(expected,Scalar::I64|Scalar::U64){return reject("bitwise operands must be integers");}
    let a=self.expression_as(left,expected)?;
    let b=self.expression_as(right,expected)?;
    return Ok(Self::bitwise_expression(bits,&a,&b));
   }
  }
  let (output,actual)=self.expression(expr)?;
  if actual==expected{return Ok(output);}
  if expected==Scalar::U64{
   if let Expr::Integer(n)=expr{
    if *n>=0{return Ok(format!("{n}u64"));}
   }
  }
  reject("expected matching scalar type or a non-negative u64 literal")
 }
 fn bitwise_expression(operator:celc_parser::bitwise::Bitwise,a:&str,b:&str)->String{
  use celc_parser::bitwise::Bitwise;
  let symbol=match operator{
   Bitwise::And=>"&",Bitwise::Or=>"|",Bitwise::Xor=>"^",
   Bitwise::Left|Bitwise::Right=>{
    let method=if operator==Bitwise::Left{"checked_shl"}else{"checked_shr"};
    return format!("({a}).{method}(u32::try_from({b}).map_err(|_| GuestStatus::Failed as i32)?).ok_or(GuestStatus::Failed as i32)?");
   }
  };
  format!("(({a}) {symbol} ({b}))")
 }
 fn expression(&self,expr:&Expr)->Result<(String,Scalar)>{
  match expr{
   Expr::Case{..}=>reject("case expressions require managed Actor code generation"),
   Expr::Atom(_)|Expr::Char(_)|Expr::WideInteger(_)|Expr::Float(_)=>reject("atom and floating-point values require managed Actor code generation"),
   Expr::Typed{..}=>reject("nominal specialization must precede Actor code generation"),
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    reject("Map/Binary/comprehensions require ordinary synchronous functions"),
   Expr::Integer(n)=>Ok((format!("{n}i64"),Scalar::I64)),
   Expr::UnsignedInteger(n)=>Ok((format!("{n}u64"),Scalar::U64)),
   Expr::Boolean(n)=>Ok((n.to_string(),Scalar::Bool)),
   Expr::Variable(_)|Expr::Field{..}=>self.place(expr),
   Expr::Group(inner)=>{
    let (value,kind)=self.expression(inner)?;
    Ok((format!("({value})"),kind))
   }
   Expr::Unary{operator,operand}=>{
    let (value,kind)=self.expression(operand)?;
    match operator.as_str(){
     "-" if matches!(kind,Scalar::I64)=>{
      Ok((format!("({value}).checked_neg().ok_or(GuestStatus::Failed as i32)?"),kind))
     }
     "!" if kind==Scalar::Bool=>Ok((format!("(!({value}))"),kind)),
     "bnot" if matches!(kind,Scalar::I64|Scalar::U64)=>Ok((format!("(!({value}))"),kind)),
     _=>reject("unsupported unary expression in Actor handler"),
    }
   }
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     return reject("assignment is a statement, not a value expression");
    }
    let (mut a,at)=self.expression(left)?;
    let (mut b,bt)=self.expression(right)?;
    let scalar=if at==bt{at}
    else if at==Scalar::U64 {
     b=self.expression_as(right,Scalar::U64)?;Scalar::U64
    }else if bt==Scalar::U64 {
     a=self.expression_as(left,Scalar::U64)?;Scalar::U64
    }else{
     return reject(format!("incompatible binary operands: {at:?}, {bt:?}"));
    };
    match operator.as_str(){
     "band"|"bor"|"bxor"|"bsl"|"bsr" if matches!(scalar,Scalar::I64|Scalar::U64)=>
      Ok((Self::bitwise_expression(celc_parser::bitwise::Bitwise::from_operator(operator).unwrap(),&a,&b),scalar)),
     "+"|"-"|"*"|"/"|"%" if matches!(scalar,Scalar::I64|Scalar::U64)=>{
      let method=match operator.as_str(){
       "+"=>"checked_add","-"=>"checked_sub","*"=>"checked_mul",
       "/"=>"checked_div",_=>"checked_rem",
      };
      Ok((format!("({a}).{method}({b}).ok_or(GuestStatus::Failed as i32)?"),scalar))
     }
     "=="|"!="=>Ok((format!("(({a}) {operator} ({b}))"),Scalar::Bool)),
     "<"|"<="|">"|">=" if matches!(scalar,Scalar::I64|Scalar::U64)=>
      Ok((format!("(({a}) {operator} ({b}))"),Scalar::Bool)),
     "&&"|"||" if scalar==Scalar::Bool=>
      Ok((format!("(({a}) {operator} ({b}))"),Scalar::Bool)),
     _=>reject("unsupported binary operation"),
    }
   }
   Expr::String(_)|Expr::Call{..}=>reject("string and calls not yet supported by native Actor compiler"),
   Expr::Record{fields,..}=>{
    for (_,value) in fields{self.expression(value)?;}
    reject("native Actor compiler does not support struct/enum values")
   }
   Expr::Array(values)=>{
    for value in values{self.expression(value)?;}
    reject("native Actor compiler does not support array/slice values")
   }
   Expr::Index{base,index}=>{
    self.expression(base)?;self.expression(index)?;
    reject("native Actor compiler does not support array/string indexing")
   }
   Expr::Slice{base,start,end}=>{
    self.expression(base)?;
    for bound in start.iter().chain(end){self.expression(bound)?;}
    reject("native Actor compiler does not support array/string slicing")
   }
  }
 }
 fn assignment(&self,operator:&str,left:&Expr,right:&Expr)->Result<String>{
  let (target,expected)=self.place(left)?;
  let rhs=self.expression_as(right,expected)?;
  self.assign_value(operator,&target,&rhs)
 }
 fn assign_value(&self,operator:&str,target:&str,rhs:&str)->Result<String>{
  let code=match operator{
   "="=>format!("{target} = {rhs};"),
   "+="|"-="|"*="|"/="|"%="=>{
    let method=match operator{
     "+="=>"checked_add","-="=>"checked_sub",
     "*="=>"checked_mul","/="=>"checked_div",_=>"checked_rem",
    };
    format!("{target} = ({target}).{method}({rhs}).ok_or(GuestStatus::Failed as i32)?;")
   }
   _=>return reject("unsupported assignment"),
  };
  Ok(code)
 }
 fn block(&mut self,stmts:&[Statement],out:&mut String,depth:usize)->Result<()>{
  let _ = depth;
  let previous=self.locals.clone();
  for stmt in stmts{
   match stmt{
    Statement::Let{name,ty,value}=>{
     ident(name)?;
     if self.locals.contains_key(name){return reject("shadowing local variables is not supported");}
     let (mut expr,inferred)=self.expression(value)?;
     let chosen=ty.as_ref().map(Scalar::of).transpose()?.unwrap_or(inferred);
     if chosen!=inferred {
      if chosen==Scalar::U64 {
       if let Expr::Integer(n)=value{
        if *n>=0{expr=format!("{n}u64");}
        else{return reject("negative value cannot initialize u64");}
       }else{return reject("let type mismatch");}
      }else{return reject("let type mismatch");}
     }
     writeln!(out,"let mut loc_{name}: {} = {expr};",chosen.rust()).unwrap();
     self.locals.insert(name.clone(),chosen);
    }
    Statement::Return(value)=>{
     match (value,self.result){
      (Some(value),Some(expected))=>{
       let expr=self.expression_as(value,expected)?;
       writeln!(out,"return Ok(Value::{}({expr}));",expected.variant()).unwrap();
      }
      (None,None)=>out.push_str("return Ok(Value::Null);\n"),
      _=>return reject("return value mismatch"),
     }
    }
    Statement::Expr(Expr::Binary{operator,left,right})
      if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
      out.push_str(&self.assignment(operator,left,right)?);
      out.push('\n');
     }
    Statement::Expr(expr)=>{
     let (generated,_)=self.expression(expr)?;
     writeln!(out,"let _ = {generated};").unwrap();
    }
    Statement::Block(body)=>{
     out.push_str("{\n");self.block(body,out,depth+1)?;out.push_str("}\n");
    }
    Statement::If{condition,then_body,else_body}=>{
     let (expr,kind)=self.expression(condition)?;
     if kind!=Scalar::Bool{return reject("if condition must be bool");}
     writeln!(out,"if {expr} {{").unwrap();
     self.block(then_body,out,depth+1)?;
     out.push_str("} else {\n");
     self.block(else_body,out,depth+1)?;
     out.push_str("}\n");
    }
    Statement::While{condition,body}=>{
     let (expr,kind)=self.expression(condition)?;
     if kind!=Scalar::Bool{return reject("while condition must be bool");}
     out.push_str("loop {\n");
     out.push_str("steps = steps.checked_add(1).ok_or(GuestStatus::Failed as i32)?;\n");
     out.push_str("if steps > 1_000_000 { return Err(GuestStatus::Failed as i32); }\n");
     writeln!(out,"if !({expr}) {{ break; }}").unwrap();
     self.loop_depth+=1;
     let result=self.block(body,out,depth+1);
     self.loop_depth-=1;
     result?;
     out.push_str("}\n");
    }
    Statement::For{..}=>return reject("for traversal is not supported by the native Actor profile"),
    Statement::Break|Statement::Continue=>{
     if self.loop_depth==0{return reject("break/continue outside loop");}
     out.push_str(if matches!(stmt,Statement::Break){
      "break;\n"
     }else{"continue;\n"});
    }
    Statement::Match{..}=>return reject(
     "match is unsupported in the bootstrap Actor backend; use the LLVM Actor backend"
    ),
   }
  }
  self.locals=previous;
  Ok(())
 }
}
pub struct GeneratedActor{
 pub source:String,
 pub cargo_toml:String,
 pub initial_state:Vec<u8>,
 pub message_catalog:Vec<u8>,
 pub schema:Schema,
 pub schema_description:String,
}
pub fn generate(
 program:&Program,actor_name:&str,version:u32,workspace_root:&Path
)->Result<GeneratedActor>{
 if version==0{return reject("state schema version must be > 0");}
 let actor=program.items.iter().find_map(|item|match item{
  Item::Actor(a) if a.name==actor_name=>Some(a),_=>None,
 }).ok_or_else(||CodegenError(format!("Actor not found: {actor_name}")))?;
 generate_actor(program,actor,version,workspace_root,false)
}
pub(crate) fn generate_llvm_base(
 program:&Program,actor_name:&str,version:u32,workspace_root:&Path
)->Result<GeneratedActor>{
 if version==0{return reject("state schema version must be > 0");}
 let actor=program.items.iter().find_map(|item|match item{
  Item::Actor(a) if a.name==actor_name=>Some(a),_=>None,
 }).ok_or_else(||CodegenError(format!("Actor not found: {actor_name}")))?;
 generate_actor(program,actor,version,workspace_root,true)
}
// The LLVM wrapper generator skips the bootstrap expression emitter.
// Check unsupported sequence syntax before either backend can emit glue.
fn reject_sequence_body(body:&[Statement])->Result<()>{
 fn expression(expr:&Expr)->Result<()>{
  match expr{
   Expr::Case{scrutinee,arms}=>{
    expression(scrutinee)?;
    for arm in arms{reject_sequence_body(&arm.body)?;}
    Ok(())
   }
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    reject("Map/Binary/comprehensions require ordinary synchronous functions"),
   Expr::Array(values)=>{
    for value in values{expression(value)?;}
    reject("native Actor compiler does not support array/slice values")
   }
   Expr::Index{base,index}=>{
    expression(base)?;expression(index)?;
    reject("native Actor compiler does not support array/string indexing")
   }
   Expr::Slice{base,start,end}=>{
    expression(base)?;
    for bound in start.iter().chain(end){expression(bound)?;}
    reject("native Actor compiler does not support array/string slicing")
   }
   Expr::Unary{operand,..}|Expr::Group(operand)|Expr::Field{base:operand,..}=>expression(operand),
   Expr::Binary{left,right,..}=>{expression(left)?;expression(right)},
   Expr::Call{callee,arguments}=>{
    expression(callee)?;for argument in arguments{expression(argument)?;}Ok(())
   }
   Expr::Record{fields,..}=>{for (_,value) in fields{expression(value)?;}Ok(())},
   _=>Ok(()),
  }
 }
 for statement in body{
  match statement{
   Statement::Let{value,..}|Statement::Expr(value)|Statement::Return(Some(value))=>expression(value)?,
   Statement::Block(body)=>reject_sequence_body(body)?,
   Statement::If{condition,then_body,else_body}=>{
    expression(condition)?;reject_sequence_body(then_body)?;reject_sequence_body(else_body)?;
   }
   Statement::While{condition,body}=>{expression(condition)?;reject_sequence_body(body)?;},
   Statement::For{..}=>return reject("for traversal is not supported by the native Actor profile"),
   Statement::Match{scrutinee,arms}=>{
    expression(scrutinee)?;for arm in arms{reject_sequence_body(&arm.body)?;}
   }
   _=>{},
  }
 }
 Ok(())
}
fn generate_actor(
 program:&Program,actor:&Actor,version:u32,workspace_root:&Path,
 llvm_core:bool
)->Result<GeneratedActor>{
 if !program.types.is_empty(){return reject("native Actor compiler does not support struct/enum declarations");}
 for handler in &actor.handlers{reject_sequence_body(&handler.body)?;}
 ident(&actor.name)?;
 if !actor.params.is_empty(){return reject("Actor constructor parameters not supported until spawn ABI is implemented");}
 if !actor.upgrades.is_empty(){
  return reject("source-level upgrade blocks are not yet lowered; additive migration uses generated field defaults");
 }
 let mut specs=Vec::new();
 let mut initial=BTreeMap::new();
 let mut schema_fields=Vec::new();
 let mut names=HashSet::new();
 let mut assigned_ids=HashSet::new();
 for field in &actor.state{
  ident(&field.name)?;
  if !names.insert(field.name.clone()){return reject("duplicate state field");}
  let ty=Scalar::of(&field.ty)?;
  let (expression,value)=literal(&field.initial,ty)?;
  let Some(id)=field.id else{
   return reject(format!("state field {} is missing its compiled ID",field.name));
  };
  if id==0||!assigned_ids.insert(id){
   return reject("state field IDs must be unique and nonzero");
  }
  specs.push(FieldSpec{name:field.name.clone(),id,ty,default:expression});
  initial.insert(id,value.clone());
  schema_fields.push(Field{id,name:field.name.clone(),kind:ty.kind(),default:Some(value)});
 }
 let mut hasher=Sha256::new();
 hasher.update(b"cel.Actor.type_id.v1\0");
 hasher.update(program.module.as_deref().unwrap_or("").as_bytes());
 hasher.update(b"\0");
 hasher.update(actor.name.as_bytes());
 let digest: [u8;32]=hasher.finalize().into();
 let type_id=u128::from_le_bytes(digest[..16].try_into().expect("sha256 length"));
 let schema=Schema{type_id,version,fields:schema_fields};
 let initial_state=encode(&Value::Record(initial))
  .map_err(|error|CodegenError(format!("schema encoding: {error:?}")))?;
 let mut source=String::new();
 source.push_str(GUEST_PREFIX);
 writeln!(&mut source,"const STATE_VERSION:u32 = {version};").unwrap();
 writeln!(&mut source,"const TYPE_ID:u128 = {type_id}u128;").unwrap();
 source.push_str("fn schema()->Schema {\n");
 source.push_str("Schema{type_id:TYPE_ID,version:STATE_VERSION,fields:vec![\n");
 for field in &specs{
  let kind=match field.ty{Scalar::I64=>"I64",Scalar::U64=>"U64",Scalar::Bool=>"Bool"};
  writeln!(&mut source,"Field{{id:{},name:{:?}.into(),kind:Kind::{kind},default:Some(Value::{kind}({}))}},",
   field.id,field.name,field.default).unwrap();
 }
 source.push_str("]}\n}\n");
 if llvm_core{
  for handler in &actor.handlers{
   ident(&handler.name)?;
   if handler.is_async{return reject("LLVM Actor requires sync handler");}
   let symbol=format!("cel_actor_{}_{}_core",actor.name,handler.name);
   let mut args=(0..(specs.len()+handler.params.len()))
    .map(|i|format!("arg{i}:i64")).collect::<Vec<_>>();
   for i in 0..(specs.len()+usize::from(handler.output.is_some())){
    args.push(format!("out{i}:*mut i64"));
   }
   writeln!(&mut source,
    "extern \"C\" {{ #[link_name={symbol:?}] fn {symbol}({})->i32; }}",
    args.join(",")).unwrap();
  }
 }
 source.push_str("fn dispatch(state:Value,message:Value)->Result<(Value,Value),i32>{\n");
 source.push_str("let state = schema().materialize(&state).map_err(|_|GuestStatus::Invalid as i32)?;\n");
 source.push_str("let Value::Record(mut fields)=state else{return Err(GuestStatus::Invalid as i32);};\n");
 source.push_str("let Value::Record(msg)=message else{return Err(GuestStatus::Invalid as i32);};\n");
 source.push_str("let Some(Value::U64(method))=msg.get(&0) else{return Err(GuestStatus::Invalid as i32);};\n");
 for field in &specs{
  writeln!(&mut source,
   "let mut field_{}: {} = match fields.get(&{}) {{Some(Value::{}(v))=>*v,_=>return Err(GuestStatus::Invalid as i32)}};",
   field.name,field.ty.rust(),field.id,field.ty.variant()).unwrap();
 }
 source.push_str("match *method{\n");
 let mut handlers=HashSet::new();
 let mut handler_ids=HashSet::new();
 let mut message_defs=Vec::new();
 for handler in &actor.handlers{
  if !handlers.insert(handler.name.clone()){return reject("duplicate handler name");}
  let Some(message_id)=handler.message_id else{
   return reject(format!("handler {} is missing its compiled ID",handler.name));
  };
  if message_id==0||!handler_ids.insert(message_id){
   return reject("handler ID must be nonzero and unique");
  }
  if handler.is_async{return reject("async Actor codegen requires real stackless continuations");}
  ident(&handler.name)?;
  
  let mut generator=Generator::new(&specs,handler)?;
  let mut argument_fields=Vec::new();
  for (index,param) in handler.params.iter().enumerate(){
   let id=u32::try_from(index+1).map_err(|_|CodegenError("too many arguments".into()))?;
   ident(&param.name)?;
   argument_fields.push(Field{
    id,name:param.name.clone(),kind:Scalar::of(&param.ty)?.kind(),default:None
   });
  }
  message_defs.push(MessageDescriptor{
   id:message_id,name:handler.name.clone(),arguments:argument_fields,
   output:handler.output.as_ref().map(Scalar::of).transpose()?.map(Scalar::kind),
  });
  writeln!(&mut source,"{message_id}=>{{").unwrap();
  writeln!(&mut source,"if msg.len()!={}{{return Err(GuestStatus::Invalid as i32);}}",
   handler.params.len()+1).unwrap();
  for (index,param) in handler.params.iter().enumerate(){
   ident(&param.name)?;
   if param.name=="state"{return reject("state is a reserved Actor binding");}
   let scalar=Scalar::of(&param.ty)?;
   if generator.locals.insert(param.name.clone(),scalar).is_some(){
    return reject("duplicate handler parameter");
   }
   writeln!(&mut source,
    "let mut loc_{}: {} = match msg.get(&{}){{Some(Value::{}(v))=>*v,_=>return Err(GuestStatus::Invalid as i32)}};",
    param.name,scalar.rust(),index+1,scalar.variant()).unwrap();
  }
  source.push_str("let response:Value = (|| -> Result<Value,i32> {\n");
  if llvm_core{
   let mut args=Vec::new();
   for field in &specs{
    args.push(match field.ty{
     Scalar::I64=>format!("field_{}",field.name),
     Scalar::U64=>format!("field_{} as i64",field.name),
     Scalar::Bool=>format!("if field_{} {{1i64}} else {{0i64}}",field.name),
    });
   }
   for param in &handler.params{
    let kind=Scalar::of(&param.ty)?;
    args.push(match kind{
     Scalar::I64=>format!("loc_{}",param.name),
     Scalar::U64=>format!("loc_{} as i64",param.name),
     Scalar::Bool=>format!("if loc_{} {{1i64}} else {{0i64}}",param.name),
    });
   }
   for i in 0..(specs.len()+usize::from(handler.output.is_some())){
    writeln!(&mut source,"let mut native_out_{i}:i64=0;").unwrap();
    args.push(format!("&mut native_out_{i} as *mut i64"));
   }
   let symbol=format!("cel_actor_{}_{}_core",actor.name,handler.name);
   writeln!(&mut source,"let native_status=unsafe{{{symbol}({})}};",
    args.join(",")).unwrap();
   source.push_str("if native_status!=0 {return Err(native_status);}\n");
   for (i,field) in specs.iter().enumerate(){
    let scalar=match field.ty{
     Scalar::I64=>format!("native_out_{i}"),
     Scalar::U64=>format!("native_out_{i} as u64"),
     Scalar::Bool=>format!(
      "match native_out_{i} {{0=>false,1=>true,_=>return Err(GuestStatus::Invalid as i32)}}"
     ),
    };
    writeln!(&mut source,"field_{}={scalar};",field.name).unwrap();
   }
   let response=match handler.output.as_ref().map(Scalar::of).transpose()?{
    None=>"Value::Null".to_owned(),
    Some(kind)=>{
     let i=specs.len();
     let scalar=match kind{
      Scalar::I64=>format!("native_out_{i}"),
      Scalar::U64=>format!("native_out_{i} as u64"),
      Scalar::Bool=>format!(
       "match native_out_{i} {{0=>false,1=>true,_=>return Err(GuestStatus::Invalid as i32)}}"
      ),
     };
     format!("Value::{}({scalar})",kind.variant())
    }
   };
   writeln!(&mut source,"Ok({response})").unwrap();
  }else{
   source.push_str("let mut steps:u64 = 0;\n");
   generator.block(&handler.body,&mut source,0)?;
   source.push_str("Ok(Value::Null)\n");
  }
  source.push_str("})()?;\n");
  for field in &specs{
   writeln!(&mut source,"fields.insert({},Value::{}(field_{}));",
    field.id,field.ty.variant(),field.name).unwrap();
  }
  source.push_str("Ok((Value::Record(fields),response))\n}\n");
 }
 source.push_str("_=>Err(GuestStatus::Invalid as i32),\n}\n}\n");
 source.push_str(GUEST_SUFFIX);
 let message_catalog=MessageCatalog{
  actor_type_id:type_id,version,messages:message_defs,
 }.encode().map_err(|error|CodegenError(format!("wire catalog: {error:?}")))?;
 let root=workspace_root.to_string_lossy();
 let abi_path=workspace_root.join("src/cel-abi");
 let schema_path=workspace_root.join("src/cel-schema");
 let package_name=format!("cel_generated_{}",actor.name.to_ascii_lowercase());
 let cargo_toml=format!(
  "[package]\nname = {:?}\nversion = \"0.0.1\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n\n[dependencies]\ncel-abi = {{ path = {:?} }}\ncel-schema = {{ path = {:?} }}\n",
  package_name,abi_path.to_string_lossy().to_string(),schema_path.to_string_lossy().to_string()
 );
 let mut schema_description=format!(
  "module={}\nactor={}\ntype_id={type_id}\nversion={version}\nworkspace={root}\n",
  program.module.as_deref().unwrap_or(""),actor.name
 );
 for spec in &specs{
  writeln!(&mut schema_description,"field={},{},{:?}",
   spec.id,spec.name,spec.ty).unwrap();
 }
 Ok(GeneratedActor{source,cargo_toml,initial_state,message_catalog,schema,schema_description})
}
const GUEST_PREFIX:&str=r###"// GENERATED BY celc-actor: experimental synchronous Actor guest.
use std::ffi::c_void;
use std::panic::{catch_unwind,AssertUnwindSafe};
use cel_abi::{ActorHandle,ByteSpan,MutableByteSpan,GuestStatus,GuestV1,CEL_ABI_MAGIC,CEL_ABI_MAJOR,CEL_ABI_MINOR};
use cel_schema::{Value,Kind,Field,Schema,decode,encode};

fn input(span:ByteSpan)->Result<Value,i32>{
 if span.ptr.is_null(){return Err(GuestStatus::Invalid as i32);}
 let data=unsafe{std::slice::from_raw_parts(span.ptr,span.len)};
 decode(data).map_err(|_|GuestStatus::Invalid as i32)
}
/// Reject overlapping caller-controlled output buffers and span
/// descriptors, including usize arithmetic overflow. No mutable
/// references are formed before descriptor overlap is checked.
fn spans_overlap(a:*const u8,alen:usize,b:*const u8,blen:usize)->bool{
 if alen==0||blen==0{return false;}
 let (a,b)=(a as usize,b as usize);
 match (a.checked_add(alen),b.checked_add(blen)){
  (Some(ae),Some(be))=>a<be&&b<ae,
  _=>true,
 }
}
fn output(state:&Value,reply:Option<&Value>,state_ptr:*mut MutableByteSpan,reply_ptr:*mut MutableByteSpan)->i32{
 let Ok(state_bytes)=encode(state) else{return GuestStatus::Invalid as i32;};
 let reply_bytes=match reply{Some(v)=>match encode(v){Ok(bytes)=>bytes,Err(_)=>return GuestStatus::Invalid as i32},None=>Vec::new()};
 if state_ptr.is_null()||(!reply_bytes.is_empty()&&reply_ptr.is_null()){
  return GuestStatus::Invalid as i32;
 }
 let descriptor_len=std::mem::size_of::<MutableByteSpan>();
 if !reply_ptr.is_null()&&spans_overlap(
  state_ptr.cast(),descriptor_len,reply_ptr.cast(),descriptor_len
 ){return GuestStatus::Invalid as i32;}
 let state_out=unsafe{&mut *state_ptr};
 state_out.written=state_bytes.len();
 if !reply_ptr.is_null(){unsafe{(*reply_ptr).written=reply_bytes.len()};}
 let reply_capacity=if reply_ptr.is_null(){0}else{unsafe{(*reply_ptr).capacity}};
 if state_out.capacity<state_bytes.len()||reply_capacity<reply_bytes.len(){
  return GuestStatus::BufferTooSmall as i32;
 }
 if state_out.ptr.is_null(){return GuestStatus::Invalid as i32;}
 let reply_buffer=if reply_ptr.is_null(){std::ptr::null_mut()}
  else{unsafe{(*reply_ptr).ptr}};
 if !reply_bytes.is_empty()&&reply_buffer.is_null(){
  return GuestStatus::Invalid as i32;
 }
 if spans_overlap(state_out.ptr,state_bytes.len(),
                  state_ptr.cast(),descriptor_len)||
    (!reply_ptr.is_null()&&spans_overlap(
     state_out.ptr,state_bytes.len(),reply_ptr.cast(),descriptor_len))||
    (!reply_bytes.is_empty()&&(
     spans_overlap(reply_buffer,reply_bytes.len(),state_ptr.cast(),descriptor_len)||
     spans_overlap(reply_buffer,reply_bytes.len(),reply_ptr.cast(),descriptor_len)||
     spans_overlap(state_out.ptr,state_bytes.len(),reply_buffer,reply_bytes.len())
    )){
  return GuestStatus::Invalid as i32;
 }
 unsafe{
  std::ptr::copy_nonoverlapping(state_bytes.as_ptr(),state_out.ptr,state_bytes.len());
  if !reply_bytes.is_empty(){
   std::ptr::copy_nonoverlapping(reply_bytes.as_ptr(),reply_buffer,reply_bytes.len());
  }
 }
 GuestStatus::Ok as i32
}
"###;
const GUEST_SUFFIX:&str=r###"
unsafe extern "C" fn handle_guest(_ctx:*mut c_void,_actor:ActorHandle,
 state:ByteSpan,message:ByteSpan,next:*mut MutableByteSpan,reply:*mut MutableByteSpan)->i32{
 catch_unwind(AssertUnwindSafe(||{
  let state=match input(state){Ok(v)=>v,Err(e)=>return e};
  let message=match input(message){Ok(v)=>v,Err(e)=>return e};
  let (next_state,result)=match dispatch(state,message){Ok(v)=>v,Err(e)=>return e};
  output(&next_state,Some(&result),next,reply)
 })).unwrap_or(GuestStatus::Failed as i32)
}
unsafe extern "C" fn migrate_guest(_ctx:*mut c_void,old:ByteSpan,next:*mut MutableByteSpan)->i32{
 catch_unwind(AssertUnwindSafe(||{
  let mut old=match input(old){Ok(Value::Record(v))=>v,_=>return GuestStatus::Invalid as i32};
  let target=schema();
  for field in &target.fields{
   if !old.contains_key(&field.id){
    let Some(default)=field.default.clone() else{return GuestStatus::Invalid as i32;};
    old.insert(field.id,default);
   }
  }
  let migrated=Value::Record(old);
  if target.validate(&migrated).is_err(){return GuestStatus::Invalid as i32;}
  output(&migrated,None,next,std::ptr::null_mut())
 })).unwrap_or(GuestStatus::Failed as i32)
}
struct SafeTable(GuestV1);
// Immutable table: all handler state is per-call and the context pointer is null.
unsafe impl Sync for SafeTable {}
static ENTRY:SafeTable=SafeTable(GuestV1{
 magic:CEL_ABI_MAGIC,abi_major:CEL_ABI_MAJOR,abi_minor:CEL_ABI_MINOR,
 state_schema:STATE_VERSION,reserved:0,
 state_type_lo:TYPE_ID as u64,state_type_hi:(TYPE_ID>>64) as u64,
 context:std::ptr::null_mut(),
 handle:Some(handle_guest),migrate:Some(migrate_guest),
});
#[no_mangle]
pub extern "C" fn cel_guest_v1()->*const GuestV1{&ENTRY.0}
"###;

#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn native_actor_backends_reject_array_index_and_slice_expressions(){
  for expression in ["[state.count][0]","[state.count][..]","state.count[0..1]"]{
   let source=format!("actor Counter{{state{{count:u64=0}} Get()->u64{{return {expression};}}}}");
   let program=celc_parser::parse(&source).unwrap();
   let root=Path::new("/tmp/cel");
   for result in [
    generate(&program,"Counter",1,root).map(|_|()),
    generate_llvm_base(&program,"Counter",1,root).map(|_|()),
    nested_guest_llvm::generate(&program,"Counter",1,root).map(|_|()),
   ]{
    let error=result.expect_err("Actor sequence expressions must be rejected");
    assert!(error.0.contains("array/")||error.0.contains("slicing"),"{error:?}");
   }
  }
 }
 use celc_parser::parse;
 #[test]
 fn actor_u64_max_default_preserves_all_64_bits(){
  let ast=parse(
   "actor Counter { state { remaining:u64=18446744073709551615 } \
    on Read()->u64 { return state.remaining; } }"
  ).unwrap();
  let native=generate(&ast,"Counter",1,Path::new("/tmp")).unwrap();
  assert_eq!(
   cel_schema::decode(&native.initial_state).unwrap(),
   Value::Record(BTreeMap::from([(1,Value::U64(u64::MAX))]))
  );
  assert!(native.source.contains("18446744073709551615u64"));
 }
 #[test]
 fn generates_native_actor_code_and_canonical_state(){
  let ast=parse("module game; actor Player { state { gold:i64=0 } on Deposit(amount:i64)->i64 { state.gold += amount; return state.gold; } }").unwrap();
  let out=generate(&ast,"Player",1,Path::new("/some/cel")).unwrap();
  assert!(out.source.contains("cel_guest_v1"));
  assert!(out.source.contains("checked_add"));
  assert_eq!(out.schema.fields[0].id,1);
  let catalog=MessageCatalog::decode(&out.message_catalog).unwrap();
  assert_eq!(catalog.messages[0].id,1);
  assert_eq!(cel_schema::decode(&out.initial_state).unwrap(),
   Value::Record(BTreeMap::from([(1,Value::I64(0))])));
 }
 #[test]
 fn generated_actor_break_continue_target_bounded_inner_loop(){
  let ast=parse(r#"
   actor Counter {
    state { total:i64=0 }
    on Run(limit:i64)->i64 {
     i:i64=0;
     while i<limit{
      i+=1;
      if i==2 -> begin continue; end end
      if i==5 -> begin break; end end
      state.total+=i;
     }
     return state.total;
    }
   }
  "#).unwrap();
  let guest=generate(&ast,"Counter",1,Path::new("/tmp")).unwrap();
  assert!(guest.source.contains("continue;"));
  assert!(guest.source.contains("break;"));
  assert!(guest.source.contains("if steps > 1_000_000"));
 }
 #[test]
 fn generated_u64_checked_arithmetic(){
  let ast=parse("actor Bank { state { balance:u64=100 } on AddOne()->u64 { state.balance += 1; return state.balance; } }").unwrap();
  let out=generate(&ast,"Bank",1,Path::new("/tmp")).unwrap();
  assert!(out.source.contains("checked_add(1u64)"));
 }
 #[test]
 fn refuses_unlowered_async_and_unknown_state(){
  let ast=parse("actor X { state { n:i64=0 } async on Run()->i64 { return 3; } }").unwrap();
  assert!(generate(&ast,"X",1,Path::new("/some/cel")).is_err());
 }
 #[test]
 fn bootstrap_actor_rejects_unlowered_match_with_a_diagnostic(){
  let ast=parse("actor X{state{n:i64=0}
   on Read()->i64{case true of true -> begin return 1; end; false -> begin return 0; end end}}")
   .unwrap();
  let error=match generate(&ast,"X",1,Path::new("/tmp")){
   Err(error)=>error,Ok(_)=>panic!("bootstrap match must fail closed"),
  };
  assert!(error.0.contains("match is unsupported"),"{error:?}");
 }

 #[test]
 fn generated_guest_refuses_overlapping_ffi_output_regions(){
  let ast=parse("actor Bank { state { n:i64=0 } on Read()->i64 { return state.n; } }").unwrap();
  let out=generate(&ast,"Bank",1,Path::new("/tmp")).unwrap();
  assert!(out.source.contains("fn spans_overlap("));
  assert!(out.source.contains("descriptor_len"));
  assert!(out.source.contains("spans_overlap(state_out.ptr,state_bytes.len(),reply_buffer,reply_bytes.len())"));
  assert!(out.source.contains("checked_add(alen)"));
 }
}
