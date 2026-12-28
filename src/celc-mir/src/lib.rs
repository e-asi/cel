//! Early control-flow MIR for scalar .cer functions.
//! Explicit blocks, local slots, checked arithmetic, calls, branch/loop edges
//! and poll markers. This is NOT a suspendable continuation-frame lowering.
use std::collections::HashMap;
pub mod monomorphize;
pub mod traits;
pub mod sum_layout;
pub mod atom;
pub mod ordered_map;
pub mod codecs;
pub use codecs::zlib::{zlib_compress, zlib_uncompress};
pub mod exec_wire;
pub mod const_table;
pub mod heap_codec;
mod format_values;
pub mod owned_boundary;
pub mod http;
pub mod value_wire;
pub mod helpers;
pub mod tagged;
pub mod nested;
pub mod heap_ownership;
pub mod alias_safety;
pub mod vector_liveness;
pub mod borrow_shadow;
pub mod simplify_cfg;
pub mod inline;
pub mod clone_elision;
pub mod effect_summary;
pub mod perf_telemetry;
mod cleanup_merge;
mod tail_calls;
use celc_parser::{Expr,Function,Item,Program,Statement,Type,Pattern};
use celc_parser::bitwise::Bitwise;
/// One routing decision shared by CLI MIR inspection and LLVM emission.
/// Text and sequences use the recursive by-value ABI throughout a module.
pub fn needs_recursive_values(program:&Program)->bool{
 fn ty(t:&Type)->bool{
  if celc_parser::narrow::NarrowInt::from_name(&t.name).is_some()||t.name==celc_parser::TUPLE_TYPE{return true;}
  matches!(t.name.as_str(),"i128"|"u128"|"f32"|"f64"|"String"|"string"|"Text"|"atom"|"char"|"Array"|"Slice"|"Vec"|"Map"|"Binary"|"Json")||
   t.arguments.iter().any(|arg|matches!(arg.name.as_str(),"Option"|"Result")||ty(arg))
 }
 fn expr(e:&Expr)->bool{
  match e{
   Expr::Case{..}|Expr::Try(_)=>true,
   Expr::WideInteger(_)|Expr::Float(_)|Expr::String(_)|Expr::Atom(_)|Expr::Char(_)|Expr::Array(_)|Expr::Index{..}|Expr::Slice{..}|Expr::Record{..}|
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>true,
   Expr::Call{callee,arguments}=>matches!(callee.as_ref(),Expr::Variable(n) if
    matches!(n.as_str(),"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC|"clone"|"len"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
     "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
     "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
     "map_new"|"map_put"|"map_get"|"map_at"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
     "binary_new"|"binary_push"|"binary_concat"|"binary_slice"|"binary_extend"|"binary_clear")||n.starts_with("vec_"))||
     expr(callee)||arguments.iter().any(expr),
   Expr::Unary{operator,operand}=>operator=="bnot"||celc_parser::list_patterns::pack_word_endian(operator).is_some()||celc_parser::list_patterns::is_to_u64_bits(operator)||celc_parser::narrow::checked_cast_target(operator).is_some()||celc_parser::narrow::typed_int_literal_target(operator).is_some_and(|t|!matches!(t,"i64"|"u64"))||expr(operand),
   Expr::Group(operand)|Expr::Field{base:operand,..}=>expr(operand),
   Expr::Binary{operator,left,right}=>Bitwise::from_operator(operator).is_some()||expr(left)||expr(right),
   _=>false,
  }
 }
 fn body(statements:&[Statement])->bool{
  statements.iter().any(|s|match s{
   Statement::Let{ty:kind,value,..}=>kind.as_ref().is_some_and(ty)||expr(value),
   Statement::Expr(e)|Statement::Return(Some(e))=>expr(e),
   Statement::Block(b)=>body(b),
   Statement::If{condition,then_body,else_body}=>expr(condition)||body(then_body)||body(else_body),
   Statement::While{condition,body:b}=>expr(condition)||body(b),
   Statement::For{..}=>true,
   Statement::Match{scrutinee,arms}=>expr(scrutinee)||arms.iter().any(|a|body(&a.body)),
   _=>false,
  })
 }
 if !program.types.is_empty()||program.items.iter().any(|item|matches!(item,
  Item::Function(f) if tail_calls::recursive_tail(f)||f.output.as_ref().is_some_and(ty)||f.params.iter().any(|p|ty(&p.ty))||body(&f.body)
 )){return true;}
 let functions:Vec<_>=program.items.iter().filter_map(|item|match item{
  Item::Function(function)=>Some(function),_=>None,
 }).collect();
 !tail_calls::mutual_groups(&functions,|_,_|true).is_empty()
}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct BlockId(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Register(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Slot(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ValueType{I64,U64,Bool,
 /// UTF-8 text. Lowered as an opaque pointer to a NUL-terminated
 /// constant; never as an integer handle or a borrowed slice.
 Text}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum BinaryOp{
 AddChecked,SubtractChecked,MultiplyChecked,DivideChecked,RemainderChecked,
 Bits(Bitwise),
 Equal,NotEqual,Less,LessEqual,Greater,GreaterEqual,
 LogicalAnd,LogicalOr,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Instruction{
 ConstantI64{dest:Register,value:i64},
 ConstantU64{dest:Register,value:u64},
 ConstantBool{dest:Register,value:bool},
 /// A NUL-terminated string constant. The byte payload never enters a
 /// register; the register holds a pointer to module-level storage.
 ConstantText{dest:Register,value:String},
 Read{dest:Register,slot:Slot},
 Write{slot:Slot,src:Register},
 UnaryNegateChecked{dest:Register,src:Register},
 Not{dest:Register,src:Register},
 BitNot{dest:Register,src:Register},
 Binary{dest:Register,op:BinaryOp,lhs:Register,rhs:Register},
 Call{dest:Register,name:String,args:Vec<Register>},
 /// A statement-level call to an explicitly unit-returning function.
 /// It has no result register and cannot be used in a value context.
 CallUnit{name:String,args:Vec<Register>},
 PollBudget,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Terminator{
 Return(Option<Register>),
 Jump(BlockId),
 Branch{condition:Register,then_block:BlockId,else_block:BlockId},
 Trap,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BasicBlock{
 pub id:BlockId,pub instructions:Vec<Instruction>,pub terminator:Option<Terminator>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct MirFunction{
 pub name:String,pub blocks:Vec<BasicBlock>,pub slots:Vec<ValueType>,
 pub parameter_slots:Vec<Slot>,pub register_types:Vec<ValueType>,
 pub result:Option<ValueType>,pub may_suspend:bool,
}
/// Symbol signatures are complete before MIR lowering. No call can
/// silently reinterpret bool/i1 as signed/unsigned i64 or call
/// an unlowered Actor/async entry point.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct FunctionSignature{
 pub parameters:Vec<ValueType>,
 pub result:Option<ValueType>,
}
fn scalar_type(ty:&Type)->Result<ValueType>{
 if matches!(ty.name.as_str(),"Option"|"Result"){
  // Validate the future native sum ABI shape, but NEVER silently
  // lower it as one scalar register or an integer sentinel.
  sum_layout::ValueShape::parse(ty)
   .and_then(|shape|shape.layout().map(|_|()))
   .map_err(|e|Error{message:e.0})?;
  return fail("tagged Option/Result MIR/LLVM value lowering not yet implemented");
 }
 if !ty.arguments.is_empty(){return fail("scalar calls reject generic types");}
 match ty.name.as_str(){
  "i64"=>Ok(ValueType::I64),
  "u64"=>Ok(ValueType::U64),
  "bool"=>Ok(ValueType::Bool),
  "Text"|"String"=>Ok(ValueType::Text),
  _=>fail(format!("unsupported scalar call type: {}",ty.name)),
 }
}
fn signature(function:&Function)->Result<FunctionSignature>{
 let parameters=function.params.iter()
  .map(|parameter|scalar_type(&parameter.ty))
  .collect::<Result<Vec<_>>>()?;
 let result=function.output.as_ref().map(scalar_type).transpose()?;
 Ok(FunctionSignature{parameters,result})
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error{pub message:String}
type Result<T>=std::result::Result<T,Error>;
fn fail<T>(s:impl Into<String>)->Result<T>{Err(Error{message:s.into()})}

struct Builder{
 name:String,blocks:Vec<BasicBlock>,current:BlockId,
 slots:Vec<ValueType>,register_types:Vec<ValueType>,
 parameters:Vec<Slot>,bindings:HashMap<String,Slot>,result:Option<ValueType>,
 signatures:HashMap<String,FunctionSignature>,
 loops:Vec<(BlockId,BlockId)>,
}
impl Builder{
 fn new(
  function:&Function,signatures:&HashMap<String,FunctionSignature>
 )->Result<Self>{
  if function.is_async{return fail("async functions require continuation lowering");}
  if function.output.as_ref().is_some_and(|ty|!ty.arguments.is_empty()){
   return fail("scalar MIR rejects generic return types");
  }
  let result=match function.output.as_ref().map(|t|t.name.as_str()){
   Some("i64")=>Some(ValueType::I64),
   Some("u64")=>Some(ValueType::U64),
   Some("bool")=>Some(ValueType::Bool),
   Some("Text")|Some("String")=>Some(ValueType::Text),
   None=>None,
   _=>return fail("scalar MIR supports i64/u64/bool/Text or void return types"),
  };
  let mut builder=Self{name:function.name.clone(),blocks:vec![BasicBlock{
   id:BlockId(0),instructions:vec![],terminator:None}],current:BlockId(0),
   slots:vec![],register_types:vec![],parameters:vec![],
   bindings:HashMap::new(),result,signatures:signatures.clone(),
   loops:Vec::new()};
  for parameter in &function.params{
   if !parameter.ty.arguments.is_empty(){
    return fail("scalar MIR rejects generic parameter types");
   }
   let kind=match parameter.ty.name.as_str(){
    "i64"=>ValueType::I64,
    "u64"=>ValueType::U64,
    "bool"=>ValueType::Bool,
    "Text"|"String"=>ValueType::Text,
    _=>return fail("scalar MIR supports only i64/u64/bool/String parameters"),
   };
   let slot=builder.add_slot(kind);
   if builder.bindings.insert(parameter.name.clone(),slot).is_some(){
    return fail("duplicate parameter name");
   }
   builder.parameters.push(slot);
  }
  Ok(builder)
 }
 fn add_slot(&mut self,kind:ValueType)->Slot{
  let id=Slot(self.slots.len());self.slots.push(kind);id
 }
 fn reg(&mut self,ty:ValueType)->Register{
  let reg=Register(self.register_types.len());self.register_types.push(ty);reg
 }
 fn emit(&mut self,op:Instruction){
  self.blocks[self.current.0].instructions.push(op);
 }
 fn make_block(&mut self)->BlockId{
  let id=BlockId(self.blocks.len());
  self.blocks.push(BasicBlock{id,instructions:Vec::new(),terminator:None});
  id
 }
 fn terminate(&mut self,term:Terminator)->Result<()>{
  let block=&mut self.blocks[self.current.0];
  if block.terminator.is_some(){return fail("terminator already set");}
  block.terminator=Some(term);Ok(())
 }
 fn kind(&self,reg:Register)->Result<ValueType>{
  self.register_types.get(reg.0).cloned().ok_or(Error{message:"invalid register".into()})
 }
 fn expect_kind(&self,reg:Register,kind:ValueType)->Result<()>{
  if self.kind(reg)?!=kind{return fail("incompatible MIR expression types");}
  Ok(())
 }
 /// Coerce ONLY a nonnegative integer literal into an expected u64.
 /// Arbitrary signed expressions are never silently reinterpreted.
 fn expr_as(&mut self,expr:&Expr,expected:ValueType)->Result<Register>{
  if let Expr::Group(inner)=expr{return self.expr_as(inner,expected);}
  if let Expr::Unary{operator,operand}=expr{
   if operator=="bnot"{
    let src=self.expr_as(operand,expected)?;
    return self.bit_not(src);
   }
  }
  if let Expr::Binary{operator,left,right}=expr{
   if let Some(op)=Bitwise::from_operator(operator){
    if !matches!(expected,ValueType::I64|ValueType::U64){return fail("bitwise operands must be integers");}
    let lhs=self.expr_as(left,expected)?;
    let rhs=self.expr_as(right,expected)?;
    let dest=self.reg(expected);
    self.emit(Instruction::Binary{dest,op:BinaryOp::Bits(op),lhs,rhs});
    return Ok(dest);
   }
  }
  if expected==ValueType::U64{
   if let Expr::Integer(n)=expr{
    if *n>=0{
     let dest=self.reg(ValueType::U64);
     self.emit(Instruction::ConstantU64{dest,value:*n as u64});
     return Ok(dest);
    }
   }
  }
  let reg=self.expr(expr)?;
  self.expect_kind(reg,expected)?;
  Ok(reg)
 }
 fn bit_not(&mut self,src:Register)->Result<Register>{
  let kind=self.kind(src)?;
  if !matches!(kind,ValueType::I64|ValueType::U64){return fail("bnot requires an integer operand");}
  let dest=self.reg(kind);
  self.emit(Instruction::BitNot{dest,src});
  Ok(dest)
 }
 fn expr(&mut self,expr:&Expr)->Result<Register>{
  match expr{
   Expr::Case{..}|Expr::Try(_)=>fail("case/try expressions require recursive MIR"),
   Expr::Typed{..}=>fail("unexpanded nominal specialization in scalar MIR"),
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    fail("Map/Binary/comprehensions require recursive collection MIR"),
   Expr::Integer(value)=>{
    let dest=self.reg(ValueType::I64);
    self.emit(Instruction::ConstantI64{dest,value:*value});Ok(dest)
   }
   Expr::UnsignedInteger(value)=>{
    let dest=self.reg(ValueType::U64);
    self.emit(Instruction::ConstantU64{dest,value:*value});Ok(dest)
   }
   Expr::Boolean(value)=>{
    let dest=self.reg(ValueType::Bool);
    self.emit(Instruction::ConstantBool{dest,value:*value});Ok(dest)
   }
   Expr::Variable(name)=>{
    let slot=*self.bindings.get(name).ok_or(Error{message:format!("unbound {name}")})?;
    let dest=self.reg(self.slots[slot.0]);
    self.emit(Instruction::Read{dest,slot});Ok(dest)
   }
   Expr::Group(inner)=>self.expr(inner),
   Expr::Unary{operator,operand}=>{
    if let Some(target)=celc_parser::narrow::typed_int_literal_target(operator){
     let expected=match target{
      "i64"=>ValueType::I64,
      "u64"=>ValueType::U64,
      _=>return fail("narrow/wide typed integer literals require recursive MIR"),
     };
     return self.expr_as(operand,expected);
    }
    let src=self.expr(operand)?;
    if operator=="bnot"{return self.bit_not(src);}
    let (kind,op)=match operator.as_str(){
     "-"=>{self.expect_kind(src,ValueType::I64)?;(ValueType::I64,false)}
     "!"=>{self.expect_kind(src,ValueType::Bool)?;(ValueType::Bool,true)}
     _=>return fail("unsupported unary operator in scalar MIR"),
    };
    let dest=self.reg(kind);
    if op{self.emit(Instruction::Not{dest,src});}
    else{self.emit(Instruction::UnaryNegateChecked{dest,src});}
    Ok(dest)
   }
   Expr::Binary{operator,left,right}=>{
    let is_assign=matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=");
    if is_assign{
     let Expr::Variable(name)=left.as_ref() else{return fail("assignment needs local variable");};
     let slot=*self.bindings.get(name).ok_or(Error{message:"unknown local".into()})?;
     let target_ty=self.slots[slot.0];
     let rhs=self.expr_as(right,target_ty)?;
     let next=if operator=="="{rhs}else{
      let lhs=self.reg(self.slots[slot.0]);
      self.emit(Instruction::Read{dest:lhs,slot});
      let operation=match operator.as_str(){
       "+="=>BinaryOp::AddChecked,"-="=>BinaryOp::SubtractChecked,
       "*="=>BinaryOp::MultiplyChecked,"/="=>BinaryOp::DivideChecked,
       "%="=>BinaryOp::RemainderChecked,
       _=>return fail("invalid assignment operator"),
      };
      if !matches!(target_ty,ValueType::I64|ValueType::U64){
       return fail("compound arithmetic needs numeric slot");
      }
      self.expect_kind(lhs,target_ty)?;
      self.expect_kind(rhs,target_ty)?;
      let dest=self.reg(target_ty);
      self.emit(Instruction::Binary{dest,op:operation,lhs,rhs});
      dest
     };
     self.expect_kind(next,self.slots[slot.0])?;
     self.emit(Instruction::Write{slot,src:next});return Ok(next);
    }
    if operator=="&&"||operator=="||"{
     // Real short-circuit CFG lowering. The RHS is reached ONLY if
     // required by the LHS. Each arm writes the same boolean slot
     // before joining; subsequent code reads one canonical result.
     let lhs=self.expr(left)?;
     self.expect_kind(lhs,ValueType::Bool)?;
     let result=self.add_slot(ValueType::Bool);
     let evaluate=self.make_block();
     let skip=self.make_block();
     let join=self.make_block();
     let (yes,no)=if operator=="&&"{
      (evaluate,skip)
     }else{(skip,evaluate)};
     self.terminate(Terminator::Branch{
      condition:lhs,then_block:yes,else_block:no
     })?;
     self.current=skip;
     let constant=self.reg(ValueType::Bool);
     self.emit(Instruction::ConstantBool{
      dest:constant,value:operator=="||"
     });
     self.emit(Instruction::Write{slot:result,src:constant});
     self.terminate(Terminator::Jump(join))?;
     self.current=evaluate;
     let rhs=self.expr(right)?;
     self.expect_kind(rhs,ValueType::Bool)?;
     self.emit(Instruction::Write{slot:result,src:rhs});
     self.terminate(Terminator::Jump(join))?;
     self.current=join;
     let dest=self.reg(ValueType::Bool);
     self.emit(Instruction::Read{dest,slot:result});
     return Ok(dest);
    }
    let mut lhs=self.expr(left)?;
    let mut rhs=self.expr(right)?;
    if self.kind(lhs)?!=self.kind(rhs)?{
     if self.kind(lhs)?==ValueType::U64&&
      matches!(right.as_ref(),Expr::Integer(n) if *n>=0){
      rhs=self.expr_as(right,ValueType::U64)?;
     }else if self.kind(rhs)?==ValueType::U64&&
      matches!(left.as_ref(),Expr::Integer(n) if *n>=0){
      lhs=self.expr_as(left,ValueType::U64)?;
     }
    }
    let numeric=self.kind(lhs)?;
    let (op,in_ty,out_ty)=match operator.as_str(){
     "+"=>(BinaryOp::AddChecked,numeric,numeric),
     "-"=>(BinaryOp::SubtractChecked,numeric,numeric),
     "*"=>(BinaryOp::MultiplyChecked,numeric,numeric),
     "/"=>(BinaryOp::DivideChecked,numeric,numeric),
     "%"=>(BinaryOp::RemainderChecked,numeric,numeric),
     "band"|"bor"|"bxor"|"bsl"|"bsr"=>(BinaryOp::Bits(Bitwise::from_operator(operator).unwrap()),numeric,numeric),
     "=="|"=:="=>(BinaryOp::Equal,self.kind(lhs)?,ValueType::Bool),
     "!="|"=/="=>(BinaryOp::NotEqual,self.kind(lhs)?,ValueType::Bool),
     "<"=>(BinaryOp::Less,numeric,ValueType::Bool),
     "<="=>(BinaryOp::LessEqual,numeric,ValueType::Bool),
     ">"=>(BinaryOp::Greater,numeric,ValueType::Bool),
     ">="=>(BinaryOp::GreaterEqual,numeric,ValueType::Bool),
     "&&"=>(BinaryOp::LogicalAnd,ValueType::Bool,ValueType::Bool),
     "||"=>(BinaryOp::LogicalOr,ValueType::Bool,ValueType::Bool),
     _=>return fail("unknown binary operator"),
    };
    if matches!(op,
     BinaryOp::AddChecked|BinaryOp::SubtractChecked|BinaryOp::MultiplyChecked|
     BinaryOp::DivideChecked|BinaryOp::RemainderChecked|BinaryOp::Bits(_)|
     BinaryOp::Less|BinaryOp::LessEqual|BinaryOp::Greater|BinaryOp::GreaterEqual)
     &&!matches!(in_ty,ValueType::I64|ValueType::U64){
     return fail("arithmetic/ordering needs matching integer kinds");
    }
    self.expect_kind(lhs,in_ty)?;
    self.expect_kind(rhs,in_ty)?;
    // Short-circuit operators require CFG lowering; deliberately reject
    // before emitting eagerly evaluated logical operations.
    if matches!(op,BinaryOp::LogicalAnd|BinaryOp::LogicalOr){
     return fail("logical short-circuit CFG lowering not implemented");
    }
    let dest=self.reg(out_ty);
    self.emit(Instruction::Binary{dest,op,lhs,rhs});Ok(dest)
   }
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return fail("indirect call unsupported");
    };
    let signature=self.signatures.get(name)
     .ok_or_else(||Error{message:format!("unknown scalar function: {name}")})?
     .clone();
    if signature.parameters.len()!=arguments.len(){
     return fail(format!("incorrect call arity for {name}"));
    }
    let Some(result)=signature.result else{
     return fail("void calls cannot be used as values");
    };
    let mut args=Vec::new();
    for (expression,kind) in arguments.iter()
     .zip(signature.parameters.iter()){
     args.push(self.expr_as(expression,*kind)?);
    }
    let dest=self.reg(result);
    self.emit(Instruction::Call{dest,name:name.clone(),args});
    Ok(dest)
   }
   Expr::Atom(_)|Expr::Char(_)|Expr::WideInteger(_)|Expr::Float(_)=>fail("literal requires recursive value MIR"),
   Expr::String(value)=>{
    let dest=self.reg(ValueType::Text);
    self.emit(Instruction::ConstantText{dest,value:value.clone()});
    Ok(dest)
   }
   Expr::Field{..}|Expr::Record{..}|Expr::Array(_)|Expr::Index{..}|Expr::Slice{..}=>fail("field/sequence access requires recursive aggregate MIR"),
  }
 }
 fn statements(&mut self,statements:&[Statement])->Result<()>{
  self.statements_tail(statements,false)
 }
 /// `tail_returns` enables the implicit-return rule: when a block ends
 /// with an expression and the enclosing function has a value type,
 /// that expression is its return value. Nested blocks never inherit
 /// it, so a loop or branch body cannot silently swallow a value.
 fn statements_tail(&mut self,statements:&[Statement],tail_returns:bool)->Result<()>{
  let total=statements.len();
  for (index,statement) in statements.iter().enumerate(){
   if self.blocks[self.current.0].terminator.is_some(){
    return fail("unreachable statement after terminator");
   }
   if tail_returns&&index+1==total{
    if let Some(kind)=self.result{
     if let Statement::Expr(expr)=statement{
      let value=self.expr_as(expr,kind)?;
      self.terminate(Terminator::Return(Some(value)))?;
      return Ok(());
     }
    }
   }
   self.statement(statement)?;
  }
  Ok(())
 }
 fn statement(&mut self,statement:&Statement)->Result<()>{
  match statement{
   Statement::Let{name,ty,value}=>{
    let expected=ty.as_ref().map(|t|match t.name.as_str(){
     "i64"=>Ok(ValueType::I64),"u64"=>Ok(ValueType::U64),
     "bool"=>Ok(ValueType::Bool),_=>fail("unsupported scalar local type")
    }).transpose()?;
    let reg=match &expected{
     Some(kind)=>self.expr_as(value,*kind)?,
     None=>self.expr(value)?,
    };
    let kind=self.kind(reg)?;
    if expected.as_ref().is_some_and(|t|t!=&kind){
     return fail("local type mismatch");
    }
    if self.bindings.contains_key(name){return fail("binding shadowing awaits scopes");}
    let slot=self.add_slot(kind);
    self.bindings.insert(name.clone(),slot);
    self.emit(Instruction::Write{slot,src:reg});
   }
   Statement::Expr(expr)=>{
    if let Expr::Call{callee,arguments}=expr{
     if let Expr::Variable(name)=callee.as_ref(){
      if let Some(signature)=self.signatures.get(name).cloned(){
       if signature.result.is_none(){
        if signature.parameters.len()!=arguments.len(){
         return fail(format!("incorrect arity for void call {name}"));
        }
        let args=arguments.iter().zip(signature.parameters.iter())
         .map(|(e,kind)|self.expr_as(e,*kind))
         .collect::<Result<Vec<_>>>()?;
        self.emit(Instruction::CallUnit{name:name.clone(),args});
        return Ok(());
       }
      }
     }
    }
    self.expr(expr)?;
   }
   Statement::Return(result)=>{
    let expected=self.result;
    let value=result.as_ref().map(|expr|match expected{
     Some(kind)=>self.expr_as(expr,kind),
     None=>self.expr(expr),
    }).transpose()?;
    match (value,self.result){
     (Some(reg),Some(expected))=>self.expect_kind(reg,expected)?,
     (None,None)=>{},
     _=>return fail("return type mismatch"),
    }
    self.terminate(Terminator::Return(value))?;
   }
   Statement::Block(statements)=>{
    let saved=self.bindings.clone();
    self.statements(statements)?;
    self.bindings=saved;
   }
   Statement::If{condition,then_body,else_body}=>{
    let condition=self.expr(condition)?;
    self.expect_kind(condition,ValueType::Bool)?;
    let yes=self.make_block();let no=self.make_block();let after=self.make_block();
    self.terminate(Terminator::Branch{condition,then_block:yes,else_block:no})?;
    let original=self.bindings.clone();
    self.current=yes;self.statements(then_body)?;
    let yes_terminal=self.blocks[self.current.0].terminator.is_some();
    if !yes_terminal{self.terminate(Terminator::Jump(after))?;}
    self.bindings=original.clone();
    self.current=no;self.statements(else_body)?;
    let no_terminal=self.blocks[self.current.0].terminator.is_some();
    if !no_terminal{self.terminate(Terminator::Jump(after))?;}
    self.bindings=original;self.current=after;
    if yes_terminal&&no_terminal{
     self.terminate(Terminator::Trap)?;
    }
   }
   Statement::While{condition,body}=>{
    let header=self.make_block();let body_block=self.make_block();let end=self.make_block();
    self.terminate(Terminator::Jump(header))?;
    self.current=header;
    self.emit(Instruction::PollBudget);
    let test=self.expr(condition)?;
    self.expect_kind(test,ValueType::Bool)?;
    self.terminate(Terminator::Branch{condition:test,then_block:body_block,else_block:end})?;
    let original=self.bindings.clone();
    self.loops.push((header,end));
    self.current=body_block;
    let body_result=self.statements(body);
    self.loops.pop();
    body_result?;
    if self.blocks[self.current.0].terminator.is_none(){
     self.terminate(Terminator::Jump(header))?;
    }
    self.bindings=original;self.current=end;
   }
   Statement::For{..}=>return fail("for loops require the recursive collection MIR profile"),
   Statement::Break|Statement::Continue=>{
    let &(header,end)=self.loops.last().ok_or_else(||
     Error{message:"break/continue outside while".into()}
    )?;
    let target=if matches!(statement,Statement::Break){end}else{header};
    self.terminate(Terminator::Jump(target))?;
   }
   Statement::Match{scrutinee,arms}=>{
    if arms.is_empty(){return fail("empty match is not executable");}
    let scrutinee=self.expr(scrutinee)?;
    let kind=self.kind(scrutinee)?;
    if !matches!(kind,ValueType::Bool|ValueType::I64|ValueType::U64){
     return fail("MIR match supports bool/i64/u64 only");
    }
    let original=self.bindings.clone();
    let join=self.make_block();
    let mut seen_bool=std::collections::HashSet::new();
    let mut seen_numbers=std::collections::HashSet::new();
    let mut seen_wide_numbers=std::collections::HashSet::new();
    let mut wildcard=false;
    let mut every_arm_terminated=true;
    for (index,arm) in arms.iter().enumerate(){
     if wildcard{return fail("unreachable match arm after wildcard");}
     let body=self.make_block();
     match &arm.pattern{
      Pattern::Wildcard=>{
       wildcard=true;
       if index+1!=arms.len(){return fail("wildcard must be final match arm");}
       self.terminate(Terminator::Jump(body))?;
      }
      Pattern::Bool(value)=>{
       if kind!=ValueType::Bool{return fail("bool match pattern on non-bool value");}
       if !seen_bool.insert(*value){return fail("duplicate boolean match arm");}
       let constant=self.reg(ValueType::Bool);
       self.emit(Instruction::ConstantBool{dest:constant,value:*value});
       let condition=self.reg(ValueType::Bool);
       self.emit(Instruction::Binary{
        dest:condition,op:BinaryOp::Equal,lhs:scrutinee,rhs:constant
       });
       let otherwise=self.make_block();
       self.terminate(Terminator::Branch{
        condition,then_block:body,else_block:otherwise
       })?;
       self.current=otherwise;
      }
      Pattern::Integer(value)=>{
       if !seen_numbers.insert(*value){return fail("duplicate integer match arm");}
       let constant=self.reg(kind);
       match kind{
        ValueType::I64=>self.emit(Instruction::ConstantI64{dest:constant,value:*value}),
        ValueType::U64 if *value>=0=>
         self.emit(Instruction::ConstantU64{dest:constant,value:*value as u64}),
        _=>return fail("integer match pattern has incompatible type"),
       }
       let condition=self.reg(ValueType::Bool);
       self.emit(Instruction::Binary{
        dest:condition,op:BinaryOp::Equal,lhs:scrutinee,rhs:constant
       });
       let otherwise=self.make_block();
       self.terminate(Terminator::Branch{
        condition,then_block:body,else_block:otherwise
       })?;
       self.current=otherwise;
      }
      Pattern::UnsignedInteger(value)=>{
       if kind!=ValueType::U64{
        return fail("wide unsigned match pattern requires u64");
       }
       if !seen_wide_numbers.insert(*value){
        return fail("duplicate wide unsigned match arm");
       }
       let constant=self.reg(ValueType::U64);
       self.emit(Instruction::ConstantU64{dest:constant,value:*value});
       let condition=self.reg(ValueType::Bool);
       self.emit(Instruction::Binary{
        dest:condition,op:BinaryOp::Equal,lhs:scrutinee,rhs:constant
       });
       let otherwise=self.make_block();
       self.terminate(Terminator::Branch{
        condition,then_block:body,else_block:otherwise
       })?;
       self.current=otherwise;
      }
      Pattern::Atom(_)=>return fail("atom pattern requires recursive value MIR"),
      Pattern::Variant{..}=>{
       // Sum-valued patterns must be lowered by tagged MIR, never
       // interpreted as a scalar condition or a wildcard.
       return fail("Option/Result variant pattern requires tagged MIR");
      }
     }
     // Keep the next-test block separate from the arm body. A body
     // may return and never branch back to the dispatch chain.
     let next_test=self.current;
     self.current=body;
     self.bindings=original.clone();
     self.statements(&arm.body)?;
     let terminated=self.blocks[self.current.0].terminator.is_some();
     if !terminated{
      every_arm_terminated=false;
      self.terminate(Terminator::Jump(join))?;
     }
     self.current=next_test;
     self.bindings=original.clone();
    }
    if !(wildcard||kind==ValueType::Bool&&seen_bool.len()==2){
     return fail("non-exhaustive match: integer needs _, bool needs true/false or _");
    }
    if !wildcard{
     // The final false edge of an exhaustive bool dispatch is
     // unreachable by construction. Keep the CFG verifiable.
     self.terminate(Terminator::Trap)?;
    }
    self.current=join;
    self.bindings=original;
    if every_arm_terminated{self.terminate(Terminator::Trap)?;}
   }
  }
  Ok(())
 }
 fn finish(mut self)->Result<MirFunction>{
  if self.blocks[self.current.0].terminator.is_none(){
   if self.result.is_some(){return fail("missing return at end of function");}
   self.terminate(Terminator::Return(None))?;
  }
  let function=MirFunction{
   name:self.name,blocks:self.blocks,slots:self.slots,parameter_slots:self.parameters,
   register_types:self.register_types,result:self.result,may_suspend:false,
  };
  verify(&function)?;
  Ok(function)
 }
}
/// Lower a synchronous Actor handler to native scalar MIR. Canonical
/// state fields become the FIRST scalar parameters, followed by message
/// arguments. The first N parameter slots are also the state outputs
/// read by the native Guest shim after successful execution.
fn actor_expression(expr:&Expr,state:&std::collections::HashSet<String>)->Result<Expr>{
 Ok(match expr{
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
   return fail("Map/Binary/comprehensions require synchronous non-Actor functions"),
  Expr::Field{base,name} if matches!(base.as_ref(),Expr::Variable(s) if s=="state")=>{
   if !state.contains(name){return fail(format!("unknown Actor state field: {name}"));}
   Expr::Variable(format!("__cel_state_{name}"))
  }
  Expr::Field{..}=>return fail("native Actor scalar core rejects arbitrary field access"),
  Expr::Unary{operator,operand}=>Expr::Unary{
   operator:operator.clone(),operand:Box::new(actor_expression(operand,state)?)
  },
  Expr::Binary{operator,left,right}=>Expr::Binary{
   operator:operator.clone(),
   left:Box::new(actor_expression(left,state)?),
   right:Box::new(actor_expression(right,state)?),
  },
  Expr::Call{..}=>return fail("native Actor scalar core rejects unverified function calls"),
  Expr::Group(expr)=>Expr::Group(Box::new(actor_expression(expr,state)?)),
  Expr::Variable(name) if name.starts_with("__cel_state_")=>
   return fail("native Actor reserved local namespace"),
  Expr::Variable(name) if name=="state"=>
   return fail("native Actor state is not a scalar expression"),
  other=>other.clone(),
 })
}
fn actor_statements(
 statements:&[Statement],state:&std::collections::HashSet<String>,
 depth:usize
)->Result<Vec<Statement>>{
 let _ = depth;
 statements.iter().map(|stmt|Ok(match stmt{
  Statement::Let{name,ty,value}=>{
   if name=="state"||name.starts_with("__cel_state_"){
    return fail("native Actor handler binds a reserved identifier");
   }
   Statement::Let{name:name.clone(),ty:ty.clone(),
    value:actor_expression(value,state)?}
  }
  Statement::Return(v)=>Statement::Return(v.as_ref()
   .map(|v|actor_expression(v,state)).transpose()?),
  Statement::Expr(e)=>Statement::Expr(actor_expression(e,state)?),
  Statement::Block(b)=>Statement::Block(actor_statements(b,state,depth+1)?),
  Statement::If{condition,then_body,else_body}=>Statement::If{
   condition:actor_expression(condition,state)?,
   then_body:actor_statements(then_body,state,depth+1)?,
   else_body:actor_statements(else_body,state,depth+1)?,
  },
  Statement::While{condition,body}=>Statement::While{
   condition:actor_expression(condition,state)?,
   body:actor_statements(body,state,depth+1)?,
  },
  Statement::For{..}=>return fail("collection for loops require synchronous non-Actor functions"),
  Statement::Break=>Statement::Break,
  Statement::Continue=>Statement::Continue,
  Statement::Match{scrutinee,arms}=>Statement::Match{
   scrutinee:actor_expression(scrutinee,state)?,
   arms:arms.iter().map(|arm|Ok(celc_parser::MatchArm{
    pattern:arm.pattern.clone(),
    body:actor_statements(&arm.body,state,depth+1)?
   })).collect::<Result<Vec<_>>>()?,
  },
 })).collect()
}
/// Native Actor scalar profile: i64/u64/bool fields and message
/// arguments, synchronous no-call expressions and bounded CFG. This
/// does NOT silently lower asynchronous handlers or aggregate state.
pub fn lower_actor_handler(actor:&celc_parser::Actor,handler:&Function)
 ->Result<MirFunction>{
 if handler.is_async{return fail("async Actor requires continuation MIR");}
 if !actor.params.is_empty(){return fail("Actor constructor parameters need spawn ABI");}
 let mut state=std::collections::HashSet::new();
 let mut params=Vec::new();
 for field in &actor.state{
  if !state.insert(field.name.clone()){return fail("duplicate Actor state field");}
  scalar_type(&field.ty)?;
  params.push(celc_parser::Parameter{
   name:format!("__cel_state_{}",field.name),
   ty:field.ty.clone(),
  });
 }
 for param in &handler.params{
  if param.name=="state"||param.name.starts_with("__cel_state_"){
   return fail("reserved native Actor parameter namespace");
  }
  scalar_type(&param.ty)?;
  params.push(param.clone());
 }
 let rewritten=Function{
  name:format!("actor_{}_{}_core",actor.name,handler.name),
  is_async:false,public:false,message_id:handler.message_id,
  type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],params,output:handler.output.clone(),
  body:actor_statements(&handler.body,&state,0)?,
 };
 lower_function(&rewritten)
}
pub fn lower_function(function:&Function)->Result<MirFunction>{
 if !function.type_params.is_empty(){
  return fail("generic function must be monomorphized before standalone MIR lowering");
 }
 let mut builder=Builder::new(function,&HashMap::new())?;
 builder.statements_tail(&function.body,true)?;
 builder.finish()
}
/// Resolve exact scalar signatures FIRST, then lower typed cross-
/// function calls without guessing the callee's LLVM calling ABI.
pub fn lower_functions(program:&Program)->Result<Vec<MirFunction>>{
 if !program.imports.is_empty(){
  return fail("unresolved imports: link project modules before MIR/LLVM");
 }
 // CLI validation already specializes templates. Match the tagged
 // and recursive frontends: only expand when templates remain, or
 // generated symbols would be rejected as reserved source names.
 let has_templates=program.items.iter().any(|item|matches!(item,
  Item::Function(f) if !f.type_params.is_empty()
 ));
 let expanded=if has_templates||crate::monomorphize::nominal::needed(program){
  Some(monomorphize::specialize(program)
   .map_err(|e|Error{message:e.0})?)
 }else{
  celc_parser::local_infer::normalize_program(program)
 };
 let program=expanded.as_ref().unwrap_or(program);
 let mut signatures=HashMap::new();
 // Built-in output. The HIR checker already treats `print` as a
 // compiler-known unit function over any argument; the scalar MIR fixes
 // its real shape to exactly one Text value. Anything else must be
 // formatted explicitly by the caller, never silently stringified here.
 signatures.insert("print".to_string(),FunctionSignature{
  parameters:vec![ValueType::Text],result:None,
 });
 signatures.insert("print_i64".to_string(),FunctionSignature{
  parameters:vec![ValueType::I64],result:None,
 });
 signatures.insert("print_u64".to_string(),FunctionSignature{
  parameters:vec![ValueType::U64],result:None,
 });
 signatures.insert("print_bool".to_string(),FunctionSignature{
  parameters:vec![ValueType::Bool],result:None,
 });
 for item in &program.items{
  let Item::Function(function)=item else{
   return fail("scalar MIR program cannot lower Actor items");
  };
  if function.is_async{
   return fail("async function requires continuation lowering");
  }
  if signatures.insert(function.name.clone(),signature(function)?)
   .is_some(){
   return fail(format!("duplicate scalar function: {}",function.name));
  }
 }
 let mut lowered=Vec::new();
 for item in &program.items{
  let Item::Function(function)=item else{unreachable!()};
  let mut builder=Builder::new(function,&signatures)?;
  builder.statements_tail(&function.body,true)?;
  lowered.push(builder.finish()?);
 }
 Ok(lowered)
}
pub fn verify(function:&MirFunction)->Result<()>{
 if function.blocks.is_empty(){return fail("MIR has no entry block");}
 for (index,block) in function.blocks.iter().enumerate(){
  if block.id!=BlockId(index){return fail("noncanonical block ordering");}
  let Some(term)=&block.terminator else{return fail("block missing terminator");};
  let check_block=|id:BlockId|if id.0<function.blocks.len(){Ok(())}
   else{fail("branch targets invalid block")};
  match term{
   Terminator::Jump(next)=>check_block(*next)?,
   Terminator::Branch{then_block,else_block,condition}=>{
    check_block(*then_block)?;check_block(*else_block)?;
    if function.register_types.get(condition.0)!=Some(&ValueType::Bool){
     return fail("branch must have bool condition");
    }
   }
   Terminator::Return(reg)=>{
    if let Some(reg)=reg{
     if function.register_types.get(reg.0)!=function.result.as_ref(){
      return fail("return MIR type mismatch");
     }
    }else if function.result.is_some(){return fail("required return missing");}
   }
   Terminator::Trap=>{},
  }
  for op in &block.instructions{
   if let Instruction::Read{slot,..}|Instruction::Write{slot,..}=op{
    if slot.0>=function.slots.len(){return fail("invalid local slot");}
   }
  }
 }
 Ok(())
}
#[cfg(test)]
mod loop_control_regressions{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn scalar_mir_break_continue_use_innermost_loop_targets(){
  let ast=parse(r#"
   main():i64 ->
    outer:i64=0,
    while outer<4{
     inner:i64=0,
     while inner<3{
      inner+=1,
      if inner==2 -> begin continue end end,
      if inner==3 -> begin break end end
     },
     outer+=1,
     if outer==3 -> begin break end end
    },
    return outer
   .
  "#).unwrap();
  let lowered=lower_functions(&ast).unwrap();
  assert_eq!(lowered.len(),1);
  assert!(lowered[0].blocks.iter().any(|block|
   matches!(block.terminator.as_ref(),Some(Terminator::Jump(target))
    if target.0<block.id.0)));
 }
 #[test]
 fn scalar_mir_rejects_break_and_continue_outside_while(){
  for src in ["main():i64 -> break,return 0.",
              "main():i64 -> continue,return 0."]{
   assert!(lower_functions(&parse(src).unwrap()).is_err());
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::{parse,Item};
 #[test]
 fn wide_u64_literal_and_pattern_generate_real_scalar_mir(){
  let ast=celc_parser::parse(
   "main():u64 -> n:u64=18446744073709551615,case n of 18446744073709551615 -> begin return n end; _ -> begin return 0 end end."
  ).unwrap();
  let functions=lower_functions(&ast).unwrap();
  assert!(functions[0].blocks.iter().flat_map(|b|b.instructions.iter())
   .any(|op|matches!(op,Instruction::ConstantU64{value:u64::MAX,..})));
 }
 #[test]
 fn tagged_sum_values_fail_closed_until_native_mir_abi_is_implemented(){
  for source in [
   "some():Option<i64> -> return Some(2).",
   "result():Result<i64,bool> -> return Ok(3).",
   "get():Result<i64,bool> -> return Ok(3). main():Result<i64,bool> -> n:i64=get()?,return Ok(n).",
  ]{
   let ast=celc_parser::parse(source).unwrap();
   assert!(lower_functions(&ast).is_err(),"sum must not become scalar: {source}");
  }
 }
 #[test]
 fn standalone_unit_function_call_has_void_mir_instruction(){
  let ast=celc_parser::parse(
   "noop(x:i64) -> y:i64=x . main():i64 -> noop(8), return 0 ."
  ).unwrap();
  let lowered=lower_functions(&ast).unwrap();
  let main=lowered.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().flat_map(|b|&b.instructions)
   .any(|op|matches!(op,Instruction::CallUnit{name,args}
    if name=="noop"&&args.len()==1)));
  assert!(lowered.iter().all(|f|verify(f).is_ok()));
 }
 #[test]
 fn unit_calls_cannot_be_used_as_values(){
  let ast=celc_parser::parse(
   "noop() -> {}. main():i64 -> n:i64=noop(), return n ."
  ).unwrap();
  assert!(lower_functions(&ast).is_err());
 }
 #[test]
 fn unresolved_imports_are_not_silently_ignored_by_native_backend(){
  let ast=celc_parser::parse(
   "module app.main. import app.math. main():i64 -> return 0."
  ).unwrap();
  assert!(lower_functions(&ast).is_err());
 }
 #[test]
 fn scalar_match_uses_typed_branch_chain_and_exhaustive_fallback(){
  let ast=parse("choose(n:i64):i64 -> case n of -1 -> begin return 7 end; 0 -> begin return 8 end; _ -> begin return 9 end end .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let ir=lower_function(f).unwrap();
  verify(&ir).unwrap();
  assert_eq!(ir.result,Some(ValueType::I64));
  assert!(ir.blocks.iter().filter(|block|
   matches!(block.terminator,Some(Terminator::Branch{..}))).count()>=2);
  assert!(ir.blocks.iter().flat_map(|block|&block.instructions)
   .any(|ins|matches!(ins,Instruction::ConstantI64{value:-1,..})));
 }
 #[test]
 fn scalar_backend_rejects_sum_patterns_instead_of_miscompiling(){
  let ast=parse("main():i64 -> case true of Some(value) -> begin return 1 end; _ -> begin return 0 end end.").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function")};
  assert!(lower_function(f).is_err());
 }
 #[test]
 fn boolean_match_does_not_require_wildcard(){
  let ast=parse("choose(n:bool):i64 -> case n of true -> begin return 1 end; false -> begin return 0 end end .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  assert!(verify(&lower_function(f).unwrap()).is_ok());
 }
 #[test]
 fn native_actor_match_reads_versioned_state_slots(){
  let ast=parse("actor Counter { state { active:bool=true, hits:u64=0 } Hit():u64 -> case state.active of true -> begin state.hits += 1 end; false -> begin state.hits += 0 end end, return state.hits . }").unwrap();
  let Item::Actor(actor)=&ast.items[0] else{panic!();};
  let ir=lower_actor_handler(actor,&actor.handlers[0]).unwrap();
  verify(&ir).unwrap();
  assert!(ir.blocks.iter().flat_map(|b|&b.instructions)
   .any(|ins|matches!(ins,Instruction::Binary{op:BinaryOp::Equal,..})));
 }
 #[test]
 fn lowering_rejects_nonexhaustive_match_even_if_hir_bypassed(){
  let ast=parse("choose(n:i64):i64 -> case n of 1 -> begin return 1 end end .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  assert!(lower_function(f).is_err());
 }
 #[test]
 fn lowers_checked_unsigned_assignments_and_comparisons(){
  let ast=parse("main():u64 -> n:u64=5, n+=6, if n>10  -> begin  return n  end;   _ -> begin  return 0  end end  .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let ir=lower_function(f).unwrap();
  assert_eq!(ir.result,Some(ValueType::U64));
  assert!(ir.blocks.iter().flat_map(|b|&b.instructions)
   .any(|op|matches!(op,Instruction::ConstantU64{..})));
 }
 #[test]
 fn lowers_if_while_with_budget(){
  let ast=parse("main():i64 -> n:i64 = 0, while n < 3 { n += 1 }, if n == 3  -> begin  return n  end;   _ -> begin  return 0  end end  .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let mir=lower_function(f).unwrap();
  assert!(mir.blocks.iter().any(|b|b.instructions.iter().any(
   |i|matches!(i,Instruction::PollBudget))));
  assert!(verify(&mir).is_ok());
 }

 #[test]
 fn supports_bool_function_parameters_and_returns(){
  let ast=parse("negate(flag:bool):bool -> return not flag . main():bool -> return true .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let ir=lower_function(f).unwrap();
  assert_eq!(ir.slots[ir.parameter_slots[0].0],ValueType::Bool);
  assert_eq!(ir.result,Some(ValueType::Bool));
  assert!(verify(&ir).is_ok());
 }

 #[test]
 fn typed_calls_validate_bool_and_unsigned_result_registers(){
  let ast=parse("invert(flag:bool):bool -> return not flag . twice(n:u64):u64 -> return n+n . main():bool -> return invert(true) .").unwrap();
  let functions=lower_functions(&ast).unwrap();
  assert_eq!(functions.len(),3);
  let main=&functions[2];
  assert_eq!(main.result,Some(ValueType::Bool));
  assert!(main.blocks.iter().flat_map(|b|b.instructions.iter())
   .any(|op|matches!(op,Instruction::Call{dest,..}
    if main.register_types[dest.0]==ValueType::Bool)));
  let unsigned=parse("twice(n:u64):u64 -> return n+n . main():u64 -> return twice(3) .").unwrap();
  let functions=lower_functions(&unsigned).unwrap();
  assert_eq!(functions[1].result,Some(ValueType::U64));
  assert!(functions[1].blocks.iter().flat_map(|b|b.instructions.iter())
   .any(|op|matches!(op,Instruction::ConstantU64{value:3,..})));
 }
 #[test]
 fn typed_calls_refuse_incompatible_guest_signatures(){
  let invalid=parse("flip(b:bool):bool -> return not b . main():bool -> return flip(1) .").unwrap();
  assert!(lower_functions(&invalid).is_err());
  let missing=parse("main():i64 -> return missing(1) .").unwrap();
  assert!(lower_functions(&missing).is_err());
 }

 #[test]
 fn actor_scalar_fields_lower_as_state_inputs_and_mutable_result_slots(){
  let ast=parse("actor Bank { state { funds:u64=0, active:bool=true } Add(n:u64):u64 -> if state.active  -> begin  state.funds += n  end end,  return state.funds . }").unwrap();
  let Item::Actor(actor)=&ast.items[0] else{panic!();};
  let lowered=lower_actor_handler(actor,&actor.handlers[0]).unwrap();
  assert_eq!(lowered.parameter_slots.len(),3);
  assert_eq!(lowered.slots[lowered.parameter_slots[0].0],ValueType::U64);
  assert_eq!(lowered.slots[lowered.parameter_slots[1].0],ValueType::Bool);
  assert_eq!(lowered.result,Some(ValueType::U64));
  assert!(lowered.blocks.iter().flat_map(|b|b.instructions.iter())
   .any(|ins|matches!(ins,Instruction::Binary{op:BinaryOp::AddChecked,..})));
  verify(&lowered).unwrap();
 }
 #[test]
 fn actor_scalar_lowering_refuses_unknown_state_and_reserved_names(){
  let source="actor A { state { n:i64=0 } Bad():i64 -> return state.missing . }";
  let ast=parse(source).unwrap();
  let Item::Actor(actor)=&ast.items[0] else{panic!();};
  assert!(lower_actor_handler(actor,&actor.handlers[0]).is_err());
 }

 #[test]
 fn nested_short_circuit_is_explicit_cfg_and_skips_rhs_evaluation(){
  let ast=parse("main():bool -> n:i64=0, return false andalso (1/n>0) orelse true .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!()};
  let mir=lower_function(function).unwrap();
  verify(&mir).unwrap();
  let branches=mir.blocks.iter().filter(|b|
   matches!(b.terminator.as_ref(),Some(Terminator::Branch{..}))
  ).count();
  assert!(branches>=2);
  assert!(mir.slots.iter().filter(|kind|**kind==ValueType::Bool).count()>=2);
 }
 #[test]
 fn actor_bool_short_circuit_uses_same_typed_cfg(){
  let ast=parse("actor Gate { state { enabled:bool=true } Check(flag:bool):bool -> return flag andalso state.enabled . }").unwrap();
  let Item::Actor(actor)=&ast.items[0] else{panic!()};
  let mir=lower_actor_handler(actor,&actor.handlers[0]).unwrap();
  assert!(mir.blocks.iter().any(|b|
   matches!(b.terminator.as_ref(),Some(Terminator::Branch{..}))
  ));
  verify(&mir).unwrap();
 }
}
#[cfg(test)]
mod text_output{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn print_of_a_string_literal_lowers_to_a_text_constant_and_a_unit_call(){
  let ast=parse("main():i64 -> print(\"hi\\n\"), return 0 .").unwrap();
  let functions=lower_functions(&ast).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  let ops=&main.blocks[0].instructions;
  assert!(matches!(&ops[0],
   Instruction::ConstantText{value,..} if value=="hi\n"));
  assert!(matches!(&ops[1],
   Instruction::CallUnit{name,args} if name=="print"&&args.len()==1));
  // The register holds a pointer, never the byte payload.
  assert_eq!(main.register_types[0],ValueType::Text);
 }
 #[test]
 fn string_parameters_become_text_slots(){
  let ast=parse(
   "emit(label:String) -> print(label) . main():i64 -> emit(\"x\"), return 0 ."
  ).unwrap();
  let functions=lower_functions(&ast).unwrap();
  let emit=functions.iter().find(|f|f.name=="emit").unwrap();
  assert_eq!(emit.slots[emit.parameter_slots[0].0],ValueType::Text);
 }
 #[test]
 fn print_rejects_non_string_arguments(){
  // print is exactly one String. Integers must be formatted by the
  // caller; silently stringifying them would hide a type error.
  let ast=parse("main():i64 -> print(1), return 0 .").unwrap();
  assert!(lower_functions(&ast).is_err());
 }
 #[test]
 fn word_pack_selects_recursive_abi_with_scalar_signature(){
  let ast=parse("main():bool -> a=<<1:64/big>>,return true.").unwrap();
  assert!(needs_recursive_values(&ast));
  nested::lower(&ast).unwrap();
 }
 #[test]
 fn main_cannot_return_a_string(){
  let ast=parse("main():String -> return \"x\" .").unwrap();
  assert!(lower_functions(&ast).is_ok());
  // MIR keeps the value typed; the LLVM entry shim is what rejects it.
  let functions=lower_functions(&ast).unwrap();
  assert_eq!(functions[0].result,Some(ValueType::Text));
 }
}
