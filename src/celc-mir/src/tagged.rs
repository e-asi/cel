//! Typed synchronous native tagged-sum CFG bootstrap.
//!
//! This is a deliberately narrow, real MIR path for i64/u64/bool
//! `Option<T>` and `Result<T,E>` functions. Result/Option are never
//! represented as sentinel integers: each has a separate tag and
//! fully typed payload. 'try' emits a conditional EARLY return.
//!
//! Supported here: i64/u64/bool locals, shallow Option/Result values,
//! exhaustive if/match, branch-local bindings, integer assignments and
//! forward SSA Phi at if/match joins (including sum-valued locals).
//! Not supported: nested sums, arbitrary aggregates, Actor/async MIR,
//! user-defined variants, break/continue, or cross-family error
//! conversion. Loops now use typed header/backedge Phi; arbitrary
//! irreducible CFG is still beyond the source-lowering profile.
use std::collections::{HashMap,HashSet};
use celc_parser::{Expr,Item,Program,Statement,Type,MatchArm,Pattern};
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub enum Scalar{I64,U64,Bool}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub enum Sum{Option(Scalar),Result(Scalar,Scalar)}
impl Sum{
 /// The native shallow sum uses the same canonical inline layout
 /// planner as recursively nested types. No ABI-by-sentinel shortcuts.
 pub fn value_shape(self)->super::sum_layout::ValueShape{
  use super::sum_layout::ValueShape;
  let scalar=|value:Scalar|match value{
   Scalar::I64=>ValueShape::I64,
   Scalar::U64=>ValueShape::U64,
   Scalar::Bool=>ValueShape::Bool,
  };
  match self{
   Sum::Option(value)=>ValueShape::Option(Box::new(scalar(value))),
   Sum::Result(ok,err)=>ValueShape::Result(
    Box::new(scalar(ok)),Box::new(scalar(err))
   ),
  }
 }
 pub fn success(self)->Scalar{
  match self{Self::Option(t)|Self::Result(t,_)=>t}
 }
 pub fn failure(self)->Option<Scalar>{
  match self{Self::Option(_)=>None,Self::Result(_,e)=>Some(e)}
 }
 pub fn successful_tag(self)->u8{
  match self{Self::Option(_)=>1,Self::Result(_,_)=>0}
 }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Kind{Scalar(Scalar),Sum(Sum),Unit}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Reg(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Block(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Variant{Some,None,Ok,Err}
impl Variant{
 pub fn tag(self,sum:Sum)->Option<u8>{
  match (sum,self){
   (Sum::Option(_),Self::Some)=>Some(1),
   (Sum::Option(_),Self::None)=>Some(0),
   (Sum::Result(_,_),Self::Ok)=>Some(0),
   (Sum::Result(_,_),Self::Err)=>Some(1),
   _=>None
  }
 }
 pub fn payload(self,sum:Sum)->Option<Option<Scalar>>{
  match (sum,self){
   (Sum::Option(t),Self::Some)|(Sum::Result(t,_),Self::Ok)=>Some(Some(t)),
   (Sum::Option(_),Self::None)=>Some(None),
   (Sum::Result(_,e),Self::Err)=>Some(Some(e)),
   _=>None
  }
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Op{
 ConstI64{dest:Reg,value:i64},
 ConstU64{dest:Reg,value:u64},
 ConstBool{dest:Reg,value:bool},
 Add{dest:Reg,left:Reg,right:Reg},
 Subtract{dest:Reg,left:Reg,right:Reg},
 Multiply{dest:Reg,left:Reg,right:Reg},
 Divide{dest:Reg,left:Reg,right:Reg},
 Remainder{dest:Reg,left:Reg,right:Reg},
 Less{dest:Reg,left:Reg,right:Reg},
 LessEqual{dest:Reg,left:Reg,right:Reg},
 Greater{dest:Reg,left:Reg,right:Reg},
 GreaterEqual{dest:Reg,left:Reg,right:Reg},
 Equal{dest:Reg,left:Reg,right:Reg},
 NotEqual{dest:Reg,left:Reg,right:Reg},
 Neg{dest:Reg,value:Reg},
 Not{dest:Reg,value:Reg},
 Call{dest:Reg,name:String,args:Vec<Reg>},
 /// Void calls do not define a register.
 CallUnit{name:String,args:Vec<Reg>},
 Make{dest:Reg,sum:Sum,variant:Variant,payload:Option<Reg>},
 IsTag{dest:Reg,source:Reg,tag:u8},
 Payload{dest:Reg,source:Reg,variant:Variant},
 /// A typed SSA join, located at the beginning of its destination
 /// block. Every CFG predecessor contributes exactly one live source.
 Phi{dest:Reg,sources:Vec<(Block,Reg)>},
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Exit{
 Return(Reg),ReturnUnit,Branch{cond:Reg,yes:Block,no:Block},Jump(Block),
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BasicBlock{
 pub operations:Vec<Op>,pub exit:Option<Exit>
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Signature{
 /// Scalar or shallow tagged values may be passed by value.
 /// Each function has its own concrete return kind, with one
 /// private LLVM module-wide type-aware calling convention.
 pub parameters:Vec<Kind>,pub result:Kind
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct FunctionMir{
 pub name:String,pub signature:Signature,pub kinds:Vec<Kind>,
 pub blocks:Vec<BasicBlock>,pub parameters:Vec<Reg>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error(pub String);
type Result<T>=std::result::Result<T,Error>;
fn fail<T>(why:impl Into<String>)->Result<T>{Err(Error(why.into()))}
pub fn scalar(ty:&Type)->Result<Scalar>{
 if !ty.arguments.is_empty(){return fail("tagged scalar parameter cannot be generic");}
 match ty.name.as_str(){
  "i64"=>Ok(Scalar::I64),"u64"=>Ok(Scalar::U64),
  "bool"=>Ok(Scalar::Bool),
  _=>fail(format!("unsupported tagged payload scalar: {}",ty.name))
 }
}
pub fn kind(ty:&Type)->Result<Kind>{
 if ty.name==celc_parser::VOID_TYPE&&ty.arguments.is_empty(){return Ok(Kind::Unit);}
 if matches!(ty.name.as_str(),"Option"|"Result"){
  Ok(Kind::Sum(sum(ty)?))
 }else{
  Ok(Kind::Scalar(scalar(ty)?))
 }
}
pub fn sum(ty:&Type)->Result<Sum>{
 match (ty.name.as_str(),ty.arguments.as_slice()){
  ("Option",[t])=>Ok(Sum::Option(scalar(t)?)),
  ("Result",[t,e])=>Ok(Sum::Result(scalar(t)?,scalar(e)?)),
  _=>fail("tagged MIR requires Option<scalar> or Result<scalar,scalar>")
 }
}
fn signatures(program:&Program)->Result<HashMap<String,Signature>>{
 if !program.imports.is_empty(){return fail("unresolved tagged module imports");}
 let mut all=HashMap::new();
 for item in &program.items{
  let Item::Function(f)=item else{
   return fail("tagged native MIR does not support Actor");
  };
  if f.is_async||!f.type_params.is_empty(){
   return fail("tagged native MIR rejects async/generic function ABI");
  }
  if matches!(f.name.as_str(),"Some"|"None"|"Ok"|"Err"){
   return fail("tagged variant constructor names are reserved");
  }
  let parameters=f.params.iter().map(|p|kind(&p.ty))
   .collect::<Result<Vec<_>>>()?;
  if parameters.contains(&Kind::Unit){
   return fail("void can only be used as a return type");
  }
  let signature=Signature{
   parameters,
   result:f.output.as_ref().map(kind).transpose()?.unwrap_or(Kind::Unit),
  };
  if all.insert(f.name.clone(),signature).is_some(){
   return fail("duplicate tagged function name");
  }
 }
 Ok(all)
}
struct LoopFrame{
 header:Block,exit:Block,
 header_phis:Vec<(String,Reg)>,
 break_edges:Vec<(Block,HashMap<String,Reg>)>,
 continue_edges:Vec<(Block,HashMap<String,Reg>)>,
}
struct Lower<'a>{
 sig:Signature,
 all:&'a HashMap<String,Signature>,
 kinds:Vec<Kind>,blocks:Vec<BasicBlock>,current:Block,
 locals:HashMap<String,Reg>,parameters:Vec<Reg>,
 loops:Vec<LoopFrame>,
}
impl Lower<'_>{
 fn reg(&mut self,kind:Kind)->Reg{
  let reg=Reg(self.kinds.len());self.kinds.push(kind);reg
 }
 fn kind(&self,reg:Reg)->Result<Kind>{
  self.kinds.get(reg.0).copied().ok_or_else(||
   Error("invalid tagged register".into()))
 }
 fn expect(&self,reg:Reg,kind:Kind)->Result<()>{
  if self.kind(reg)?!=kind{return fail("incompatible tagged MIR register types");}
  Ok(())
 }
 fn op(&mut self,op:Op){self.blocks[self.current.0].operations.push(op);}
 fn block(&mut self)->Block{
  let id=Block(self.blocks.len());
  self.blocks.push(BasicBlock{operations:Vec::new(),exit:None});
  id
 }
 fn exit(&mut self,exit:Exit)->Result<()>{
  let current=&mut self.blocks[self.current.0].exit;
  if current.is_some(){return fail("duplicate tagged block terminator");}
  *current=Some(exit);Ok(())
 }
 fn literal(&mut self,n:i64,kind:Scalar)->Result<Reg>{
  let dest=self.reg(Kind::Scalar(kind));
  match kind{
   Scalar::I64=>self.op(Op::ConstI64{dest,value:n}),
   Scalar::U64 if n>=0=>
    self.op(Op::ConstU64{dest,value:n as u64}),
   Scalar::U64=>return fail("negative integer is not a u64 literal"),
   Scalar::Bool=>return fail("integer literal cannot be bool"),
  }
  Ok(dest)
 }
 fn scalar_expr(&mut self,expr:&Expr,expected:Option<Scalar>)->Result<Reg>{
  let reg=match expr{
   Expr::Integer(n)=>self.literal(*n,expected.unwrap_or(Scalar::I64))?,
   Expr::UnsignedInteger(value)=>{
    if expected.is_some_and(|kind|kind!=Scalar::U64){
     return fail("wide unsigned integer cannot be used as i64 or bool");
    }
    let dest=self.reg(Kind::Scalar(Scalar::U64));
    self.op(Op::ConstU64{dest,value:*value});
    dest
   },
   Expr::Boolean(value)=>{
    let dest=self.reg(Kind::Scalar(Scalar::Bool));
    self.op(Op::ConstBool{dest,value:*value});dest
   }
   Expr::Variable(name)=>*self.locals.get(name)
    .ok_or_else(||Error(format!("unbound tagged local: {name}")))?,
   Expr::Group(inner)=>self.scalar_expr(inner,expected)?,
   Expr::Call{..}=>{
    let value=self.call_value(expr)?;
    if !matches!(self.kind(value)?,Kind::Scalar(_)){
     return fail("tagged return value cannot be used as scalar without ?");
    }
    value
   }
   Expr::Unary{operator,operand} if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>{
    let kind=match celc_parser::narrow::typed_int_literal_target(operator).unwrap(){
     "i64"=>Scalar::I64,
     "u64"=>Scalar::U64,
     _=>return fail("narrow/wide typed integer literals require recursive MIR"),
    };
    if expected.is_some_and(|exp|exp!=kind){
     return fail("typed integer literal does not match expected scalar type");
    }
    self.scalar_expr(operand,Some(kind))?
   }
   Expr::Unary{operator,operand} if operator=="try"=>
    self.propagate(operand)?,
   Expr::Unary{operator,operand} if operator=="!"||operator=="-"=> {
    let operand=self.scalar_expr(operand,expected)?;
    let actual=self.kind(operand)?;
    let kind=if operator=="!"{Scalar::Bool}else{Scalar::I64};
    if actual!=Kind::Scalar(kind){
     return fail("invalid unary tagged scalar operand");
    }
    let dest=self.reg(Kind::Scalar(kind));
    if operator=="!"{self.op(Op::Not{dest,value:operand});}
    else{self.op(Op::Neg{dest,value:operand});}
    dest
   }
   Expr::Binary{operator,left,right} if operator=="&&"||operator=="||"=>{
    // Preserve short-circuit semantics, even when the RHS contains a
    // function call or Result propagation. The RHS is evaluated on
    // exactly one edge; a typed bool Phi joins both live paths.
    let lhs=self.scalar_expr(left,Some(Scalar::Bool))?;
    let evaluate=self.block();
    let skip=self.block();
    let (yes,no)=if operator=="&&"{
     (evaluate,skip)
    }else{
     (skip,evaluate)
    };
    self.exit(Exit::Branch{cond:lhs,yes,no})?;
    self.current=skip;
    let constant=self.reg(Kind::Scalar(Scalar::Bool));
    self.op(Op::ConstBool{dest:constant,value:operator=="||"});
    let skipped_end=self.current;
    self.current=evaluate;
    let rhs=self.scalar_expr(right,Some(Scalar::Bool))?;
    let evaluated_end=self.current;
    let join=self.block();
    self.current=skipped_end;
    self.exit(Exit::Jump(join))?;
    self.current=evaluated_end;
    self.exit(Exit::Jump(join))?;
    self.current=join;
    let dest=self.reg(Kind::Scalar(Scalar::Bool));
    self.op(Op::Phi{dest,sources:vec![
     (skipped_end,constant),(evaluated_end,rhs),
    ]});
    dest
   }
   Expr::Binary{operator,left,right} if
    matches!(operator.as_str(),
     "+"|"-"|"*"|"/"|"%"|"=="|"!="|"<"|"<="|">"|">=")=>{
    let comparison=matches!(operator.as_str(),
     "=="|"!="|"<"|"<="|">"|">=");
    // The boolean RESULT of equality must not force either
    // operand's scalar type to bool; e.g. if 4==4 is valid i64.
    let left_expr=left;
    let mut left=self.scalar_expr(left_expr,if comparison{None}else{expected})?;
    let Kind::Scalar(mut kind)=self.kind(left)? else{
     return fail("tagged binary input is not scalar");
    };
    let right=if kind==Scalar::I64&&matches!(left_expr.as_ref(),Expr::Integer(n) if *n>=0){
     let r=self.scalar_expr(right,if comparison{None}else{expected})?;
     if self.kind(r)?==Kind::Scalar(Scalar::U64){
      kind=Scalar::U64;
      left=self.scalar_expr(left_expr,Some(Scalar::U64))?;
     }
     r
    }else{
     self.scalar_expr(right,Some(kind))?
    };
    self.expect(right,Kind::Scalar(kind))?;
    if kind==Scalar::Bool&&
      !matches!(operator.as_str(),"=="|"!="){
     return fail("tagged arithmetic and ordering require i64/u64");
    }
    let dest=self.reg(Kind::Scalar(if comparison{Scalar::Bool}else{kind}));
    let instruction=match operator.as_str(){
     "+"=>Op::Add{dest,left,right},
     "-"=>Op::Subtract{dest,left,right},
     "*"=>Op::Multiply{dest,left,right},
     "/"=>Op::Divide{dest,left,right},
     "%"=>Op::Remainder{dest,left,right},
     "<"=>Op::Less{dest,left,right},
     "<="=>Op::LessEqual{dest,left,right},
     ">"=>Op::Greater{dest,left,right},
     ">="=>Op::GreaterEqual{dest,left,right},
     "=="=>Op::Equal{dest,left,right},
     "!="=>Op::NotEqual{dest,left,right},
     _=>unreachable!(),
    };
    self.op(instruction);dest
   }
   _=>return fail("unsupported tagged scalar expression; no silent scalar fallback"),
  };
  if let Some(expected)=expected{
   self.expect(reg,Kind::Scalar(expected))?;
  }else if !matches!(self.kind(reg)?,Kind::Scalar(_)){
   return fail("tagged scalar expression produced a non-scalar value");
  }
  Ok(reg)
 }
 fn call_args(&mut self,expr:&Expr)->Result<(String,Signature,Vec<Reg>)>{
  let Expr::Call{callee,arguments}=expr else{
   return fail("native call must be an explicit direct call");
  };
  let Expr::Variable(name)=callee.as_ref() else{
   return fail("native calls must use direct function symbols");
  };
  if matches!(name.as_str(),"Some"|"None"|"Ok"|"Err"){
   return fail("variant constructor requires expected tagged type");
  }
  let sig=self.all.get(name).cloned().ok_or_else(||
   Error(format!("unknown native function: {name}"))
  )?;
  if sig.parameters.len()!=arguments.len(){
   return fail(format!("native function {name} argument count mismatch"));
  }
  let args=arguments.iter().zip(sig.parameters.iter())
   .map(|(expr,ty)|self.expr_as(expr,*ty))
   .collect::<Result<Vec<_>>>()?;
  Ok((name.clone(),sig,args))
 }
 fn call_value(&mut self,expr:&Expr)->Result<Reg>{
  let (name,sig,args)=self.call_args(expr)?;
  if sig.result==Kind::Unit{return fail("void call cannot be used as a value");}
  let dest=self.reg(sig.result);
  self.op(Op::Call{dest,name,args});
  Ok(dest)
 }
 fn call_unit(&mut self,expr:&Expr)->Result<()>{
  let (name,sig,args)=self.call_args(expr)?;
  if sig.result!=Kind::Unit{return fail("call_unit requires a void return type");}
  self.op(Op::CallUnit{name,args});
  Ok(())
 }
 fn call_sum(&mut self,expr:&Expr)->Result<Reg>{
  let reg=self.call_value(expr)?;
  if !matches!(self.kind(reg)?,Kind::Sum(_)){
   return fail("expected function returning Option/Result, got scalar");
  }
  Ok(reg)
 }
 fn make(&mut self,variant:Variant,payload:Option<Reg>,sum:Sum)->Result<Reg>{
  let kind=variant.payload(sum)
   .ok_or_else(||Error("invalid variant for sum family".into()))?;
  match (kind,payload){
   (Some(expected),Some(value))=>self.expect(value,Kind::Scalar(expected))?,
   (None,None)=>{},
   _=>return fail("tagged variant payload mismatch"),
  }
  let dest=self.reg(Kind::Sum(sum));
  self.op(Op::Make{dest,sum,variant,payload});Ok(dest)
 }
 /// Typed expression from a declared local, function argument or
 /// constructor. No dynamic coercion between distinct sum families.
 fn expr_as(&mut self,expr:&Expr,expected:Kind)->Result<Reg>{
  match expected{
   Kind::Scalar(t)=>self.scalar_expr(expr,Some(t)),
   Kind::Sum(sum)=>self.sum_expr(expr,sum),
   Kind::Unit=>fail("void has no SSA expression value"),
  }
 }
 fn sum_expr(&mut self,expr:&Expr,expected:Sum)->Result<Reg>{
  let reg=match expr{
   Expr::Group(inner)=>self.sum_expr(inner,expected)?,
   // A bare nullary constructor: `None` and `None()` denote the same
   // constant, so the argument list is optional here.
   Expr::Variable(name) if name=="None"=>
    self.make(Variant::None,None,expected)?,
   Expr::Variable(name)=>*self.locals.get(name).ok_or_else(||
    Error(format!("unbound tagged sum local: {name}"))
   )?,
   Expr::Call{callee,arguments}=>{
    if let Expr::Variable(name)=callee.as_ref(){
     let variant=match name.as_str(){
      "Some"=>Some(Variant::Some),"None"=>Some(Variant::None),
      "Ok"=>Some(Variant::Ok),"Err"=>Some(Variant::Err),
      _=>None
     };
     if let Some(variant)=variant{
      let payload_type=variant.payload(expected)
       .ok_or_else(||Error("constructor for wrong sum family".into()))?;
      let payload=match payload_type{
       Some(kind)=>{
        if arguments.len()!=1{return fail("variant requires one scalar payload");}
        Some(self.scalar_expr(&arguments[0],Some(kind))?)
       }
       None=>{
        if !arguments.is_empty(){return fail("None requires zero arguments");}
        None
       }
      };
      self.make(variant,payload,expected)?
     }else{
      self.call_sum(expr)?
     }
    }else{return fail("tagged native calls must be direct function names");}
   }
   _=>return fail("tagged sum expression must be a local, constructor or direct call")
  };
  self.expect(reg,Kind::Sum(expected))?;
  Ok(reg)
 }
 /// A ? operand can have a DIFFERENT success payload type than the
 /// enclosing function; only family and Result error type must match.
 /// Constructors are context-directed; locals and tagged calls carry
 /// their OWN independently checked type.
 fn operand_sum(&mut self,expr:&Expr)->Result<Reg>{
  match expr{
   Expr::Group(inner)=>self.operand_sum(inner),
   Expr::Variable(name)=>{
    let reg=*self.locals.get(name).ok_or_else(||
     Error(format!("unbound tagged ? local: {name}"))
    )?;
    if !matches!(self.kind(reg)?,Kind::Sum(_)){
     return fail("? requires a sum-typed local");
    }
    Ok(reg)
   }
   Expr::Call{callee,..}=>{
    if matches!(callee.as_ref(),Expr::Variable(name) if
      matches!(name.as_str(),"Some"|"None"|"Ok"|"Err")){
     match self.sig.result{
      Kind::Sum(sum)=>self.sum_expr(expr,sum),
      Kind::Scalar(_)|Kind::Unit=>fail("variant propagation requires a tagged return type"),
     }
    }else{
     self.call_sum(expr)
    }
   }
   _=>fail("? requires a tagged local, constructor or direct sum call")
  }
 }
 fn propagate(&mut self,operand:&Expr)->Result<Reg>{
  let source=self.operand_sum(operand)?;
  let Kind::Sum(inner)=self.kind(source)? else{
   return fail("? operand is not a tagged sum value");
  };
  let Kind::Sum(outer)=self.sig.result else{
   return fail("? is only valid inside a tagged-returning function");
  };
  if std::mem::discriminant(&inner)!=std::mem::discriminant(&outer)||
    inner.failure()!=outer.failure(){
   return fail("? must preserve Option/Result family and Result error kind");
  }
  let is_ok=self.reg(Kind::Scalar(Scalar::Bool));
  self.op(Op::IsTag{
   dest:is_ok,source,tag:inner.successful_tag()
  });
  let yes=self.block();
  let no=self.block();
  self.exit(Exit::Branch{cond:is_ok,yes,no})?;
  self.current=no;
  let failed=match inner{
   Sum::Option(_)=>self.make(Variant::None,None,outer)?,
   Sum::Result(_,e)=>{
    let error=self.reg(Kind::Scalar(e));
    self.op(Op::Payload{dest:error,source,variant:Variant::Err});
    self.make(Variant::Err,Some(error),outer)?
   }
  };
  self.exit(Exit::Return(failed))?;
  self.current=yes;
  let success=self.reg(Kind::Scalar(inner.success()));
  self.op(Op::Payload{
   dest:success,source,variant:match inner{
    Sum::Option(_)=>Variant::Some,Sum::Result(_,_)=>Variant::Ok
   }
  });
  Ok(success)
 }
 /// Lower finite scalar match to explicit forward-only branches.
 /// The final pattern may be wildcard, or the second side of an
 /// exhaustive boolean {false,true} pair. No branch-local binding
 /// survives the join, so no uninitialized SSA register is invented.
 fn match_arms(&mut self,scrutinee:&Expr,arms:&[MatchArm])->Result<()>{
  if arms.is_empty(){return fail("tagged match cannot be empty");}
  // Resolve sum-typed sources without inventing a contextual constructor
  // type; an unannotated constructor is ambiguous and must be rejected.
  let source=self.match_source(scrutinee)?;
  self.match_from_reg(source,arms)
 }
 fn match_source(&mut self,scrutinee:&Expr)->Result<Reg>{
  match scrutinee{
   Expr::Group(inner)=>self.match_source(inner),
   Expr::Variable(name)=>self.locals.get(name).copied().ok_or_else(||
    Error(format!("unbound match scrutinee {name}"))),
   Expr::Call{callee,..} if matches!(callee.as_ref(),
      Expr::Variable(name) if matches!(
       name.as_str(),"Some"|"None"|"Ok"|"Err"
      ))=>{
    // A direct constructor has no independently declared sum type.
    // The enclosing return type may provide context only for the
    // same Option/Result family; do not silently invent a generic ADT.
    let Kind::Sum(sum)=self.sig.result else{
     return fail("matching a sum constructor requires a tagged context");
    };
    self.sum_expr(scrutinee,sum)
   }
   Expr::Call{..}=>self.call_value(scrutinee),
   _=>self.scalar_expr(scrutinee,None),
  }
 }
 fn match_from_reg(&mut self,source:Reg,arms:&[MatchArm])->Result<()>{
  let source_kind=self.kind(source)?;
  let mut booleans=HashSet::new();
  let mut integers=HashSet::new();
  let mut wide_integers=HashSet::new();
  let mut variants=HashSet::new();
  let mut wildcard=false;
  for (index,arm) in arms.iter().enumerate(){
   match &arm.pattern{
    Pattern::Wildcard=>{
     if index+1!=arms.len(){return fail("wildcard must be the final match arm");}
     wildcard=true;
    }
    Pattern::Atom(_)=>return fail("atom pattern requires recursive value MIR"),
    Pattern::Bool(value)=>{
     if source_kind!=Kind::Scalar(Scalar::Bool){
      return fail("boolean match pattern requires bool");
     }
     if !booleans.insert(*value){return fail("duplicate boolean pattern");}
    }
    Pattern::Integer(value)=>{
     if !matches!(source_kind,Kind::Scalar(Scalar::I64|Scalar::U64))||
      matches!(source_kind,Kind::Scalar(Scalar::U64))&&*value<0{
      return fail("integer pattern requires compatible integer scrutinee");
     }
     if !integers.insert(*value){return fail("duplicate integer pattern");}
    }
    Pattern::UnsignedInteger(value)=>{
     if source_kind!=Kind::Scalar(Scalar::U64){
      return fail("wide unsigned integer match pattern requires u64");
     }
     if !wide_integers.insert(*value){
      return fail("duplicate wide unsigned match pattern");
     }
    }
    Pattern::Variant{name,binding}=>{
     let Kind::Sum(sum)=source_kind else{
      return fail("variant pattern requires Option/Result scrutinee");
     };
     let variant=Self::match_variant(name)?;
     let payload=variant.payload(sum).ok_or_else(||
      Error("variant pattern for wrong sum family".into()))?;
     if payload.is_some()!=binding.is_some(){
      return fail("variant pattern payload binding arity mismatch");
     }
     if !variants.insert(variant.tag(sum).expect("checked")){
      return fail("duplicate sum variant pattern");
     }
    }
   }
  }
  let exhaustive=match source_kind{
   Kind::Scalar(Scalar::Bool)=>booleans.len()==2,
   Kind::Scalar(_)|Kind::Unit=>false,
   Kind::Sum(_)=>variants.len()==2,
  };
  if wildcard&&exhaustive{return fail("unreachable wildcard after exhaustive match");}
  if !wildcard&&!exhaustive{return fail("nonexhaustive tagged match");}
  let outer=self.locals.clone();
  // Each live arm contributes its own register environment to the
  // eventual merge. Returning arms contribute no outgoing edge.
  let mut open=Vec::<(Block,HashMap<String,Reg>)>::new();
  for (index,arm) in arms.iter().enumerate(){
   let final_arm=index+1==arms.len();
   let rest=if final_arm{None}else{
    let condition=match &arm.pattern{
     Pattern::Bool(value)=>{
      let probe=self.reg(Kind::Scalar(Scalar::Bool));
      self.op(Op::ConstBool{dest:probe,value:*value});
      let cond=self.reg(Kind::Scalar(Scalar::Bool));
      self.op(Op::Equal{dest:cond,left:source,right:probe});
      cond
     }
     Pattern::Integer(value)=>{
      let Kind::Scalar(ty)=source_kind else{unreachable!()};
      let probe=self.literal(*value,ty)?;
      let cond=self.reg(Kind::Scalar(Scalar::Bool));
      self.op(Op::Equal{dest:cond,left:source,right:probe});
      cond
     }
     Pattern::UnsignedInteger(value)=>{
      let probe=self.reg(Kind::Scalar(Scalar::U64));
      self.op(Op::ConstU64{dest:probe,value:*value});
      let cond=self.reg(Kind::Scalar(Scalar::Bool));
      self.op(Op::Equal{dest:cond,left:source,right:probe});
      cond
     }
     Pattern::Variant{name,..}=>{
      let Kind::Sum(sum)=source_kind else{unreachable!()};
      let variant=Self::match_variant(name)?;
      let cond=self.reg(Kind::Scalar(Scalar::Bool));
      self.op(Op::IsTag{dest:cond,source,
       tag:variant.tag(sum).expect("validated")});
      cond
     }
     Pattern::Wildcard=>return fail("wildcard must be final"),
     Pattern::Atom(_)=>return fail("atom pattern requires recursive value MIR"),
    };
    let yes=self.block();
    let no=self.block();
    self.exit(Exit::Branch{cond:condition,yes,no})?;
    self.current=yes;
    Some(no)
   };
   self.locals=outer.clone();
   if let Pattern::Variant{name,binding:Some(binding)}=&arm.pattern{
    // '_' is a discard pattern, not a binding or an unnecessary
    // native aggregate payload extraction.
    if binding!="_"{
     if self.locals.contains_key(binding){
      return fail("variant payload binding shadows an existing local");
     }
     let Kind::Sum(sum)=source_kind else{unreachable!()};
     let variant=Self::match_variant(name)?;
     let payload_kind=variant.payload(sum)
      .expect("validated sum family").expect("validated payload");
     let extracted=self.reg(Kind::Scalar(payload_kind));
     self.op(Op::Payload{dest:extracted,source,variant});
     self.locals.insert(binding.clone(),extracted);
    }
   }
   self.statements(&arm.body)?;
   if self.blocks[self.current.0].exit.is_none(){
    open.push((self.current,self.locals.clone()));
   }
   if let Some(no)=rest{self.current=no;}
  }
  self.locals=outer.clone();
  if open.is_empty(){return Ok(());}
  let join=self.block();
  for (predecessor,_) in &open{
   self.current = *predecessor;
   self.exit(Exit::Jump(join))?;
  }
  self.current=join;
  // HashMap iteration order is deliberately randomized. Emit Phi nodes
  // in stable lexical-name order to keep native compilation reproducible.
  let mut names=outer.keys().collect::<Vec<_>>();
  names.sort_unstable();
  for name in names{
   let original=&outer[name];
   let incoming=open.iter().map(|(block,locals)|(
    *block,*locals.get(name).unwrap_or(original)
   )).collect::<Vec<_>>();
   let first=incoming[0].1;
   let merged=if incoming.iter().all(|(_,value)|*value==first){
    first
   }else{
    let expected=self.kind(*original)?;
    for (_,source) in &incoming{self.expect(*source,expected)?;}
    let dest=self.reg(expected);
    self.op(Op::Phi{dest,sources:incoming});
    dest
   };
   self.locals.insert(name.clone(),merged);
  }
  Ok(())
 }
 fn match_variant(name:&str)->Result<Variant>{
  match name{
   "Some"=>Ok(Variant::Some),"None"=>Ok(Variant::None),
   "Ok"=>Ok(Variant::Ok),"Err"=>Ok(Variant::Err),
   _=>fail("unknown sum variant pattern"),
  }
 }
 fn statements(&mut self,body:&[Statement])->Result<()>{
  self.statements_tail(body,false)
 }
 fn statements_tail(&mut self,body:&[Statement],tail_returns:bool)->Result<()>{
  let total=body.len();
  for (index,statement) in body.iter().enumerate(){
   if self.blocks[self.current.0].exit.is_some(){
    return fail("unreachable tagged statement");
   }
   // A trailing expression in a value-returning function is its
   // implicit return value.
   if tail_returns&&index+1==total&&self.sig.result!=Kind::Unit{
    if let Statement::Expr(expr)=statement{
     let result=self.expr_as(expr,self.sig.result)?;
     self.exit(Exit::Return(result))?;
     continue;
    }
   }
   match statement{
    Statement::Let{name,ty,value}=>{
     let ty=ty.as_ref().ok_or_else(||
      Error("tagged bootstrap requires explicit local types".into())
     )?;
     let kind=kind(ty)?;
     let value=self.expr_as(value,kind)?;
     if self.locals.insert(name.clone(),value).is_some(){
      return fail("duplicate tagged local binding");
     }
    }
    Statement::Expr(Expr::Binary{operator,left,right})
      if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
     let Expr::Variable(name)=left.as_ref() else{
      return fail("tagged assignment target must be a local variable");
     };
     let old=*self.locals.get(name).ok_or_else(||
      Error(format!("assignment to undeclared tagged local {name}"))
     )?;
     let expected=self.kind(old)?;
     let rhs=self.expr_as(right,expected)?;
     let updated=if operator=="="{rhs}else{
      if !matches!(expected,Kind::Scalar(Scalar::I64|Scalar::U64)){
       return fail("compound assignment requires an integer local");
      }
      let dest=self.reg(expected);
      let operation=match operator.as_str(){
       "+="=>Op::Add{dest,left:old,right:rhs},
       "-="=>Op::Subtract{dest,left:old,right:rhs},
       "*="=>Op::Multiply{dest,left:old,right:rhs},
       "/="=>Op::Divide{dest,left:old,right:rhs},
       "%="=>Op::Remainder{dest,left:old,right:rhs},
       _=>unreachable!(),
      };
      self.op(operation);
      dest
     };
     self.locals.insert(name.clone(),updated);
    }
    Statement::Expr(expr @ Expr::Call{callee,..})=>{
     let is_unit=matches!(callee.as_ref(),Expr::Variable(name)
      if self.all.get(name).is_some_and(|sig|sig.result==Kind::Unit));
     if is_unit{self.call_unit(expr)?;}else{self.call_value(expr)?;}
    }
    Statement::Expr(Expr::Unary{operator,operand}) if operator=="try"=>{
     // A standalone 'f()?;' propagates the failure side of the
     // current Option/Result function without binding success data.
     self.propagate(operand)?;
    }
    Statement::Return(Some(value))=>{
     let result=self.expr_as(value,self.sig.result)?;
     self.exit(Exit::Return(result))?;
    }
    Statement::Return(None)=>{
     if self.sig.result!=Kind::Unit{
      return fail("nonunit tagged function must return a value");
     }
     self.exit(Exit::ReturnUnit)?;
    }
    Statement::If{condition,then_body,else_body}=>{
     let cond=self.scalar_expr(condition,Some(Scalar::Bool))?;
     let yes=self.block();
     let no=self.block();
     self.exit(Exit::Branch{cond,yes,no})?;
     // Preserve only bindings that existed before this lexical
     // branch. For a value updated along both live predecessors,
     // create a genuine SSA Phi instead of silently restoring the
     // pre-branch register and losing the assignment.
     let outer=self.locals.clone();
     self.current=yes;
     self.statements(then_body)?;
     let yes_end=self.current;
     let yes_open=self.blocks[yes_end.0].exit.is_none();
     let yes_locals=self.locals.clone();
     self.current=no;
     self.locals=outer.clone();
     self.statements(else_body)?;
     let no_end=self.current;
     let no_open=self.blocks[no_end.0].exit.is_none();
     let no_locals=self.locals.clone();
     self.locals=outer.clone();
     if yes_open||no_open{
      let join=self.block();
      if yes_open{
       self.current=yes_end;
       self.exit(Exit::Jump(join))?;
      }
      if no_open{
       self.current=no_end;
       self.exit(Exit::Jump(join))?;
      }
      self.current=join;
      let mut names=outer.keys().collect::<Vec<_>>();
      names.sort_unstable();
      for name in names{
       let original=&outer[name];
       let yes_value=*yes_locals.get(name).unwrap_or(original);
       let no_value=*no_locals.get(name).unwrap_or(original);
       let merged=match (yes_open,no_open){
        (true,true) if yes_value!=no_value=>{
         let expected=self.kind(*original)?;
         self.expect(yes_value,expected)?;
         self.expect(no_value,expected)?;
         let dest=self.reg(expected);
         self.op(Op::Phi{dest,sources:vec![
          (yes_end,yes_value),(no_end,no_value),
         ]});
         dest
        }
        (true,_)=>yes_value,
        (_,true)=>no_value,
        (false,false)=>unreachable!(),
       };
       self.locals.insert(name.clone(),merged);
      }
     }else{
      // Both arms terminate; retaining an already terminated
      // current block causes any trailing statement to be rejected.
      self.current=no_end;
     }
    }
    Statement::Break|Statement::Continue=>{
     let frame=self.loops.last().ok_or_else(||
      Error("break/continue outside while loop".into())
     )?;
     let is_break=matches!(statement,Statement::Break);
     let target=if is_break{frame.exit}else{frame.header};
     let predecessor=self.current;
     let locals=self.locals.clone();
     self.exit(Exit::Jump(target))?;
     let frame=self.loops.last_mut().expect("frame kept");
     if is_break{
      frame.break_edges.push((predecessor,locals));
     }else{
      frame.continue_edges.push((predecessor,locals));
     }
    }
    Statement::While{condition,body}=>{
     // Introduce a header Phi for each preexisting local. The initial
     // edge supplies its pre-loop value; an optional backedge supplies
     // the body's final version. These SSA registers are also visible
     // when evaluating a condition containing a nested short circuit.
     let preheader=self.current;
     let outer=self.locals.clone();
     let header=self.block();
     self.exit(Exit::Jump(header))?;
     let mut names=outer.keys().cloned().collect::<Vec<_>>();
     names.sort_unstable();
     let mut header_phis=Vec::with_capacity(names.len());
     self.current=header;
     for name in names{
      let incoming=outer[&name];
      let kind=self.kind(incoming)?;
      let dest=self.reg(kind);
      self.op(Op::Phi{dest,sources:vec![(preheader,incoming)]});
      self.locals.insert(name.clone(),dest);
      header_phis.push((name,dest));
     }
     // The condition can produce extra CFG blocks (&&, ||, ?), so
     // its actual branching terminator is not necessarily the header.
     let condition_value=self.scalar_expr(condition,Some(Scalar::Bool))?;
     let body_start=self.block();
     let after_loop=self.block();
     self.exit(Exit::Branch{
      cond:condition_value,yes:body_start,no:after_loop
     })?;
     let condition_end=self.current;
     let header_locals=self.locals.clone();
     self.loops.push(LoopFrame{
      header,exit:after_loop,header_phis:header_phis.clone(),
      break_edges:Vec::new(),continue_edges:Vec::new(),
     });
     self.current=body_start;
     self.statements(body)?;
     if self.blocks[self.current.0].exit.is_none(){
      // Ordinary body fallthrough is equivalent to an implicit
      // continue; it supplies exactly one loop backedge.
      let last=self.current;
      let values=self.locals.clone();
      self.exit(Exit::Jump(header))?;
      self.loops.last_mut().expect("while frame")
       .continue_edges.push((last,values));
     }
     let frame=self.loops.pop().expect("while frame balanced");
     for (name,dest) in &frame.header_phis{
      let phi=self.blocks[header.0].operations.iter_mut()
       .find(|op|matches!(op,Op::Phi{dest:current,..} if *current==*dest))
       .expect("loop header Phi exists");
      let Op::Phi{sources,..}=phi else{unreachable!()};
      for (pred,locals) in &frame.continue_edges{
       sources.push((*pred,*locals.get(name)
        .expect("continue contains loop header binding")));
      }
     }
     self.current=after_loop;
     // Every break edge contributes to the exit Phi; the condition
     // false edge contributes the header's latest loop-carried value.
     let mut incoming=vec![(condition_end,header_locals.clone())];
     incoming.extend(frame.break_edges);
     self.locals=header_locals.clone();
     let mut names=header_locals.keys().cloned().collect::<Vec<_>>();
     names.sort_unstable();
     for name in names{
      let sources=incoming.iter().map(|(pred,locals)|{
       (*pred,*locals.get(&name)
        .expect("break preserves enclosing loop variables"))
      }).collect::<Vec<_>>();
      let initial=sources[0].1;
      let value=if sources.iter().all(|(_,reg)|*reg==initial){
       initial
      }else{
       let kind=self.kind(initial)?;
       for (_,reg) in &sources{self.expect(*reg,kind)?;}
       let dest=self.reg(kind);
       self.op(Op::Phi{dest,sources});
       dest
      };
      self.locals.insert(name,value);
     }
    }
    Statement::Match{scrutinee,arms}=>{
     self.match_arms(scrutinee,arms)?;
    }
    Statement::For{..}=>return fail("for traversal requires the recursive-value MIR profile"),
    Statement::Block(inner)=>{
     let outer=self.locals.clone();
     self.statements(inner)?;
     // Lexically introduced names disappear, but assignments to an
     // already-visible mutable name MUST survive the block boundary.
     let after=self.locals.clone();
     self.locals=outer.into_iter().map(|(name,old)|{
      let value=*after.get(&name).unwrap_or(&old);
      (name,value)
     }).collect();
    }
    _=>return fail("tagged MIR operation not implemented for this syntax"),
   }
  }
  Ok(())
 }
}
pub fn lower(program:&Program)->Result<Vec<FunctionMir>>{
 // The Tagged MIR frontend consumes concrete functions only.
 // Expand reachable generic calls first, including shallow Option<T>
 // / Result<T,E> signatures, then validate their native ABI.
 let has_templates=program.items.iter().any(|item|matches!(item,
  Item::Function(f) if !f.type_params.is_empty()
 ));
 // CLI/project entrypoints already specialize before reaching MIR.
 // Re-specializing a concrete image would incorrectly reject the
 // reserved __cel_mono_* names emitted by that first pass.
 let specialized=if has_templates||crate::monomorphize::nominal::needed(program){
  Some(super::monomorphize::specialize(program)
   .map_err(|e|Error(format!("generic specialization: {}",e.0)))?)
 }else{
  celc_parser::local_infer::normalize_program(program)
 };
 let program=specialized.as_ref().unwrap_or(program);
 let dce=celc_parser::dead_bindings::eliminate_program(program);
 let program=dce.as_ref().unwrap_or(program);
 let sigs=signatures(program)?;
 let mut result=Vec::new();
 for item in &program.items{
  let Item::Function(f)=item else{unreachable!()};
  let signature=sigs.get(&f.name).expect("indexed").clone();
  let mut builder=Lower{
   sig:signature.clone(),all:&sigs,
   kinds:Vec::new(),
   blocks:vec![BasicBlock{operations:Vec::new(),exit:None}],
   current:Block(0),locals:HashMap::new(),parameters:Vec::new(),
   loops:Vec::new(),
  };
  for (param,kind) in f.params.iter().zip(signature.parameters.iter()){
   let reg=builder.reg(*kind);
   if builder.locals.insert(param.name.clone(),reg).is_some(){
    return fail("duplicate tagged function parameter");
   }
   builder.parameters.push(reg);
  }
  builder.statements_tail(&f.body,true)?;
  if signature.result==Kind::Unit &&
     builder.blocks[builder.current.0].exit.is_none(){
   builder.exit(Exit::ReturnUnit)?;
  }
  if builder.blocks.iter().any(|b|b.exit.is_none()){
   return fail("tagged MIR requires explicit return on every path");
  }
  let function=FunctionMir{
   name:f.name.clone(),signature,kinds:builder.kinds,
   blocks:builder.blocks,parameters:builder.parameters
  };
  verify(&function,&sigs)?;
  result.push(function);
 }
 Ok(result)
}
/// SSA structural verification: every register is written once and
/// each ordinary use is dominated by its definition. Phi operands
/// must dominate the corresponding predecessor edge, including
/// loop backedges and nested propagation early returns.
/// Validate acyclic AND cyclic SSA using dominance. A loop-header
/// Phi may reference a register defined in a later-numbered backedge
/// block, so forward-only available-register simulation is insufficient.
/// First index all definitions, then prove use/edge dominance over the
/// actual reachable CFG. A register is defined exactly once.
fn verify_ssa(function:&FunctionMir)->Result<()>{
 let len=function.blocks.len();
 if len==0{return fail("tagged CFG requires an entry block");}
 let mut predecessors=vec![Vec::<usize>::new();len];
 let mut successors=vec![Vec::<usize>::new();len];
 for (index,block) in function.blocks.iter().enumerate(){
  let exit=block.exit.as_ref().ok_or_else(||
   Error("unterminated tagged CFG in SSA verification".into())
  )?;
  let destinations:Vec<usize>=match exit{
   Exit::Return(_)|Exit::ReturnUnit=>Vec::new(),
   Exit::Jump(target)=>vec![target.0],
   Exit::Branch{yes,no,..}=>{
    if yes==no{return fail("duplicate tagged CFG branch target");}
    vec![yes.0,no.0]
   }
  };
  for target in destinations{
   if target>=len{return fail("tagged CFG successor out of bounds");}
   predecessors[target].push(index);
   successors[index].push(target);
  }
 }
 let mut reachable=vec![false;len];
 let mut work=vec![0usize];
 reachable[0]=true;
 while let Some(index)=work.pop(){
  for &target in &successors[index]{
   if !reachable[target]{
    reachable[target]=true;
    work.push(target);
   }
  }
 }
 if let Some(unreachable)=reachable.iter().position(|r|!*r){
  return fail(format!("unreachable tagged CFG block {unreachable}"));
 }
 // Classic iterative block dominance; backedges converge to a fixed
 // point rather than depending on source block ordering.
 let all=(0..len).collect::<HashSet<usize>>();
 let mut dominates=vec![all.clone();len];
 dominates[0]=HashSet::from([0]);
 loop{
  let mut changed=false;
  for index in 1..len{
   let Some((&first,rest))=predecessors[index].split_first() else{
    return fail("nonentry tagged block has no predecessor");
   };
   let mut next=dominates[first].clone();
   for &pred in rest{next.retain(|v|dominates[pred].contains(v));}
   next.insert(index);
   if next!=dominates[index]{dominates[index]=next;changed=true;}
  }
  if !changed{break;}
 }
 if function.parameters.len()!=function.signature.parameters.len(){
  return fail("tagged parameter register count mismatch");
 }
 // Register -> defining (block, operation index); None operation
 // index means a formal parameter defined before entry instruction 0.
 let mut definitions=vec![None::<(usize,Option<usize>)>;function.kinds.len()];
 for (reg,kind) in function.parameters.iter()
  .zip(function.signature.parameters.iter()){
  if function.kinds.get(reg.0)!=Some(kind)||
     definitions.get(reg.0).is_none()||
     definitions[reg.0].replace((0,None)).is_some(){
   return fail("invalid or duplicate tagged parameter definition");
  }
 }
 // Index all definitions BEFORE verifying uses, since a loop-backedge
 // register naturally appears AFTER its header Phi in block ordering.
 for (block_index,block) in function.blocks.iter().enumerate(){
  let mut seen_non_phi=false;
  for (pos,op) in block.operations.iter().enumerate(){
   let dest=match op{
    Op::ConstI64{dest,..}|Op::ConstU64{dest,..}|
    Op::ConstBool{dest,..}|Op::Add{dest,..}|
    Op::Subtract{dest,..}|Op::Multiply{dest,..}|
    Op::Divide{dest,..}|Op::Remainder{dest,..}|
    Op::Less{dest,..}|Op::LessEqual{dest,..}|
    Op::Greater{dest,..}|Op::GreaterEqual{dest,..}|
    Op::Equal{dest,..}|Op::NotEqual{dest,..}|
    Op::Neg{dest,..}|Op::Not{dest,..}|
    Op::Call{dest,..}|Op::Make{dest,..}|
    Op::IsTag{dest,..}|Op::Payload{dest,..}|
    Op::Phi{dest,..}=>Some(*dest),
    Op::CallUnit{..}=>None,
   };
   if let Op::Phi{sources,..}=op{
    if block_index==0||seen_non_phi||
       sources.len()!=predecessors[block_index].len(){
     return fail("tagged Phi must lead a join and cover every predecessor");
    }
    let mut incoming=HashSet::new();
    if sources.iter().any(|(pred,_)|
       !incoming.insert(pred.0)||
       !predecessors[block_index].contains(&pred.0)){
     return fail("tagged Phi has duplicate or nonexistent incoming edge");
    }
   }else{seen_non_phi=true;}
   let Some(dest)=dest else{continue;};
   let Some(slot)=definitions.get_mut(dest.0) else{
    return fail("tagged definition register out of bounds");
   };
   if slot.replace((block_index,Some(pos))).is_some(){
    return fail("duplicate tagged SSA register definition");
   }
  }
 }
 if definitions.iter().any(Option::is_none){
  return fail("tagged MIR declares registers without definitions");
 }
 // A source used on a Phi edge must dominate the PREDECESSOR block,
 // not the Phi's own block. This distinction is mandatory for loops.
 let available=|reg:Reg,block:usize,position:Option<usize>|->bool{
  let Some(Some((def_block,def_pos)))=definitions.get(reg.0) else{
   return false;
  };
  if def_block==&block{
   match (*def_pos,position){
    (None,_)=>true,
    (Some(defined),Some(used))=>defined<used,
    (Some(_),None)=>true, // predecessor terminator / Phi edge
   }
  }else{
   dominates[block].contains(def_block)
  }
 };
 for (index,block) in function.blocks.iter().enumerate(){
  for (position,op) in block.operations.iter().enumerate(){
   if let Op::Phi{sources,..}=op{
    for (pred,source) in sources{
     if !available(*source,pred.0,None){
      return fail("tagged Phi incoming register does not dominate predecessor");
     }
    }
    continue;
   }
   let uses:Vec<Reg>=match op{
    Op::ConstI64{..}|Op::ConstU64{..}|Op::ConstBool{..}=>vec![],
    Op::Add{left,right,..}|Op::Subtract{left,right,..}|
    Op::Multiply{left,right,..}|Op::Divide{left,right,..}|
    Op::Remainder{left,right,..}|Op::Less{left,right,..}|
    Op::LessEqual{left,right,..}|Op::Greater{left,right,..}|
    Op::GreaterEqual{left,right,..}|Op::Equal{left,right,..}|
    Op::NotEqual{left,right,..}=>vec![*left,*right],
    Op::Neg{value,..}|Op::Not{value,..}=>vec![*value],
    Op::Call{args,..}|Op::CallUnit{args,..}=>args.clone(),
    Op::Make{payload,..}=>payload.iter().copied().collect(),
    Op::IsTag{source,..}|Op::Payload{source,..}=>vec![*source],
    Op::Phi{..}=>unreachable!(),
   };
   if uses.iter().any(|reg|!available(*reg,index,Some(position))){
    return fail(format!(
     "tagged register used without dominance in block {index}"
    ));
   }
  }
  let exit=block.exit.as_ref().expect("validated CFG terminator");
  let required=match exit{
   Exit::Return(value)=>Some(*value),
   Exit::Branch{cond,..}=>Some(*cond),
   Exit::Jump(_)|Exit::ReturnUnit=>None,
  };
  if required.is_some_and(|reg|!available(reg,index,None)){
   return fail("tagged terminator uses register without dominance");
  }
 }
 Ok(())
}
/// A payload extract must be dominated by proof of the exact variant
/// tag. Syntax lowering already creates tag branches, but this verifier
/// also protects LLVM from forged MIR and future unsafe optimization passes.
///
/// Tagged CFG may have backedges. Propagate known (sum register -> tag)
/// facts to a fixed point and intersect them at joins. The false
/// edge of an IsTag test proves the complementary tag because native
/// Option/Result in this profile have exactly two validated tags.
/// Must-tag dataflow across forward edges AND loop backedges.
/// Facts are intersected across incoming edges; an unproven tag is
/// NEVER inferred from only a single iteration's value. We reach a
/// fixed point before allowing any payload extraction.
fn verify_payload_tags(function:&FunctionMir)->Result<()>{
 let blocks=function.blocks.len();
 let mut tests=HashMap::<Reg,(Reg,u8)>::new();
 for block in &function.blocks{
  for operation in &block.operations{
   if let Op::IsTag{dest,source,tag}=operation{
    tests.insert(*dest,(*source,*tag));
   }
  }
 }
 type Facts=HashMap<Reg,u8>;
 // One entry per outgoing CFG edge. Two branches can carry distinct
 // facts, and both must participate in an eventual intersection.
 let mut outgoing=vec![Vec::<(usize,Facts)>::new();blocks];
 // The old intersection scanned EVERY outgoing CFG edge for EVERY
 // destination on EVERY fixed-point pass (quadratic in block count).
 // SSA verification already guarantees that successors are in range;
 // pre-index incoming predecessor blocks once instead.
 let mut incoming_predecessors=vec![Vec::<usize>::new();blocks];
 for (index,block) in function.blocks.iter().enumerate(){
  match block.exit.as_ref().ok_or_else(||
   Error("unterminated tagged CFG in payload verifier".into())
  )?{
   Exit::Return(_)|Exit::ReturnUnit=>{},
   Exit::Jump(target)=>incoming_predecessors[target.0].push(index),
   Exit::Branch{yes,no,..}=>{
    incoming_predecessors[yes.0].push(index);
    incoming_predecessors[no.0].push(index);
   }
  }
 }
 let intersection=|dest:usize,edges:&[Vec<(usize,Facts)>]|->Facts{
  let mut incoming=incoming_predecessors[dest].iter()
   .filter_map(|&pred|edges[pred].iter()
    .find(|(target,_)|*target==dest).map(|(_,facts)|facts));
  let Some(first)=incoming.next() else{return Facts::new()};
  let mut common=first.clone();
  for facts in incoming{
   common.retain(|source,tag|facts.get(source)==Some(tag));
  }
  common
 };
 // A sum-valued Phi may inherit a proven variant only when EVERY
 // real incoming edge proves the same tag for its own source register.
 // Looking up a predecessor's block-wide facts is insufficient: the
 // CFG may split into distinct successor edges with different proofs.
 let phi_tag=|dest:usize,sources:&[(Block,Reg)],
  edges:&[Vec<(usize,Facts)>]|->Option<u8>{
  let mut common=None;
  for (pred,source) in sources{
   let incoming=edges.get(pred.0)?.iter()
    .find(|(target,_)|*target==dest)?.1.get(source).copied()?;
   if common.is_some_and(|previous|previous!=incoming){
    return None;
   }
   common=Some(incoming);
  }
  common
 };
 // Dataflow starts with zero trusted facts and may only admit facts
 // consistent across all observed incoming paths. A bounded iteration
 // count protects compiler availability from pathological user CFGs.
 let max_passes=blocks.saturating_mul(function.kinds.len().saturating_add(2))
  .saturating_add(2);
 let mut converged=false;
 for _ in 0..max_passes{
  let mut next=vec![Vec::<(usize,Facts)>::new();blocks];
  for (index,block) in function.blocks.iter().enumerate(){
   let mut known=if index==0{
    Facts::new()
   }else{
    intersection(index,&outgoing)
   };
   for operation in &block.operations{
    match operation{
     Op::Make{dest,sum,variant,..}=>{
      let tag=variant.tag(*sum).ok_or_else(||
       Error("invalid constructed variant tag".into()))?;
      known.insert(*dest,tag);
     }
     Op::Phi{dest,sources} if matches!(
      function.kinds.get(dest.0),Some(Kind::Sum(_))
     )=>{
      if let Some(tag)=phi_tag(index,sources,&outgoing){
       known.insert(*dest,tag);
      }
     }
     _=>{}
    }
   }
   match block.exit.as_ref().ok_or_else(||
    Error("unterminated tagged CFG in payload verifier".into())
   )?{
    Exit::Return(_)|Exit::ReturnUnit=>{},
    Exit::Jump(dest)=>next[index].push((dest.0,known)),
    Exit::Branch{cond,yes,no}=>{
     if let Some(&(source,tag))=tests.get(cond){
      let mut yes_facts=known.clone();
      yes_facts.insert(source,tag);
      let mut no_facts=known;
      no_facts.insert(source,1-tag);
      next[index].push((yes.0,yes_facts));
      next[index].push((no.0,no_facts));
     }else{
      next[index].push((yes.0,known.clone()));
      next[index].push((no.0,known));
     }
    }
   }
  }
  if next==outgoing{
   converged=true;
   break;
  }
  outgoing=next;
 }
 if !converged{
  return fail("tagged payload tag proof did not converge");
 }
 for (index,block) in function.blocks.iter().enumerate(){
  let mut known=if index==0{
   Facts::new()
  }else{
   intersection(index,&outgoing)
  };
  for operation in &block.operations{
   match operation{
    Op::Make{dest,sum,variant,..}=>{
     let tag=variant.tag(*sum).ok_or_else(||
      Error("invalid constructed variant tag".into()))?;
     known.insert(*dest,tag);
    }
    Op::Phi{dest,sources} if matches!(
     function.kinds.get(dest.0),Some(Kind::Sum(_))
    )=>{
     if let Some(tag)=phi_tag(index,sources,&outgoing){
      known.insert(*dest,tag);
     }
    }
    Op::Payload{source,variant,..}=>{
     let Some(Kind::Sum(sum))=function.kinds.get(source.0) else{
      return fail("payload proof references a non-sum value");
     };
     let expected=variant.tag(*sum).ok_or_else(||
      Error("payload proof has wrong variant family".into()))?;
     if known.get(source)!=Some(&expected){
      return fail("tagged payload extraction lacks all-path tag proof");
     }
    }
    _=>{}
   }
  }
 }
 Ok(())
}
/// Bounds, scalar kinds, aggregate tags and SSA dominance before
/// native LLVM emission.
pub fn verify(function:&FunctionMir,signatures:&HashMap<String,Signature>)->Result<()>{
 // The public symbol table and definition must agree before any
 // call or native LLVM declaration can trust this function's ABI.
 // A standalone MIR verifier must not silently accept a definition
 // under an absent or stale external signature.
 if signatures.get(&function.name)!=Some(&function.signature){
  return fail("tagged function definition disagrees with symbol signature");
 }
 if function.blocks.is_empty(){
  return fail("invalid tagged MIR size");
 }
 let kind=|r:Reg|function.kinds.get(r.0).copied()
  .ok_or_else(||Error("bad tagged register".into()));
 if function.kinds.contains(&Kind::Unit){
  return fail("void cannot occupy a tagged SSA register");
 }
 for (i,block) in function.blocks.iter().enumerate(){
  let exit=block.exit.as_ref().ok_or_else(||
   Error(format!("unterminated tagged block {i}"))
  )?;
  match exit{
   Exit::Return(reg) if function.signature.result==Kind::Unit||
     kind(*reg)?!=function.signature.result=>
    return fail("wrong tagged return kind"),
   Exit::ReturnUnit if function.signature.result!=Kind::Unit=>
    return fail("nonunit function returned without a value"),
   Exit::Branch{cond,yes,no}=>{
    if kind(*cond)?!=Kind::Scalar(Scalar::Bool)||
       yes.0>=function.blocks.len()||no.0>=function.blocks.len(){
     return fail("invalid tagged branch");
    }
   }
   Exit::Jump(target) if target.0>=function.blocks.len()=>
    return fail("invalid tagged jump"),
   _=>{},
  }
  for op in &block.operations{
   match op{
    Op::ConstI64{dest,..} if kind(*dest)?!=Kind::Scalar(Scalar::I64)=>
     return fail("bad tagged i64 literal"),
    Op::ConstU64{dest,..} if kind(*dest)?!=Kind::Scalar(Scalar::U64)=>
     return fail("bad tagged u64 literal"),
    Op::ConstBool{dest,..} if kind(*dest)?!=Kind::Scalar(Scalar::Bool)=>
     return fail("bad tagged bool literal"),
    Op::Add{dest,left,right}|Op::Subtract{dest,left,right}|
    Op::Multiply{dest,left,right}|Op::Divide{dest,left,right}|
    Op::Remainder{dest,left,right}=>{
     let ty=kind(*dest)?;
     if !matches!(ty,Kind::Scalar(Scalar::I64|Scalar::U64))||
        kind(*left)?!=ty||kind(*right)?!=ty{
      return fail("invalid tagged integer arithmetic");
     }
    }
    Op::Less{dest,left,right}|Op::LessEqual{dest,left,right}|
    Op::Greater{dest,left,right}|Op::GreaterEqual{dest,left,right}=>{
     let ty=kind(*left)?;
     if kind(*dest)?!=Kind::Scalar(Scalar::Bool)||
        !matches!(ty,Kind::Scalar(Scalar::I64|Scalar::U64))||
        kind(*right)?!=ty{
      return fail("invalid tagged integer ordering");
     }
    }
    Op::Equal{dest,left,right}|Op::NotEqual{dest,left,right}=>{
     let ty=kind(*left)?;
     if kind(*dest)?!=Kind::Scalar(Scalar::Bool)||
        !matches!(ty,Kind::Scalar(_))||kind(*right)?!=ty{
      return fail("invalid tagged scalar comparison");
     }
    }
    Op::Neg{dest,value}=>{
     if kind(*dest)?!=Kind::Scalar(Scalar::I64)||
        kind(*value)?!=Kind::Scalar(Scalar::I64){
      return fail("invalid tagged negate");
     }
    }
    Op::Not{dest,value}=>{
     if kind(*dest)?!=Kind::Scalar(Scalar::Bool)||
        kind(*value)?!=Kind::Scalar(Scalar::Bool){
      return fail("invalid tagged logical not");
     }
    }
    Op::CallUnit{name,args}=>{
     let sig=signatures.get(name).ok_or_else(||
      Error("unknown tagged void MIR callee".into())
     )?;
     if sig.result!=Kind::Unit||args.len()!=sig.parameters.len(){
      return fail("tagged void call signature mismatch");
     }
     for (arg,expected) in args.iter().zip(sig.parameters.iter()){
      if kind(*arg)?!=*expected{
       return fail("tagged void call argument mismatch");
      }
     }
    }
    Op::Call{dest,name,args}=>{
     let sig=signatures.get(name).ok_or_else(||
      Error("unknown tagged MIR callee".into())
     )?;
     if sig.result==Kind::Unit||args.len()!=sig.parameters.len()||
        kind(*dest)?!=sig.result{
      return fail("tagged MIR call signature mismatch");
     }
     for (arg,expected) in args.iter().zip(sig.parameters.iter()){
      if kind(*arg)?!=*expected{
       return fail("tagged MIR call argument mismatch");
      }
     }
    }
    Op::Make{dest,sum,variant,payload}=>{
     if kind(*dest)?!=Kind::Sum(*sum){
      return fail("invalid tagged variant destination");
     }
     let expected=variant.payload(*sum).ok_or_else(||
      Error("invalid tagged variant family".into())
     )?;
     match (expected,payload){
      (Some(s),Some(r)) if kind(*r)?==Kind::Scalar(s)=>{},
      (None,None)=>{},
      _=>return fail("invalid tagged variant payload"),
     }
    }
    Op::Phi{dest,sources}=>{
     if sources.is_empty(){return fail("empty tagged Phi");}
     let target=kind(*dest)?;
     for (_,source) in sources{
      if kind(*source)?!=target{
       return fail("tagged Phi incoming types do not match destination");
      }
     }
    }
    Op::IsTag{dest,source,tag}=>{
     if kind(*dest)?!=Kind::Scalar(Scalar::Bool)||
       !matches!(kind(*source)?,Kind::Sum(_))||*tag>1{
      return fail("invalid tagged variant check");
     }
    }
    Op::Payload{dest,source,variant}=>{
     let Kind::Sum(sum)=kind(*source)? else{
      return fail("tagged extract source is not a sum");
     };
     let expected=variant.payload(sum).ok_or_else(||
      Error("invalid sum variant extraction".into())
     )?;
     if expected.is_none()||kind(*dest)?!=Kind::Scalar(expected.unwrap()){
      return fail("incorrect tagged payload extraction kind");
     }
    }
    _=>{},
   }
  }
 }
 verify_ssa(function)?;
 verify_payload_tags(function)?;
 Ok(())
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn tag_proof_propagates_through_long_diamond_chain_without_global_edge_scan(){
  let mut source=String::from(
   "main():Option<i64> -> value:Option<i64>=Some(5),n:i64=0,"
  );
  // Each diamond contributes two predecessor edges. Verification
  // must preserve facts through all joins and keep the final extract
  // guarded by the exact variant's branch.
  for i in 0..24{
   source.push_str(&format!(
    "if n=={i} -> n+=1; _ -> n+=2 end,"
   ));
  }
  source.push_str(
   "case value of Some(payload) -> begin return Some(payload+n) end; None -> begin return None() end end."
  );
  let ast=parse(&source).unwrap();
  let functions=lower(&ast).unwrap();
  let signatures=functions.iter().map(|f|(
   f.name.clone(),f.signature.clone()
  )).collect::<HashMap<_,_>>();
  assert!(verify(&functions[0],&signatures).is_ok());
 }
 #[test]
 fn sum_phi_inherits_tag_when_every_incoming_edge_proves_same_variant(){
  let sum=Sum::Option(Scalar::I64);
  let signature=Signature{
   parameters:vec![Kind::Scalar(Scalar::Bool)],
   result:Kind::Scalar(Scalar::I64),
  };
  let mut signatures=HashMap::new();
  signatures.insert("main".into(),signature.clone());
  let function=FunctionMir{
   name:"main".into(),signature,
   kinds:vec![
    Kind::Scalar(Scalar::Bool),Kind::Scalar(Scalar::I64),
    Kind::Sum(sum),Kind::Scalar(Scalar::I64),Kind::Sum(sum),
    Kind::Sum(sum),Kind::Scalar(Scalar::I64),
   ],
   parameters:vec![Reg(0)],
   blocks:vec![
    BasicBlock{operations:vec![],
     exit:Some(Exit::Branch{cond:Reg(0),yes:Block(1),no:Block(2)})},
    BasicBlock{operations:vec![
     Op::ConstI64{dest:Reg(1),value:3},
     Op::Make{dest:Reg(2),sum,variant:Variant::Some,
      payload:Some(Reg(1))},
    ],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{operations:vec![
     Op::ConstI64{dest:Reg(3),value:4},
     Op::Make{dest:Reg(4),sum,variant:Variant::Some,
      payload:Some(Reg(3))},
    ],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{operations:vec![
     Op::Phi{dest:Reg(5),sources:vec![
      (Block(1),Reg(2)),(Block(2),Reg(4))
     ]},
     Op::Payload{dest:Reg(6),source:Reg(5),variant:Variant::Some},
    ],exit:Some(Exit::Return(Reg(6)))},
   ],
  };
  assert!(verify(&function,&signatures).is_ok());
  // A single None predecessor invalidates the all-path Some proof.
  let mut mixed=function.clone();
  mixed.blocks[2].operations[1]=Op::Make{
   dest:Reg(4),sum,variant:Variant::None,payload:None,
  };
  assert!(verify(&mixed,&signatures).is_err());
 }
 #[test]
 fn full_u64_match_pattern_preserves_native_integer_comparison(){
  let ast=parse(
   "main():Result<i64,bool> -> n:u64=18446744073709551615,case n of 18446744073709551615 -> begin return Ok(1) end; _ -> begin return Err(true) end end."
  ).unwrap();
  let lowered=lower(&ast).unwrap();
  assert!(lowered[0].blocks.iter().flat_map(|b|b.operations.iter())
   .any(|op|matches!(op,Op::ConstU64{value:u64::MAX,..})));
  assert!(lower(&parse(
   "main():Result<i64,bool> -> n:i64=1,case n of 18446744073709551615 -> begin return Ok(1) end; _ -> begin return Err(true) end end."
  ).unwrap()).is_err());
 }
 #[test]
 fn full_width_u64_literal_lowers_to_typed_native_mir(){
  let program=parse(
   "max():u64 -> return 18446744073709551615.     main():Result<u64,bool> -> return Ok(max())."
  ).unwrap();
  let functions=lower(&program).unwrap();
  let max=functions.iter().find(|f|f.name=="max").unwrap();
  assert!(max.blocks.iter().flat_map(|b|b.operations.iter())
   .any(|op|matches!(op,Op::ConstU64{value:u64::MAX,..})));
  assert!(lower(&parse(
   "main():Result<i64,bool> -> return Ok(18446744073709551615)."
  ).unwrap()).is_err());
 }
 #[test]
 fn nested_generic_type_specialization_does_not_silently_erase_native_sum_abi(){
  let ast=parse(
   "echo<T,E>(value:Option<Result<T,E>>):Option<Result<T,E>> -> return value. main():Option<Result<u64,bool>> -> nested:Option<Result<u64,bool>>=Some(Ok(7)),return echo(nested)."
  ).unwrap();
  let expanded=crate::monomorphize::specialize(&ast).unwrap();
  assert!(expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_echo__u64_bool"
  )));
  // The nested recursive type tree is correct, but the existing
  // native tagged register ABI is still deliberately shallow.
  // Until recursive Kind/Make/Payload/Call/LLVM are implemented,
  // this must fail rather than coerce or erase nested values.
  assert!(lower(&ast).is_err());
  assert!(lower(&expanded).is_err());
 }
 #[test]
 fn tagged_mir_accepts_generics_already_expanded_by_cli(){
  let ast=parse(
   "boxed<T>(x:T):Option<T> -> return Some(x). main():Option<u64> -> return boxed(7)."
  ).unwrap();
  let expanded=crate::monomorphize::specialize(&ast).unwrap();
  assert!(expanded.items.iter().any(|item|matches!(item,
   Item::Function(f) if f.name=="__cel_mono_boxed__u64"
  )));
  let direct=lower(&ast).unwrap();
  let from_cli=lower(&expanded).unwrap();
  assert_eq!(direct,from_cli);
 }
 #[test]
 fn generic_option_and_result_functions_are_lowered_into_concrete_tagged_mir(){
  // The nested constructor needs an explicit type context for
  // generic parameter inference. A direct Ok(...) is resolved
  // against a formal typed Result<T,E> only in later profiles.
  let typed=parse(
   "wrap<T>(v:T):Option<T> -> return Some(v). forward<T>(v:Option<T>):Option<T> -> return v. same<T,E>(v:Result<T,E>):Result<T,E> -> return v. main():Option<u64> -> x:Option<u64>=wrap(7), y:Option<u64>=forward(x), z:Result<u64,bool>=Ok(8), w:Result<u64,bool>=same(z),return y."
  ).unwrap();
  let functions=lower(&typed).unwrap();
  let names=functions.iter().map(|f|f.name.as_str())
   .collect::<HashSet<_>>();
  assert!(names.contains("__cel_mono_wrap__u64"));
  assert!(names.contains("__cel_mono_forward__u64"));
  assert!(names.contains("__cel_mono_same__u64_bool"));
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  let callees=main.blocks.iter().flat_map(|b|b.operations.iter())
   .filter_map(|op|match op{Op::Call{name,..}=>Some(name.as_str()),_=>None})
   .collect::<HashSet<_>>();
  assert!(callees.contains("__cel_mono_wrap__u64"));
  assert!(callees.contains("__cel_mono_forward__u64"));
  assert!(callees.contains("__cel_mono_same__u64_bool"));
 }
 #[test]
 fn unit_helpers_and_tagged_values_share_verified_native_call_graph(){
  let ast=parse(
   "consume(x:Result<i64,bool>) -> case x of Ok(n) -> begin return end; Err(e) -> begin return end end. noop() -> {}. main():Result<i64,bool> -> value:Result<i64,bool>=Ok(5),consume(value),noop(),return value."
  ).unwrap();
  let functions=lower(&ast).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  let calls=main.blocks.iter().flat_map(|b|b.operations.iter())
   .filter_map(|op|match op{Op::CallUnit{name,..}=>Some(name.as_str()),_=>None})
   .collect::<Vec<_>>();
  assert_eq!(calls,vec!["consume","noop"]);
  let noop=functions.iter().find(|f|f.name=="noop").unwrap();
  assert_eq!(noop.signature.result,Kind::Unit);
  assert!(noop.blocks.iter().any(|b|matches!(b.exit,Some(Exit::ReturnUnit))));
  let consume=functions.iter().find(|f|f.name=="consume").unwrap();
  assert_eq!(consume.signature.result,Kind::Unit);
  assert!(consume.blocks.iter().all(|b|b.exit.is_some()));
 }
 #[test]
 fn void_function_not_usable_as_expression_and_wrong_return_rejected(){
  for src in [
   "noop() -> {}. main():Option<i64> -> return Some(noop()).",
   "noop() -> {}. main():Result<i64,bool> -> x:i64=noop(),return Ok(x).",
   "main():Result<i64,bool> -> return.",
   "noop() -> return 3. main():Option<i64> -> return Some(1)."
  ]{
   assert!(lower(&parse(src).unwrap()).is_err(),"{src}");
  }
 }
 #[test]
 fn forged_void_calls_and_returns_fail_signature_verification(){
  let ast=parse("noop() -> {}. main():Result<i64,bool> -> noop(),return Ok(1).")
   .unwrap();
  let functions=lower(&ast).unwrap();
  let signatures=functions.iter().map(|f|(f.name.clone(),f.signature.clone()))
   .collect::<HashMap<_,_>>();
  let mut main=functions.iter().find(|f|f.name=="main").unwrap().clone();
  // Deliberately forge a void call against the nonunit main symbol.
  for block in &mut main.blocks{
   for op in &mut block.operations{
    if let Op::CallUnit{name,..}=op{*name="main".into();}
   }
  }
  assert!(verify(&main,&signatures).is_err());
  let mut noop=functions.iter().find(|f|f.name=="noop").unwrap().clone();
  noop.blocks[0].exit=Some(Exit::Return(Reg(0)));
  assert!(verify(&noop,&signatures).is_err());
 }
 #[test]
 fn verifier_rejects_oversized_instruction_stream_before_cfg_analysis(){
  let signature=Signature{
   parameters:vec![],result:Kind::Scalar(Scalar::Bool)
  };
  let mut signatures=HashMap::new();
  signatures.insert("main".to_owned(),signature.clone());
  // Repeating an instruction destination would ordinarily trigger
  // SSA rejection. The resource gate must reject this malicious MIR
  // before that expensive analysis is reached.
  let operations=vec![
   Op::ConstBool{dest:Reg(0),value:true};65537
  ];
  let function=FunctionMir{
   name:"main".to_owned(),signature,
   kinds:vec![Kind::Scalar(Scalar::Bool)],
   parameters:vec![],
   blocks:vec![BasicBlock{
    operations,exit:Some(Exit::Return(Reg(0)))
   }]
  };
  let error=verify(&function,&signatures).unwrap_err();
  assert!(error.0.contains("duplicate tagged SSA register definition"),"{error:?}");
 }
 #[test]
 fn verifier_requires_exact_self_signature_in_symbol_table(){
  let source="main(x:i64):i64 -> return x.";
  let functions=lower(&parse(source).unwrap()).unwrap();
  let function=&functions[0];
  let mut signatures=HashMap::new();
  signatures.insert(function.name.clone(),function.signature.clone());
  assert!(verify(function,&signatures).is_ok());
  let mut absent=signatures.clone();
  absent.remove(&function.name);
  assert!(verify(function,&absent).is_err());
  let mut wrong_parameter=signatures.clone();
  wrong_parameter.get_mut(&function.name).unwrap().parameters=
   vec![Kind::Scalar(Scalar::U64)];
  assert!(verify(function,&wrong_parameter).is_err());
  let mut wrong_result=signatures;
  wrong_result.get_mut(&function.name).unwrap().result=
   Kind::Scalar(Scalar::Bool);
  assert!(verify(function,&wrong_result).is_err());
 }
 #[test]
 fn verifier_rejects_phi_with_nonpredecessor_and_missing_edges(){
  let signature=Signature{
   parameters:vec![],result:Kind::Scalar(Scalar::I64),
  };
  let mut names=HashMap::new();
  names.insert("main".into(),signature.clone());
  let function=FunctionMir{
   name:"main".into(),signature,
   kinds:vec![
    Kind::Scalar(Scalar::I64),Kind::Scalar(Scalar::I64),
   ],
   parameters:vec![],
   blocks:vec![
    BasicBlock{operations:vec![Op::ConstI64{dest:Reg(0),value:1}],
     exit:Some(Exit::Jump(Block(1)))},
    BasicBlock{operations:vec![Op::Phi{
     dest:Reg(1),sources:vec![(Block(1),Reg(0))]
    }],exit:Some(Exit::Return(Reg(1)))},
   ],
  };
  assert!(verify(&function,&names).is_err());
 }
 #[test]
 fn match_arm_assignment_creates_phi_across_live_result_branches(){
  let ast=parse(r#"
   main():Result<i64,bool> ->
    number:i64=0,
    state:Result<i64,bool>=Ok(1),
    case state of
     Ok(value) -> begin number=value+10 end;
     Err(reason) -> begin number=2 end
    end,
    return Ok(number)
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let phis=functions[0].blocks.iter().flat_map(|b|&b.operations)
   .filter(|op|matches!(op,Op::Phi{..})).count();
  assert_eq!(phis,1);
 }
 #[test]
 fn match_phi_with_one_live_arm_needs_no_merge(){
  let ast=parse(r#"
   main():Option<i64> ->
    number:i64=1,
    state:Option<i64>=Some(4),
    case state of
     Some(value) -> begin return Some(value) end;
     None -> begin number=7 end
    end,
    return Some(number)
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  assert!(!functions[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Phi{..})));
 }
 #[test]
 fn nested_while_loops_with_checked_arithmetic_preserve_ssa_dominance(){
  let ast=parse(r#"
   main():i64 ->
    outer:i64=0,
    total:i64=0,
    while outer<3{
     inner:i64=0,
     while inner<2{
      total+=outer+inner,
      inner+=1
     },
     outer+=1
    },
    return total
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  assert_eq!(functions.len(),1);
  assert!(functions[0].blocks.iter().flat_map(|b|&b.operations)
   .filter(|op|matches!(op,Op::Phi{..})).count()>=4);
 }
 #[test]
 fn rejected_loop_phi_must_not_read_non_dominating_branch_value(){
  let signature=Signature{
   parameters:vec![],result:Kind::Scalar(Scalar::I64),
  };
  let mut names=HashMap::new();
  names.insert("main".into(),signature.clone());
  let function=FunctionMir{
   name:"main".into(),signature,
   kinds:vec![
    Kind::Scalar(Scalar::I64),Kind::Scalar(Scalar::I64),
    Kind::Scalar(Scalar::Bool),Kind::Scalar(Scalar::I64),
    Kind::Scalar(Scalar::I64),
   ],
   parameters:vec![],
   blocks:vec![
    BasicBlock{
     operations:vec![Op::ConstI64{dest:Reg(0),value:0}],
     exit:Some(Exit::Jump(Block(1))),
    },
    BasicBlock{
     operations:vec![
      Op::Phi{dest:Reg(1),sources:vec![
       (Block(0),Reg(0)),(Block(2),Reg(3))
      ]},
      Op::ConstBool{dest:Reg(2),value:true},
     ],
     exit:Some(Exit::Branch{cond:Reg(2),yes:Block(2),no:Block(3)}),
    },
    BasicBlock{
     operations:vec![Op::ConstI64{dest:Reg(3),value:7}],
     exit:Some(Exit::Jump(Block(1))),
    },
    BasicBlock{
     operations:vec![Op::ConstI64{dest:Reg(4),value:9}],
     exit:Some(Exit::Return(Reg(4))),
    },
   ],
  };
  assert!(verify(&function,&names).is_ok());
  let mut corrupt=function.clone();
  if let Op::Phi{sources,..}=&mut corrupt.blocks[1].operations[0]{
   sources[1]=(Block(2),Reg(4)); // defined only in the exit block
  }
  assert!(verify(&corrupt,&names).is_err());
 }
 #[test]
 fn forged_loop_phi_cannot_extract_a_variant_without_rechecking_tag(){
  let sum=Sum::Option(Scalar::I64);
  let signature=Signature{
   parameters:vec![],result:Kind::Scalar(Scalar::I64),
  };
  let mut signatures=HashMap::new();
  signatures.insert("main".into(),signature.clone());
  let forged=FunctionMir{
   name:"main".into(),signature,
   kinds:vec![
    Kind::Scalar(Scalar::I64),Kind::Sum(sum),Kind::Sum(sum),
    Kind::Scalar(Scalar::I64),Kind::Scalar(Scalar::Bool),
    Kind::Sum(sum),
   ],
   parameters:vec![],
   blocks:vec![
    BasicBlock{
     operations:vec![
      Op::ConstI64{dest:Reg(0),value:5},
      Op::Make{dest:Reg(1),sum,variant:Variant::Some,
       payload:Some(Reg(0))}
     ],
     exit:Some(Exit::Jump(Block(1))),
    },
    BasicBlock{
     operations:vec![
      Op::Phi{dest:Reg(2),sources:vec![
       (Block(0),Reg(1)),(Block(2),Reg(5))
      ]},
      // First iteration enters with Some, but the backedge enters
      // with None. This extraction has NO dominating IsTag branch.
      Op::Payload{dest:Reg(3),source:Reg(2),variant:Variant::Some},
      Op::ConstBool{dest:Reg(4),value:true},
     ],
     exit:Some(Exit::Branch{cond:Reg(4),yes:Block(2),no:Block(3)}),
    },
    BasicBlock{
     operations:vec![
      Op::Make{dest:Reg(5),sum,variant:Variant::None,payload:None}
     ],
     exit:Some(Exit::Jump(Block(1))),
    },
    BasicBlock{
     operations:vec![],
     exit:Some(Exit::Return(Reg(3))),
    }
   ],
  };
  assert!(verify(&forged,&signatures).is_err(),
   "loop-carried None cannot justify a Some payload extract");
 }
 #[test]
 fn unsafe_payload_tag_fact_must_not_leak_across_while_backedge(){
  let ast=parse(r#"
   main():Option<i64> ->
    state:Option<i64>=Some(2),
    i:i64=0,
    while i<2{
     case state of
      Some(v) -> begin state=None() end;
      None -> begin state=Some(3) end
     end,
     i+=1
    },
    case state of
     Some(n) -> begin return Some(n) end;
     None -> begin return None() end
    end
   .
  "#).unwrap();
  assert!(lower(&ast).is_ok(),
   "every iteration must branch on the CURRENT variant tag");
 }
 #[test]
 fn break_exit_joins_latest_value_with_zero_iteration_state(){
  let ast=parse(r#"
   main():Option<i64> ->
    n:i64=2,
    latest:Option<i64>=None(),
    while n<10{
     n+=1,
     latest=Some(n),
     if n>=5 -> begin break end end
    },
    return latest
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let function=&functions[0];
  let exit_phis=function.blocks.iter().flat_map(|block|&block.operations)
   .filter(|op|matches!(op,Op::Phi{sources,..} if sources.len()==2))
   .count();
  assert!(exit_phis>=2);
  assert!(function.blocks.iter().any(|block|
   matches!(block.exit.as_ref(),Some(Exit::Jump(target))
    if target.0>1)));
 }
 #[test]
 fn continue_edges_all_contribute_to_loop_header_phi(){
  let ast=parse(r#"
   main():i64 ->
    i:i64=0,
    sum:i64=0,
    while i<8{
     i+=1,
     if i==2 -> begin continue end end,
     if i==5 -> begin continue end end,
     sum+=i
    },
    return sum
   .
  "#).unwrap();
  let f=lower(&ast).unwrap();
  let phis=&f[0].blocks[1].operations;
  assert_eq!(phis.iter().filter(|op|
   matches!(op,Op::Phi{sources,..} if sources.len()==4)).count(),2);
 }
 #[test]
 fn nested_break_and_continue_target_only_the_innermost_loop(){
  let ast=parse(r#"
   main():i64 ->
    outer:i64=0,
    sum:i64=0,
    while outer<3{
     inner:i64=0,
     while inner<5{
      inner+=1,
      if inner==2 -> begin continue end end,
      if inner==4 -> begin break end end,
      sum+=inner
     },
     outer+=1
    },
    return sum
   .
  "#).unwrap();
  assert!(lower(&ast).is_ok());
 }
 #[test]
 fn tagged_loop_control_outside_while_is_rejected(){
  for src in [
   "main():i64 -> break,return 1.",
   "main():i64 -> continue,return 1.",
  ]{
   assert!(lower(&parse(src).unwrap()).is_err());
  }
 }
 #[test]
 fn while_loop_with_scalar_and_sum_locals_builds_header_backedge_phi(){
  let ast=parse(r#"
   main():Option<i64> ->
    i:i64=0,
    value:Option<i64>=None(),
    while i<3{
     i+=1,
     value=Some(i)
    },
    return value
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let f=&functions[0];
  assert!(f.blocks.iter().any(|b|matches!(b.exit.as_ref(),
   Some(Exit::Jump(target)) if target.0<3)));
  let header=&f.blocks[1];
  assert_eq!(header.operations.iter().filter(|op|
   matches!(op,Op::Phi{sources,..} if sources.len()==2)).count(),2);
  assert!(header.operations.iter().any(|op|
   matches!(op,Op::Phi{dest,sources} if f.kinds[dest.0]
    ==Kind::Sum(Sum::Option(Scalar::I64))&&sources.len()==2)));
 }
 #[test]
 fn while_loop_allows_returning_body_without_phantom_backedge(){
  let ast=parse(r#"
   main():Result<i64,bool> ->
    i:i64=0,
    while i<3{
     return Ok(i)
    },
    return Ok(i)
   .
  "#).unwrap();
  let f=lower(&ast).unwrap();
  let header=&f[0].blocks[1];
  assert!(header.operations.iter().any(|op|
   matches!(op,Op::Phi{sources,..} if sources.len()==1)));
 }
 #[test]
 fn while_condition_can_short_circuit_and_propagate_result_error(){
  let ast=parse(r#"
   check(n:i64):Result<bool,bool> -> return Ok(n<4).
   main():Result<i64,bool> ->
    n:i64=0,
    while (n<6) andalso check(n)?{
     n+=1
    },
    return Ok(n)
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().any(|b|matches!(
   b.exit.as_ref(),Some(Exit::Jump(target)) if target.0==1
  )));
  assert!(main.blocks.iter().flat_map(|b|&b.operations).any(
   |op|matches!(op,Op::Payload{variant:Variant::Err,..})
  ));
  assert!(main.blocks.iter().flat_map(|b|&b.operations).any(
   |op|matches!(op,Op::Phi{..})
  ));
 }
 #[test]
 fn while_loop_keeps_zero_iteration_value_and_rejects_bad_condition(){
  let good=parse(r#"
   main():i64 ->
    x:i64=7,
    while false{x+=1},
    return x
   .
  "#).unwrap();
  assert!(lower(&good).is_ok());
  let bad=parse("main():i64 -> while 1{return 4},return 5.").unwrap();
  assert!(lower(&bad).is_err());
 }
 #[test]
 fn standalone_function_call_statement_emits_exactly_one_call(){
  let ast=parse(r#"
   producer(n:i64):i64 -> return n+1.
   main():i64 ->
    producer(4),
    return producer(5)
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  assert_eq!(main.blocks.iter().flat_map(|b|&b.operations)
   .filter(|op|matches!(op,Op::Call{name,..} if name=="producer")).count(),2);
 }
 #[test]
 fn standalone_try_expression_propagates_result_failure(){
  let ast=parse(r#"
   load():Result<i64,bool> -> return Ok(3).
   main():Result<i64,bool> ->
    load()?,
    return Ok(9)
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().any(|b|matches!(b.exit,Some(Exit::Branch{..}))));
  assert!(main.blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Payload{variant:Variant::Err,..})));
 }
 #[test]
 fn logical_and_or_lower_into_short_circuit_branches_and_typed_phi(){
  let ast=parse(r#"
   touch():bool -> return true.
   both(flag:bool):bool -> return flag andalso touch().
   either(flag:bool):bool -> return flag orelse touch().
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  for f in functions.iter().filter(|f|f.name!="touch"){
   assert_eq!(f.blocks.iter().flat_map(|b|&b.operations)
    .filter(|op|matches!(op,Op::Phi{..})).count(),1);
   assert_eq!(f.blocks.iter().flat_map(|b|&b.operations)
    .filter(|op|matches!(op,Op::Call{name,..} if name=="touch")).count(),1);
   assert!(f.blocks.iter().any(|b|matches!(b.exit,Some(Exit::Branch{..}))));
  }
 }
 #[test]
 fn nested_logical_expressions_remain_ssa_valid(){
  let ast=parse(r#"
   main():bool ->
    return (true orelse false) andalso (false orelse true) andalso not false
   .
  "#).unwrap();
  assert!(lower(&ast).is_ok());
 }
 #[test]
 fn short_circuit_rejects_nonboolean_operands(){
  for src in [
   "main():bool -> return 1 andalso true.",
   "main():bool -> return false orelse 5."
  ]{
   assert!(lower(&parse(src).unwrap()).is_err());
  }
 }
 #[test]
 fn phi_register_allocation_is_deterministic_across_hashmap_seeds(){
  let ast=parse(r#"
   main():Option<i64> ->
    zebra:i64=1,
    apple:i64=2,
    mango:i64=3,
    if true -> begin
     zebra=9,
     apple=8,
     mango=7
     end; _ -> begin
     zebra=5,
     apple=4,
     mango=3
     end end,
    sum:Option<i64>=Some(2),
    case sum of
     Some(value) -> begin apple=value,zebra=7 end;
     None -> begin apple=4,zebra=6 end
    end,
    return Some(zebra+apple+mango)
   .
  "#).unwrap();
  let first=lower(&ast).unwrap();
  for _ in 0..24{
   assert_eq!(lower(&ast).unwrap(),first,
    "randomized HashMap order must not change MIR register numbering");
  }
 }
 #[test]
 fn typed_if_assignment_creates_phi_for_scalar_and_sum_locals(){
  let ast=parse(r#"
   main():Option<i64> ->
    count:i64=0,
    answer:Option<i64>=None(),
    if true -> begin
     count=1,
     answer=Some(count)
     end; _ -> begin
     count=2,
     answer=None()
     end end,
    case answer of
     Some(value) -> begin return Some(value+count) end;
     None -> begin return Some(count) end
    end
   .
  "#).unwrap();
  let functions=lower(&ast).unwrap();
  let merges=functions[0].blocks.iter()
   .flat_map(|block|&block.operations)
   .filter(|op|matches!(op,Op::Phi{..})).count();
  assert_eq!(merges,2);
 }
 #[test]
 fn only_one_fallthrough_if_branch_needs_no_phi(){
  let ast=parse(r#"
   main():Option<i64> ->
    count:i64=1,
    if true -> begin return Some(4) end; _ -> begin count=8 end end,
    return Some(count)
   .
  "#).unwrap();
  let f=lower(&ast).unwrap();
  assert!(!f[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Phi{..})));
 }
 #[test]
 fn lexical_block_assignment_updates_existing_local(){
  let ast=parse(r#"
   main():Option<i64> ->
    count:i64=1,
    {count+=3},
    return Some(count)
   .
  "#).unwrap();
  let f=lower(&ast).unwrap();
  assert!(f[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Add{..})));
 }
 #[test]
 fn tagged_verifier_rejects_unguarded_and_wrong_variant_payloads(){
  let sum=Sum::Option(Scalar::I64);
  let sig=Signature{
   parameters:vec![Kind::Sum(sum)],result:Kind::Scalar(Scalar::I64)
  };
  let mut signatures=HashMap::new();
  signatures.insert("bad".into(),sig.clone());
  let bad=FunctionMir{
   name:"bad".into(),signature:sig,kinds:vec![
    Kind::Sum(sum),Kind::Scalar(Scalar::I64)
   ],parameters:vec![Reg(0)],
   blocks:vec![BasicBlock{
    operations:vec![Op::Payload{
     dest:Reg(1),source:Reg(0),variant:Variant::Some
    }],exit:Some(Exit::Return(Reg(1)))
   }]
  };
  assert!(verify(&bad,&signatures).is_err());
  // Forged MIR cannot extract the successful payload on a known None
  // path, even if source and output scalar kinds look correct.
  let mut wrong=bad.clone();
  wrong.kinds.push(Kind::Scalar(Scalar::Bool));
  wrong.blocks[0].operations.insert(0,Op::IsTag{
   dest:Reg(2),source:Reg(0),tag:0
  });
  // Test the tag proof on an explicit success branch.
  wrong.blocks[0].operations.retain(|op|!matches!(op,Op::Payload{..}));
  wrong.blocks[0].exit=Some(Exit::Branch{
   cond:Reg(2),yes:Block(1),no:Block(2)
  });
  wrong.blocks.push(BasicBlock{
   operations:vec![Op::Payload{
    dest:Reg(1),source:Reg(0),variant:Variant::Some
   }],exit:Some(Exit::Return(Reg(1)))
  });
  wrong.blocks.push(BasicBlock{
   operations:vec![Op::ConstI64{dest:Reg(3),value:0}],
   exit:Some(Exit::Return(Reg(3)))
  });
  wrong.kinds.push(Kind::Scalar(Scalar::I64));
  assert!(verify(&wrong,&signatures).is_err());
 }
 #[test]
 fn payload_proof_must_hold_on_every_path_through_a_cfg_join(){
  let sum=Sum::Result(Scalar::I64,Scalar::Bool);
  let signature=Signature{
   parameters:vec![Kind::Sum(sum)],result:Kind::Scalar(Scalar::I64)
  };
  let mut signatures=HashMap::new();
  signatures.insert("join".into(),signature.clone());
  let function=FunctionMir{
   name:"join".into(),signature,
   kinds:vec![Kind::Sum(sum),Kind::Scalar(Scalar::Bool),
              Kind::Scalar(Scalar::I64)],
   parameters:vec![Reg(0)],
   blocks:vec![
    BasicBlock{
     operations:vec![Op::IsTag{dest:Reg(1),source:Reg(0),tag:0}],
     exit:Some(Exit::Branch{cond:Reg(1),yes:Block(1),no:Block(2)})
    },
    BasicBlock{operations:vec![],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{operations:vec![],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{
     operations:vec![Op::Payload{
      dest:Reg(2),source:Reg(0),variant:Variant::Ok
     }],
     exit:Some(Exit::Return(Reg(2)))
    },
   ]
  };
  // Only the true predecessor proves Ok. The false predecessor
  // proves Err; their join cannot safely extract the Ok payload.
  assert!(verify(&function,&signatures).is_err());
 }
 #[test]
 fn contextual_sum_constructor_can_be_matched_directly(){
  let source=r#"
   opt():Option<i64> ->
    case Some(3) of
     Some(value) -> begin return Some(value+1) end;
     None -> begin return None() end
    end
   .
   res():Result<i64,bool> ->
    case Err(false) of
     Ok(value) -> begin return Ok(value) end;
     Err(reason) -> begin return Err(reason) end
    end
   .
  "#;
  let functions=lower(&parse(source).unwrap()).unwrap();
  assert_eq!(functions.len(),2);
  assert!(functions.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Make{variant:Variant::Some,..})));
  assert!(functions.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Make{variant:Variant::Err,..})));
 }
 #[test]
 fn contextual_constructor_matching_rejects_untyped_or_wrong_family(){
  for src in [
   "f():i64 -> case Some(1) of Some(n) -> begin return n end; None -> begin return 0 end end.",
   "f():Result<i64,bool> -> case Some(1) of Some(n) -> begin return Ok(n) end; None -> begin return Err(true) end end.",
   "f():Option<i64> -> case Err(false) of Ok(n) -> begin return Some(n) end; Err(e) -> begin return None() end end."
  ]{
   assert!(lower(&parse(src).unwrap()).is_err(),"accepted: {src}");
  }
 }
 #[test]
 fn exhaustive_tagged_match_payload_extractions_have_dominating_proofs(){
  let ast=parse(r#"
    choose(x:Option<i64>):Option<i64> ->
      case x of Some(n) -> begin return Some(n) end; None -> begin return None() end end
    .
    check(x:Result<i64,bool>):Result<i64,bool> ->
      case x of Ok(n) -> begin return Ok(n) end; Err(e) -> begin return Err(e) end end
    .
  "#).unwrap();
  assert!(lower(&ast).is_ok());
 }
 #[test]
 fn result_try_creates_early_return_and_success_payload_edges(){
  let source="read():Result<i64,bool> -> return Ok(7). compute():Result<i64,bool> -> n:i64=read()?,return Ok(n+1).";
  let functions=lower(&parse(source).unwrap()).unwrap();
  let compute=functions.iter().find(|f|f.name=="compute").unwrap();
  assert!(compute.blocks.len()>=3);
  assert!(compute.blocks.iter().any(|b|
   matches!(b.exit,Some(Exit::Branch{..}))));
  assert!(compute.blocks.iter().flat_map(|b|&b.operations).any(|o|
   matches!(o,Op::Payload{variant:Variant::Err,..})));
 }
 #[test]
 fn signed_unsigned_division_and_integer_order_are_typed(){
  let ast=celc_parser::parse(
   "ratio(a:i64,b:i64):i64 -> return a/b. positive(a:i64,b:i64):bool -> return a>b. main():Result<i64,bool> -> if positive(8,4) -> begin return Ok(ratio(8,4)) end end,  return Err(true)."
  ).unwrap();
  let mir=lower(&ast).unwrap();
  assert!(mir.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Divide{..})));
  assert!(mir.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Greater{..})));
 }
 #[test]
 fn checked_arithmetic_and_boolean_equality_remain_typed_before_llvm(){
  let source="main():Result<i64,bool> -> if 4==4  -> begin return Ok((7*3)-9) end; _ -> begin return Err(true) end end  .";
  let functions=lower(&parse(source).unwrap()).unwrap();
  let operations=functions[0].blocks.iter()
   .flat_map(|b|&b.operations).collect::<Vec<_>>();
  assert!(operations.iter().any(|o|matches!(o,Op::Equal{..})));
  assert!(operations.iter().any(|o|matches!(o,Op::Multiply{..})));
  assert!(operations.iter().any(|o|matches!(o,Op::Subtract{..})));
 }
 #[test]
 fn contextual_constructor_try_preserves_family_and_early_return(){
  let src="main():Option<i64> -> n:i64=(Some(3))?,return Some(n+2).";
  let mir=lower(&parse(src).unwrap()).unwrap();
  assert!(mir[0].blocks.iter().any(|b|
   matches!(b.exit,Some(Exit::Branch{..}))));
  assert!(mir[0].blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Make{variant:Variant::None,..})));
 }
 #[test]
 fn option_propagates_none_without_integer_sentinel(){
  let source="read(flag:bool):Option<i64> -> if flag -> begin return Some(8) end; _ -> begin return None() end end . call(flag:bool):Option<i64> -> n:i64=read(flag)?,return Some(n).";
  let functions=lower(&parse(source).unwrap()).unwrap();
  assert_eq!(functions.len(),2);
  assert!(functions[1].blocks.iter().flat_map(|b|&b.operations).any(|o|
   matches!(o,Op::Make{variant:Variant::None,payload:None,..})));
 }
 #[test]
 fn tagged_match_evaluates_sum_call_once_and_joins_nonreturning_arms(){
  let source=
   "fetch():Option<i64> -> return Some(4). main():Option<i64> -> case fetch() of Some(n) -> begin x:i64=n+1 end; None -> begin end end, return Some(8).";
  let f=lower(&parse(source).unwrap()).unwrap();
  let main=f.iter().find(|f|f.name=="main").unwrap();
  assert_eq!(main.blocks.iter().flat_map(|b|&b.operations)
   .filter(|op|matches!(op,Op::Call{name,..} if name=="fetch")).count(),1);
  assert!(main.blocks.iter().any(|b|matches!(b.exit,Some(Exit::Jump(_)))));
  assert!(main.blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Payload{variant:Variant::Some,..})));
 }
 #[test]
 fn tagged_match_never_exposes_extracted_payload_after_join(){
  let source=
   "f(input:Option<i64>):Option<i64> -> case input of Some(value) -> begin end; None -> begin end end, return Some(value).";
  assert!(lower(&parse(source).unwrap()).is_err());
 }
 #[test]
 fn ignored_variant_payloads_skip_native_extraction(){
  let source=
   "f(input:Result<i64,bool>):Result<i64,bool> -> case input of Ok(_) -> begin return Ok(10) end; Err(_) -> begin return Err(false) end end.";
  let functions=lower(&parse(source).unwrap()).unwrap();
  assert!(functions[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::IsTag{..})));
  assert!(!functions[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Payload{..})));
  let wrong=
   "f(input:Option<i64>):Option<i64> -> case input of Some(_) -> begin return Some(_) end; None -> begin return None() end end.";
  assert!(lower(&parse(wrong).unwrap()).is_err());
 }
 #[test]
 fn tagged_sum_match_extracts_typed_payloads_and_exhaustive_variants(){
  let program=parse(
   "opt(input:Option<i64>):Option<i64> ->     case input of Some(x) -> begin return Some(x+1) end; None() -> begin return None() end end.     res(input:Result<i64,bool>):Result<i64,bool> ->     case input of Ok(value) -> begin return Ok(value) end;     Err(reason) -> begin return Err(reason) end end."
  ).unwrap();
  let functions=lower(&program).unwrap();
  assert_eq!(functions.len(),2);
  assert!(functions.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Payload{variant:Variant::Some,..})));
  assert!(functions.iter().flat_map(|f|&f.blocks)
   .flat_map(|b|&b.operations).any(|op|
    matches!(op,Op::Payload{variant:Variant::Err,..})));
 }
 #[test]
 fn tagged_sum_match_rejects_incomplete_duplicate_and_wrong_family(){
  for src in [
   "f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end end.",
   "f(x:Option<i64>):Option<i64> -> case x of Ok(n) -> begin return Some(n) end; _ -> begin return None() end end.",
   "f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end; Some(m) -> begin return Some(m) end; None() -> begin return None() end end.",
   "f(x:Option<i64>):Option<i64> -> case x of Some(n) -> begin return Some(n) end; None() -> begin return None() end; _ -> begin return None() end end.",
   "f(x:Result<i64,bool>):Result<i64,bool> -> case x of Err(b) -> begin return Err(b) end; _ -> begin return Ok(0) end end, return Ok(b).",
  ]{
   assert!(lower(&parse(src).unwrap()).is_err(),"invalid match: {src}");
  }
 }
 #[test]
 fn tagged_match_accepts_exhaustive_boolean_and_integer_wildcard(){
  let source=
   "classify(v:i64):Result<i64,bool> -> case v of 1 -> begin return Ok(2) end; 2 -> begin return Ok(3) end; _ -> begin return Ok(4) end end . main():Result<i64,bool> -> n:i64=classify(1)?, case n of 2 -> begin return Ok(n) end; _ -> begin return Err(true) end end.";
  let lowered=lower(&celc_parser::parse(source).unwrap()).unwrap();
  assert!(lowered.iter().any(|f|f.name=="main"));
  assert!(lowered.iter().flat_map(|f|&f.blocks).any(|b|
   matches!(b.exit,Some(Exit::Branch{..}))));
 }
 #[test]
 fn tagged_match_joins_branch_fallthrough_without_leaking_arm_locals(){
  let source=
   "main():Option<i64> -> x:i64=4, case x of 1 -> begin y:i64=1 end; _ -> begin z:i64=2 end end, return Some(x+1).";
  let f=lower(&celc_parser::parse(source).unwrap()).unwrap();
  assert!(f[0].blocks.iter().any(|b|matches!(b.exit,Some(Exit::Jump(_)))));
  let bad=
   "main():Option<i64> -> x:i64=1, case x of 1 -> begin y:i64=2 end; _ -> begin end end, return Some(y).";
  assert!(lower(&celc_parser::parse(bad).unwrap()).is_err());
 }
 #[test]
 fn tagged_match_rejects_duplicates_and_nonexhaustive_arms(){
  let invalid=[
   "main():Option<i64> -> case true of true -> begin return Some(1) end end.",
   "main():Option<i64> -> case 3 of 3 -> begin return Some(1) end end.",
   "main():Option<i64> -> case true of true -> begin return Some(1) end; true -> begin return Some(2) end; _ -> begin return None() end end.",
   "main():Option<i64> -> case 2 of _ -> begin return Some(3) end; 1 -> begin return None() end end.",
   "main():Option<i64> -> case true of true -> begin return Some(1) end; false -> begin return None() end; _ -> begin return Some(3) end end.",
   "main():Option<i64> -> case false of false -> begin return Some(1) end; true -> begin return None() end; _ -> begin return Some(3) end end.",
  ];
  for src in invalid{
   assert!(lower(&celc_parser::parse(src).unwrap()).is_err(),
    "bad tagged match was accepted: {src}");
  }
 }
 #[test]
 fn tagged_if_join_allows_following_code_without_cross_branch_registers(){
  let source=
   "main():Result<i64,bool> -> base:i64=2, if base==1  -> begin local:i64=5 end;   _ -> begin other:i64=6 end end,  return Ok(base+3).";
  let mir=lower(&celc_parser::parse(source).unwrap()).unwrap();
  assert!(mir[0].blocks.iter().any(|b|
   matches!(b.exit,Some(Exit::Jump(_)))));
  let signature=mir.iter().map(|f|(f.name.clone(),f.signature.clone()))
   .collect::<HashMap<_,_>>();
  assert!(verify(&mir[0],&signature).is_ok());
 }
 #[test]
 fn tagged_if_supports_one_early_return_and_one_fallthrough(){
  let source=
   "main():Option<i64> -> if false -> begin return None() end end,  n:i64=8,return Some(n).";
  let funcs=lower(&celc_parser::parse(source).unwrap()).unwrap();
  assert!(funcs[0].blocks.iter().any(|b|
   matches!(b.exit,Some(Exit::Jump(_)))));
 }
 #[test]
 fn lexical_block_local_does_not_escape_into_function_return(){
  let src="main():Option<i64> -> {x:i64=7},return Some(x).";
  assert!(lower(&celc_parser::parse(src).unwrap()).is_err());
 }
 #[test]
 fn tagged_branch_local_must_not_escape_join(){
  let source=
   "main():Option<i64> -> if true -> begin x:i64=7 end end,  return Some(x).";
  assert!(lower(&celc_parser::parse(source).unwrap()).is_err());
 }
 #[test]
 fn unreachable_code_after_exhaustive_tagged_if_is_rejected(){
  let src="main():Option<i64> -> if true -> begin return Some(1) end; _ -> begin return None() end end, return Some(2).";
  assert!(lower(&parse(src).unwrap()).is_err());
 }
 #[test]
 fn tagged_mir_rejects_intrinsic_function_name_shadowing(){
  let ast=parse(
   "Ok(v:i64):Result<i64,bool> -> return Err(true). main():Result<i64,bool> -> return Ok(7)."
  ).unwrap();
  assert!(lower(&ast).is_err());
 }
 #[test]
 fn verifier_rejects_undefined_register_and_cross_branch_use(){
  let ast=parse(
   "read():Result<i64,bool> -> return Ok(7). main():Result<i64,bool> -> n:i64=read()?,return Ok(n)."
  ).unwrap();
  let functions=lower(&ast).unwrap();
  let mut sigs=HashMap::new();
  for function in &functions{
   sigs.insert(function.name.clone(),function.signature.clone());
  }
  let original=functions.iter().find(|f|f.name=="main").unwrap();
  let mut undefined=original.clone();
  let missing=Reg(undefined.kinds.len());
  undefined.kinds.push(Kind::Scalar(Scalar::I64));
  let constructor=undefined.blocks.iter_mut()
   .flat_map(|block|block.operations.iter_mut())
   .find(|op|matches!(op,Op::Make{variant:Variant::Ok,..}))
   .expect("success constructor");
  if let Op::Make{payload,..}=constructor{*payload=Some(missing);}
  assert!(verify(&undefined,&sigs).is_err(),
   "dangling register cannot be read by LLVM");

  let mut cross_branch=original.clone();
  let failure_reg=cross_branch.blocks.iter()
   .flat_map(|b|b.operations.iter()).find_map(|op|match op{
    Op::Payload{dest,variant:Variant::Err,..}=>Some(*dest),_=>None
   }).expect("error branch payload");
  let success=cross_branch.blocks.iter_mut().find(|b|
   b.operations.iter().any(|op|matches!(op,Op::Make{
    variant:Variant::Ok,..}))).unwrap();
  let idx=success.operations.iter().position(|op|matches!(op,
   Op::Make{variant:Variant::Ok,..})).unwrap();
  // An error-branch-only bool value cannot be used to synthesize
  // another value on the success branch, even if scalar kinds match.
  let illegal=Reg(cross_branch.kinds.len());
  cross_branch.kinds.push(Kind::Scalar(Scalar::Bool));
  success.operations.insert(idx,Op::Not{dest:illegal,value:failure_reg});
  assert!(verify(&cross_branch,&sigs).is_err());
 }
 #[test]
 fn verifier_rejects_wrong_tagged_call_and_variant_without_sentinel_fallback(){
  let program=parse("get():Option<i64> -> return Some(2). main():Option<i64> -> v:i64=get()?,return Some(v).")
   .unwrap();
  let mut lowered=lower(&program).unwrap();
  let mut signatures=HashMap::new();
  for f in &lowered{
   signatures.insert(f.name.clone(),f.signature.clone());
  }
  let main=lowered.iter_mut().find(|f|f.name=="main").unwrap();
  let make=main.blocks.iter_mut().flat_map(|b|b.operations.iter_mut())
   .find(|op|matches!(op,Op::Make{variant:Variant::Some,..}))
   .expect("Some constructor");
  if let Op::Make{variant,..}=make{*variant=Variant::Err;}
  assert!(verify(main,&signatures).is_err());
 }
 #[test]
 fn mixed_scalar_and_tagged_function_calls_have_exact_mir_kinds(){
  let source=
   "add(x:i64,y:i64):i64 -> return x+y. twice(x:i64):i64 -> return add(x,x). load():Result<i64,bool> -> return Ok(twice(21)). main():Result<i64,bool> -> n:i64=load()?,return Ok(add(n,1)).";
  let functions=lower(&celc_parser::parse(source).unwrap()).unwrap();
  let add=functions.iter().find(|f|f.name=="add").unwrap();
  assert_eq!(add.signature.result,Kind::Scalar(Scalar::I64));
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  assert_eq!(main.signature.result,Kind::Sum(Sum::Result(
   Scalar::I64,Scalar::Bool
  )));
  assert!(main.blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Call{name,..} if name=="add")));
 }
 #[test]
 fn scalar_main_may_consume_tagged_helper_via_explicit_result_branch(){
  let source=
   "id(x:i64):i64 -> return x. main():Result<i64,bool> -> return Ok(id(7)).";
  assert!(lower(&celc_parser::parse(source).unwrap()).is_ok());
 }
 #[test]
 fn heterogeneous_calls_reject_implicit_sum_unwrap_and_try_in_scalar_function(){
  for source in [
   "read():Result<i64,bool> -> return Ok(9). main():i64 -> return read().",
   "read():Result<i64,bool> -> return Ok(9). main():i64 -> n:i64=read()?,return n.",
   "read():Option<i64> -> return Some(3). main():Result<i64,bool> -> return Ok(read()).",
   "read():Result<i64,bool> -> return Ok(9). main():Result<i64,bool> -> n:bool=read(),return Ok(1).",
  ]{
   let program=celc_parser::parse(source).unwrap();
   assert!(lower(&program).is_err(),
    "invalid scalar/tagged conversion should reject: {source}");
  }
 }
 #[test]
 fn scalar_function_may_forward_tagged_parameter_without_unwrapping(){
  let source=
   "scalar(value:Option<i64>):i64 -> return 7. main():Option<i64> -> return Some(scalar(None())).";
  let functions=lower(&celc_parser::parse(source).unwrap()).unwrap();
  let scalar=functions.iter().find(|f|f.name=="scalar").unwrap();
  assert_eq!(scalar.signature.result,Kind::Scalar(Scalar::I64));
  assert_eq!(scalar.signature.parameters,vec![
   Kind::Sum(Sum::Option(Scalar::I64))
  ]);
 }
 #[test]
 fn tagged_sum_values_can_be_locals_parameters_and_direct_returns(){
  let ast=parse(
   "read():Result<i64,bool> -> return Ok(7). forward(value:Result<i64,bool>):Result<i64,bool> -> return value. main():Result<i64,bool> -> initial:Result<i64,bool>=read(), copied:Result<i64,bool>=forward(initial), n:i64=copied?,return Ok(n+2)."
  ).unwrap();
  let funcs=lower(&ast).unwrap();
  let f=funcs.iter().find(|f|f.name=="forward").unwrap();
  assert_eq!(f.signature.parameters,vec![
   Kind::Sum(Sum::Result(Scalar::I64,Scalar::Bool))
  ]);
  let main=funcs.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Call{args,..} if args.len()==1)));
  assert!(main.blocks.iter().any(|b|matches!(b.exit,Some(Exit::Branch{..}))));
 }
 #[test]
 fn tagged_variant_as_argument_and_local_mismatch_fail_closed(){
  for source in [
   "f(x:Option<i64>):Option<i64> -> return x. main():Option<i64> -> return f(Ok(3)).",
   "f(x:Result<i64,bool>):Result<i64,bool> -> return x. main():Result<i64,bool> -> return f(Err(3)).",
   "main():Option<i64> -> x:Result<i64,bool>=Some(3),return None().",
   "main():Result<i64,bool> -> n:i64=3,return n.",
  ]{
   assert!(lower(&parse(source).unwrap()).is_err(),
    "invalid sum argument/local accepted: {source}");
  }
 }
 #[test]
 fn integer_assignment_remains_supported_in_tagged_mir(){
  let src="main():Result<i64,bool> -> n:i64=2, n+=3,return Ok(n).";
  let result=lower(&parse(src).unwrap()).unwrap();
  assert!(result[0].blocks.iter().flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Add{..})));
 }
 #[test]
 fn mismatch_or_unsupported_expression_fails_closed(){
  for src in [
   "a():Result<i64,bool> -> return Ok(1). b():Result<i64,i64> -> n:i64=a()?,return Ok(n).",
   "a():Option<i64> -> return Some(1). b():Result<i64,bool> -> n:i64=a()?,return Ok(n).",
   "main():Result<i64,bool> -> n:Option<i64>=None(), n+=Some(3),return Ok(5).",
  ]{
   assert!(lower(&parse(src).unwrap()).is_err(),"{src}");
  }
 }
}
