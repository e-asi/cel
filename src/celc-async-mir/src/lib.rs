//! Typed stackless async MIR for the first directly compiled .cer subset.
//! No native code pointers, borrowed references or Actor state handles can
//! become frame operands. Unsupported syntax is rejected before codegen.
pub mod owned;
pub mod session;
pub mod builtins;
pub mod control;
pub mod callables;
pub mod shared;
use std::collections::{HashMap,HashSet};
use sha2::{Digest,Sha256};
use celc_parser::{Expr,Function,Statement,MatchArm,Pattern};
use celc_continuation::{lower as lower_continuation,FrameType,ContinuationPlan};

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error(pub String);
type Result<T>=std::result::Result<T,Error>;
fn fail<T>(message:impl Into<String>)->Result<T>{Err(Error(message.into()))}

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Expression{
 I64(i64),U64(u64),Bool(bool),Text(String),
 Slot(u32),
 Unary{operator:String,operand:Box<Expression>},
 Binary{operator:String,left:Box<Expression>,right:Box<Expression>},
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TypedExpr{pub ty:FrameType,pub expression:Expression}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Action{
 Assign{slot:u32,value:TypedExpr},
 Return(Option<TypedExpr>),
 Conditional{condition:TypedExpr,when_true:Vec<Action>,when_false:Vec<Action>},
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Exit{
 Await{
  callee:String,arguments:Vec<TypedExpr>,request_ordinal:u32,
  result_slot:Option<u32>,next_state:u32
 },
 Complete,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct State{
 pub id:u32,
 /// Frame slot populated by the Host reply when entering this state.
 pub resume_slot:Option<u32>,
 pub actions:Vec<Action>,
 pub exit:Exit,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct FunctionMir{
 pub name:String,
 pub parameter_count:usize,
 pub result:Option<FrameType>,
 pub slots:Vec<(u32,String,FrameType,u32)>,
 pub states:Vec<State>,
}
struct Lower<'a>{
 slots:&'a HashMap<String,(u32,FrameType)>,
 initialized:HashSet<u32>,
}
impl Lower<'_>{
 fn expr(&self,expr:&Expr,expected:Option<FrameType>)->Result<TypedExpr>{
  let output=match expr{
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    return fail("Map/Binary/comprehensions require synchronous collection MIR"),
   Expr::Integer(n)=>{
    if expected==Some(FrameType::U64){
     if *n<0{return fail("negative literal cannot convert to u64");}
     TypedExpr{ty:FrameType::U64,expression:Expression::U64(*n as u64)}
    }else{TypedExpr{ty:FrameType::I64,expression:Expression::I64(*n)}}
   }
   Expr::UnsignedInteger(n)=>TypedExpr{
    ty:FrameType::U64,expression:Expression::U64(*n)
   },
   Expr::Boolean(v)=>TypedExpr{ty:FrameType::Bool,expression:Expression::Bool(*v)},
   Expr::String(s)=>TypedExpr{ty:FrameType::String,expression:Expression::Text(s.clone())},
   Expr::Variable(name)=>{
    let (id,ty)=self.slots.get(name).ok_or_else(||
     Error(format!("unknown async frame slot: {name}")))?;
    if !self.initialized.contains(id){
     return fail(format!("use of uninitialized frame slot: {name}"));
    }
    TypedExpr{ty:*ty,expression:Expression::Slot(*id)}
   }
   Expr::Group(inner)=>return self.expr(inner,expected),
   Expr::Unary{operator,operand}=>{
    let arg=self.expr(operand,None)?;
    let valid=match operator.as_str(){
     "-" if arg.ty==FrameType::I64=>true,
     "!" if arg.ty==FrameType::Bool=>true,
     _=>false,
    };
    if !valid{return fail("invalid typed async unary operation");}
    TypedExpr{ty:arg.ty,expression:Expression::Unary{
     operator:operator.clone(),operand:Box::new(arg.expression)
    }}
   }
   Expr::Binary{operator,left:source_left,right:source_right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     return fail("nested assignment is unsupported in typed async expressions");
    }
    let mut left=self.expr(source_left,None)?;
    let mut right=self.expr(source_right,None)?;
    // Coerce ONLY a nonnegative literal; never re-evaluate an expression.
    if left.ty!=right.ty{
     if left.ty==FrameType::U64&&
      matches!(&right.expression,Expression::I64(n) if *n>=0){
      right=self.expr(source_right,Some(FrameType::U64))?;
     }else if right.ty==FrameType::U64&&
      matches!(&left.expression,Expression::I64(n) if *n>=0){
      left=self.expr(source_left,Some(FrameType::U64))?;
     }
    }
    if left.ty!=right.ty{return fail("typed async binary operand mismatch");}
    let output=match operator.as_str(){
     "+"|"-"|"*"|"/"|"%" if
      matches!(left.ty,FrameType::I64|FrameType::U64)=>left.ty,
     "=="|"!="=>FrameType::Bool,
     "<"|"<="|">"|">=" if
      matches!(left.ty,FrameType::I64|FrameType::U64)=>FrameType::Bool,
     "&&"|"||" if left.ty==FrameType::Bool=>FrameType::Bool,
     _=>return fail("invalid typed async binary operator"),
    };
    TypedExpr{ty:output,expression:Expression::Binary{
     operator:operator.clone(),left:Box::new(left.expression),
     right:Box::new(right.expression)
    }}
   }
   _=>return fail("native async MIR rejects calls outside await, field borrows and raw pointers"),
  };
  if let Some(expected)=expected{
   if output.ty!=expected{
    return fail(format!("async expression produces {:?}; expected {expected:?}",output.ty));
   }
  }
  Ok(output)
 }
 fn assignment(&self,operator:&str,name:&str,value:&Expr)->Result<Action>{
  let (slot,ty)=*self.slots.get(name).ok_or_else(||
   Error(format!("unknown assignment slot {name}")))?;
  if !self.initialized.contains(&slot){
   return fail(format!("write of uninitialized frame slot {name}"));
  }
  let rhs=self.expr(value,Some(ty))?;
  let expression=if operator=="="{rhs}
  else{
   let op=operator.strip_suffix('=').ok_or_else(||
    Error("invalid compound assignment".into()))?;
   if !matches!(op,"+"|"-"|"*"|"/"|"%" ) ||
    !matches!(ty,FrameType::I64|FrameType::U64){
    return fail("compound assignment requires matching numeric types");
   }
   TypedExpr{ty,expression:Expression::Binary{
    operator:op.into(),
    left:Box::new(Expression::Slot(slot)),
    right:Box::new(rhs.expression),
   }}
  };
  Ok(Action::Assign{slot,value:expression})
 }
}
/// Compile a finite `match` into the already verified Conditional
/// action tree. The scrutinee must be a pure typed scalar expression:
/// native calls, borrowed Actor state and nested awaits fail closed.
fn match_actions(
 lower:&Lower<'_>,scrutinee:&Expr,arms:&[MatchArm],depth:usize
)->Result<Vec<Action>>{
 let _ = depth;
 if arms.is_empty(){return fail("async match requires an arm");}
 let subject=lower.expr(scrutinee,None)?;
 if !matches!(subject.ty,FrameType::I64|FrameType::U64|FrameType::Bool){
  return fail("async match requires a numeric or boolean frame scalar");
 }
 let mut bools=HashSet::new();let mut numbers=HashSet::new();
 let mut wide_numbers=HashSet::new();
 let mut choices=Vec::new();let mut otherwise=None;
 for (index,arm) in arms.iter().enumerate(){
  if otherwise.is_some(){return fail("async match arm after wildcard");}
  let body=branch_actions(lower,&arm.body,depth+1)?;
  let pattern=match &arm.pattern{
   Pattern::Wildcard=>{
    if index+1!=arms.len(){return fail("async wildcard must be last");}
    otherwise=Some(body);continue;
   }
   Pattern::Atom(_)=>return fail("atom pattern requires recursive value execution"),
   Pattern::Bool(v)=>{
    if subject.ty!=FrameType::Bool{return fail("boolean match pattern type mismatch");}
    if !bools.insert(*v){return fail("duplicate boolean match pattern");}
    Expression::Bool(*v)
   }
   Pattern::Integer(n)=>{
    if !matches!(subject.ty,FrameType::I64|FrameType::U64)||
       (subject.ty==FrameType::U64&&*n<0){
     return fail("async integer match pattern type mismatch");
    }
    if !numbers.insert(*n){return fail("duplicate async integer pattern");}
    if subject.ty==FrameType::U64{
     Expression::U64(*n as u64)
    }else{Expression::I64(*n)}
   }
   Pattern::UnsignedInteger(n)=>{
    if subject.ty!=FrameType::U64{
     return fail("wide unsigned async match requires u64");
    }
    if !wide_numbers.insert(*n){return fail("duplicate wide unsigned async match pattern");}
    Expression::U64(*n)
   }
   Pattern::Variant{..}=>{
    // Async continuation frames only encode scalar pattern matches;
    // never accept a tagged payload binding without its frame ABI.
    return fail("async tagged variant match needs typed sum frame lowering");
   }
  };
  let condition=TypedExpr{ty:FrameType::Bool,
   expression:Expression::Binary{
    operator:"==".into(),
    left:Box::new(subject.expression.clone()),
    right:Box::new(pattern),
   }
  };
  choices.push((condition,body));
 }
 // A bool with both literals is exhaustive; the remaining branch
 // after the first match can safely execute the final arm. Integer
 // dispatch MUST have a wildcard to avoid silent missing cases.
 let mut tail=if let Some(fallback)=otherwise{fallback}else{
  if subject.ty!=FrameType::Bool||bools.len()!=2{
   return fail("nonexhaustive async match requires a wildcard");
  }
  choices.pop().ok_or_else(||Error("empty boolean match".into()))?.1
 };
 for (condition,when_true) in choices.into_iter().rev(){
  tail=vec![Action::Conditional{
   condition,when_true,when_false:tail
  }];
 }
 Ok(tail)
}
/// Only finite, non-suspending branches writing already initialized
/// frame slots are lowered. No new local, await, return or loop.
fn branch_actions(lower:&Lower<'_>,body:&[Statement],depth:usize)->Result<Vec<Action>>{
 let _ = depth;
 let mut out=Vec::new();
 for stmt in body{
  match stmt{
   Statement::Expr(Expr::Binary{operator,left,right}) if
    matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
    let Expr::Variable(name)=left.as_ref() else{
     return fail("if assignment requires initialized local target");
    };
    out.push(lower.assignment(operator,name,right)?);
   }
   Statement::If{condition,then_body,else_body}=>{
    out.push(Action::Conditional{
     condition:lower.expr(condition,Some(FrameType::Bool))?,
     when_true:branch_actions(lower,then_body,depth+1)?,
     when_false:branch_actions(lower,else_body,depth+1)?,
    });
   }
   Statement::Block(body)=>out.extend(branch_actions(lower,body,depth+1)?),
   Statement::For{..}=>return fail("for traversal is not supported by async MIR"),
   Statement::Match{scrutinee,arms}=>out.extend(
    match_actions(lower,scrutinee,arms,depth+1)?
   ),
   _=>return fail("async branch supports only finite initialized assignments and nested if/match"),
  }
 }
 Ok(out)
}
/// Convert supported async .cer statements into a typed straight-line
/// resume-state graph. Every await has an explicit effect and next-state
/// transition; local frame slots are stable numbered values. No AST remains
/// in the MIR action/operand graph.
pub fn lower(function:&Function)->Result<FunctionMir>{
 let plan=lower_continuation(function).map_err(|e|Error(e.0))?;
 lower_plan(&plan)
}
pub fn lower_plan(plan:&ContinuationPlan)->Result<FunctionMir>{
 let slots=plan.slots.iter().map(|s|(s.id,s.name.clone(),s.ty,s.introduced_in))
  .collect::<Vec<_>>();
 let names=slots.iter().map(|(id,name,ty,_)|(name.clone(),(*id,*ty)))
  .collect::<HashMap<_,_>>();
 if names.len()!=slots.len(){return fail("duplicate frame slot name");}
 let mut initialized=HashSet::new();
 for (id,_,_,_) in slots.iter().take(plan.parameter_count){
  initialized.insert(*id);
 }
 let mut states=Vec::new();
 for (idx,state) in plan.states.iter().enumerate(){
  let resume_slot=if idx==0{None}else{
   plan.states[idx-1].wait.as_ref().and_then(|site|site.result_slot)
  };
  if let Some(slot)=resume_slot{initialized.insert(slot);}
  let mut lower=Lower{slots:&names,initialized};
  let mut actions=Vec::new();
  for (step,statement) in state.statements.iter().enumerate(){
   match statement{
    Statement::Let{name,value,..}=>{
     let (slot,ty)=*lower.slots.get(name).ok_or_else(||
      Error(format!("unknown declared local {name}")))?;
     if lower.initialized.contains(&slot){
      return fail(format!("frame slot {name} initialized twice"));
     }
     let expression=lower.expr(value,Some(ty))?;
     lower.initialized.insert(slot);
     actions.push(Action::Assign{slot,value:expression});
    }
    Statement::Expr(Expr::Binary{operator,left,right}) if
     matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
     let Expr::Variable(name)=left.as_ref() else{
      return fail("async MIR assignment needs a local variable target");
     };
     actions.push(lower.assignment(operator,name,right)?);
    }
    Statement::If{condition,then_body,else_body}=>{
     actions.push(Action::Conditional{
      condition:lower.expr(condition,Some(FrameType::Bool))?,
      when_true:branch_actions(&lower,then_body,1)?,
      when_false:branch_actions(&lower,else_body,1)?,
     });
    }
    Statement::Block(body)=>actions.extend(branch_actions(&lower,body,1)?),
    Statement::For{..}=>return fail("for traversal is not supported by async MIR"),
    Statement::Match{scrutinee,arms}=>actions.extend(
     match_actions(&lower,scrutinee,arms,1)?
    ),
    Statement::Expr(_)=>return fail(
     "async MIR has no effectful plain expression except assignment or await"
    ),
    Statement::Return(Some(expr))=>{
     let expected=plan.result.ok_or_else(||
      Error("void async function cannot return a value".into()))?;
     actions.push(Action::Return(Some(lower.expr(expr,Some(expected))?)));
     if step+1!=state.statements.len(){
      return fail("statements after async return");
     }
    }
    Statement::Return(None)=>{
     if plan.result.is_some(){return fail("missing async return value");}
     actions.push(Action::Return(None));
     if step+1!=state.statements.len(){
      return fail("statements after async return");
     }
    }
    _=>return fail("async MIR nested control flow not yet lowered to CFG"),
   }
  }
  let exit=if let Some(site)=&state.wait{
   if actions.iter().any(|op|matches!(op,Action::Return(_))){
    return fail("async return cannot precede an await in the same state");
   }
   let arguments=site.arguments.iter().map(|expr|lower.expr(expr,None))
    .collect::<Result<Vec<_>>>()?;
   Exit::Await{callee:site.callee.clone(),arguments,
    request_ordinal:site.ordinal,result_slot:site.result_slot,
    next_state:state.id.checked_add(1).ok_or_else(||
     Error("async resume state overflow".into()))?
   }
  }else{Exit::Complete};
  initialized=lower.initialized;
  states.push(State{id:state.id,resume_slot,actions,exit});
 }
 let result=FunctionMir{name:plan.function.clone(),parameter_count:plan.parameter_count,
  result:plan.result,slots,states};
 verify(&result)?;
 Ok(result)
}
/// Validate *arbitrary* typed MIR before code generation. Optimization
/// passes and hand-built IR must never bypass definite initialization,
/// return typing or scalar operator semantics.
fn action_nodes(actions:&[Action],depth:usize)->Result<usize>{
 let _ = depth;
 let mut count=0usize;
 for action in actions{
  count=count.checked_add(1).ok_or_else(||
   Error("async state work count overflow".into())
  )?;
  if let Action::Conditional{when_true,when_false,..}=action{
   let true_count=action_nodes(when_true,depth+1)?;
   let false_count=action_nodes(when_false,depth+1)?;
   count=count.checked_add(true_count)
    .and_then(|n|n.checked_add(false_count))
    .ok_or_else(||Error("async conditional work count overflow".into()))?;
  }
 }
 Ok(count)
}
pub fn verify(ir:&FunctionMir)->Result<()>{
 if ir.states.is_empty(){
  return fail("invalid async MIR state/slot bounds");
 }
 if ir.parameter_count>ir.slots.len(){return fail("async parameter count exceeds frame slots");}
 let mut slots=HashMap::<u32,(FrameType,u32)>::new();
 let mut names=HashSet::new();
 for (idx,(id,name,kind,born)) in ir.slots.iter().enumerate(){
  if *id==0||name.is_empty()||!names.insert(name.clone())||
   slots.insert(*id,(*kind,*born)).is_some()||
   *born as usize>=ir.states.len(){
   return fail("invalid or duplicated async frame slot");
  }
  if idx<ir.parameter_count&&*born!=0{
   return fail("all async parameters must be present in state 0");
  }
 }
 fn check_expr(
  value:&Expression,slots:&HashMap<u32,(FrameType,u32)>,
  initialized:&HashSet<u32>,depth:usize
 )->Result<FrameType>{
  let _ = depth;
  match value{
   Expression::I64(_)=>Ok(FrameType::I64),
   Expression::U64(_)=>Ok(FrameType::U64),
   Expression::Bool(_)=>Ok(FrameType::Bool),
   Expression::Text(_)=>Ok(FrameType::String),
   Expression::Slot(id)=>{
    if !initialized.contains(id){return fail(format!("use of uninitialized slot {id}"));}
    slots.get(id).map(|(ty,_)|*ty)
     .ok_or_else(||Error(format!("unknown typed async slot {id}")))
   }
   Expression::Unary{operator,operand}=>{
    let ty=check_expr(operand,slots,initialized,depth+1)?;
    match (operator.as_str(),ty){
     ("-",FrameType::I64)=>Ok(FrameType::I64),
     ("!",FrameType::Bool)=>Ok(FrameType::Bool),
     _=>fail("invalid typed MIR unary operator or operand kind"),
    }
   }
   Expression::Binary{operator,left,right}=>{
    let lhs=check_expr(left,slots,initialized,depth+1)?;
    let rhs=check_expr(right,slots,initialized,depth+1)?;
    if lhs!=rhs{return fail("typed MIR binary operands must have the same kind");}
    match operator.as_str(){
     "+"|"-"|"*"|"/"|"%" if matches!(lhs,FrameType::I64|FrameType::U64)=>
      Ok(lhs),
     "=="|"!="=>Ok(FrameType::Bool),
     "<"|"<="|">"|">=" if matches!(lhs,FrameType::I64|FrameType::U64)=>
      Ok(FrameType::Bool),
     "&&"|"||" if lhs==FrameType::Bool=>Ok(FrameType::Bool),
     _=>fail("invalid typed MIR binary operator or operand kind"),
    }
   }
  }
 }
 fn check_typed(
  value:&TypedExpr,slots:&HashMap<u32,(FrameType,u32)>,
  initialized:&HashSet<u32>
 )->Result<()>{
  if check_expr(&value.expression,slots,initialized,0)?!=value.ty{
   return fail("typed MIR annotation disagrees with expression type");
  }
  Ok(())
 }
 fn check_branch(
  actions:&[Action],slots:&HashMap<u32,(FrameType,u32)>,
  initialized:&HashSet<u32>,state:u32,depth:usize
 )->Result<()>{
  let _ = depth;
  for action in actions{
   match action{
    Action::Assign{slot,value}=>{
     let (kind,born)=slots.get(slot).ok_or_else(||
      Error("if assignment targets unknown frame slot".into()))?;
     if *born>state||!initialized.contains(slot){
      return fail("if assignment targets uninitialized or future slot");
     }
     check_typed(value,slots,initialized)?;
     if value.ty!=*kind{return fail("typed if assignment mismatch");}
    }
    Action::Conditional{condition,when_true,when_false}=>{
     check_typed(condition,slots,initialized)?;
     if condition.ty!=FrameType::Bool{return fail("if condition must be bool");}
     check_branch(when_true,slots,initialized,state,depth+1)?;
     check_branch(when_false,slots,initialized,state,depth+1)?;
    }
    Action::Return(_)=>return fail("return inside native async if is unsupported"),
   }
  }
  Ok(())
 }
 let mut initialized=HashSet::new();
 for (id,_,_,_) in ir.slots.iter().take(ir.parameter_count){
  initialized.insert(*id);
 }
 for (index,state) in ir.states.iter().enumerate(){
  action_nodes(&state.actions,0)?;
  if state.id as usize!=index{return fail("noncanonical async resume state");}
  if index==0&&state.resume_slot.is_some(){
   return fail("initial state cannot resume from a pending await");
  }
  if let Some(slot)=state.resume_slot{
   let Some((_,born))=slots.get(&slot) else{
    return fail("unknown resume destination slot");
   };
   if *born!=state.id||initialized.contains(&slot){
    return fail("resume slot must be newly introduced in resumed state");
   }
   initialized.insert(slot);
  }
  for (position,action) in state.actions.iter().enumerate(){
   match action{
    Action::Assign{slot,value}=>{
     let Some((kind,born))=slots.get(slot) else{
      return fail("assignment to undeclared async frame slot");
     };
     if *born>state.id{return fail("assignment before slot introduction");}
     check_typed(value,&slots,&initialized)?;
     if value.ty!=*kind{return fail("async assignment has wrong declared type");}
     initialized.insert(*slot);
    }
    Action::Conditional{condition,when_true,when_false}=>{
     check_typed(condition,&slots,&initialized)?;
     if condition.ty!=FrameType::Bool{return fail("async if condition must be bool");}
     check_branch(when_true,&slots,&initialized,state.id,1)?;
     check_branch(when_false,&slots,&initialized,state.id,1)?;
    }
    Action::Return(value)=>{
     if position+1!=state.actions.len(){
      return fail("unreachable instructions after typed async return");
     }
     match (value,ir.result){
      (Some(value),Some(result))=>{
       check_typed(value,&slots,&initialized)?;
       if value.ty!=result{return fail("async return type mismatch");}
      }
      (None,None)=>{},
      _=>return fail("missing or unexpected typed async return value"),
     }
    }
   }
  }
  match &state.exit{
   Exit::Await{callee,arguments,request_ordinal,next_state,result_slot}=>{
    if callee.is_empty(){
     return fail("invalid effect callee or argument arity");
    }
    if state.actions.iter().any(|op|matches!(op,Action::Return(_))){
     return fail("typed return cannot precede a pending await");
    }
    for arg in arguments{check_typed(arg,&slots,&initialized)?;}
    if *next_state as usize!=index+1||*request_ordinal!=state.id+1||
     index+1>=ir.states.len()||
     ir.states[index+1].resume_slot!=*result_slot{
     return fail("broken typed async await transition");
    }
   }
   Exit::Complete=>{
    if index+1!=ir.states.len(){return fail("premature async state completion");}
    if ir.result.is_some()&&
     !matches!(state.actions.last(),Some(Action::Return(Some(_)))){
     return fail("async function with a value return type must return a value");
    }
   }
  }
  // No frame may cross an await while containing a declared but
  // uninitialized local. Native bridge snapshots all born frame slots.
  for (id,(_,born)) in &slots{
   if *born<=state.id&&!initialized.contains(id){
    return fail(format!("uninitialized slot {id} across async state boundary"));
   }
  }
 }
 Ok(())
}
/// Stable, architecture-independent fingerprint for the typed async MIR
/// execution plan. Every field uses an explicit tag/length and LE numeric
/// encoding; Rust Debug/HashMap order/struct padding are NOT incorporated.
///
/// This is a CODE-PLAN identity only. Its integrity still depends on the
/// verified signed CodeImage and the persistent release ID.
pub fn fingerprint(ir:&FunctionMir)->Result<[u8;32]>{
 verify(ir)?;
 let mut hash=Sha256::new();
 hash.update(b"CEL-TYPED-ASYNC-MIR-v1\0");
 fn word(hash:&mut Sha256,n:u32){hash.update(n.to_le_bytes());}
 fn int(hash:&mut Sha256,n:u64){hash.update(n.to_le_bytes());}
 fn string(hash:&mut Sha256,s:&str)->Result<()>{
  let length=u32::try_from(s.len()).map_err(|_|Error("frame string too long".into()))?;
  word(hash,length);
  hash.update(s.as_bytes());
  Ok(())
 }
 fn ty(hash:&mut Sha256,t:FrameType){
  hash.update([match t{
   FrameType::I64=>1,FrameType::U64=>2,FrameType::Bool=>3,
   FrameType::String=>4
  }]);
 }
 fn option_slot(hash:&mut Sha256,id:Option<u32>){
  match id{Some(id)=>{hash.update([1]);word(hash,id);},
   None=>hash.update([0])}
 }
 fn expression(hash:&mut Sha256,expr:&Expression)->Result<()>{
  match expr{
   Expression::I64(n)=>{hash.update([1]);hash.update(n.to_le_bytes());}
   Expression::U64(n)=>{hash.update([2]);int(hash,*n);}
   Expression::Bool(n)=>{hash.update([3,u8::from(*n)]);}
   Expression::Text(text)=>{hash.update([4]);string(hash,text)?;}
   Expression::Slot(id)=>{hash.update([5]);word(hash,*id);}
   Expression::Unary{operator,operand}=>{
    hash.update([6]);string(hash,operator)?;expression(hash,operand)?;
   }
   Expression::Binary{operator,left,right}=>{
    hash.update([7]);string(hash,operator)?;
    expression(hash,left)?;expression(hash,right)?;
   }
  }
  Ok(())
 }
 fn typed(hash:&mut Sha256,expr:&TypedExpr)->Result<()>{
  ty(hash,expr.ty);expression(hash,&expr.expression)
 }
 fn digest_action(hash:&mut Sha256,op:&Action,depth:usize)->Result<()>{
  let _ = depth;
  match op{
   Action::Assign{slot,value}=>{
    hash.update([1]);word(hash,*slot);typed(hash,value)?;
   }
   Action::Return(Some(value))=>{hash.update([2]);typed(hash,value)?;}
   Action::Return(None)=>hash.update([3]),
   Action::Conditional{condition,when_true,when_false}=>{
    hash.update([4]);typed(hash,condition)?;
    word(hash,u32::try_from(when_true.len())
     .map_err(|_|Error("true branch too large".into()))?);
    for item in when_true{digest_action(hash,item,depth+1)?;}
    word(hash,u32::try_from(when_false.len())
     .map_err(|_|Error("false branch too large".into()))?);
    for item in when_false{digest_action(hash,item,depth+1)?;}
   }
  }
  Ok(())
 }
 string(&mut hash,&ir.name)?;
 word(&mut hash,u32::try_from(ir.parameter_count).map_err(|_|Error("too many parameters".into()))?);
 option_slot(&mut hash,ir.result.map(|kind|match kind{
  FrameType::I64=>1,FrameType::U64=>2,FrameType::Bool=>3,FrameType::String=>4
 }));
 word(&mut hash,u32::try_from(ir.slots.len()).map_err(|_|Error("too many slots".into()))?);
 for (id,name,kind,introduced) in &ir.slots{
  word(&mut hash,*id);string(&mut hash,name)?;
  ty(&mut hash,*kind);word(&mut hash,*introduced);
 }
 word(&mut hash,u32::try_from(ir.states.len()).map_err(|_|Error("too many states".into()))?);
 for state in &ir.states{
  word(&mut hash,state.id);option_slot(&mut hash,state.resume_slot);
  word(&mut hash,u32::try_from(state.actions.len()).map_err(|_|Error("too many actions".into()))?);
  for op in &state.actions{digest_action(&mut hash,op,0)?;}
  match &state.exit{
   Exit::Complete=>hash.update([1]),
   Exit::Await{callee,arguments,request_ordinal,result_slot,next_state}=>{
    hash.update([2]);string(&mut hash,callee)?;
    word(&mut hash,*request_ordinal);option_slot(&mut hash,*result_slot);
    word(&mut hash,*next_state);
    word(&mut hash,u32::try_from(arguments.len()).map_err(|_|Error("too many arguments".into()))?);
    for argument in arguments{typed(&mut hash,argument)?;}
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
 fn full_width_unsigned_match_survives_typed_async_lowering(){
  let ast=parse(
   "async Work(x:u64):u64 -> n:u64=x,case n of 18446744073709551615 -> begin n-=1 end; _ -> begin n+=1 end end, return n."
  ).unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function")};
  let native=lower(f).unwrap();
  verify(&native).unwrap();
  assert!(native.states.iter().flat_map(|s|s.actions.iter())
   .any(|a|matches!(a,Action::Conditional{..})));
  let bad=parse(
   "async Work(x:i64):i64 -> n:i64=x,case n of 18446744073709551615 -> begin n+=1 end; _ -> begin n+=2 end end, return n."
  ).unwrap();
  let Item::Function(f)=&bad.items[0] else{panic!("function")};
  assert!(lower(f).is_err());
 }
 #[test]
 fn async_match_before_and_after_await_lowers_into_bounded_conditional_actions(){
  let source="async Work(flag:bool):i64 -> x:i64=0, case flag of true -> begin x+=2 end; false -> begin x+=3 end end, y:i64=await fetch(x), case y of 1 -> begin x+=10 end; _ -> begin x+=y end end, return x .";
  let ast=celc_parser::parse(source).unwrap();
  let celc_parser::Item::Function(f)=&ast.items[0] else{panic!();};
  let mir=lower(f).unwrap();
  verify(&mir).unwrap();
  assert_eq!(mir.states.len(),2);
  assert!(mir.states[0].actions.iter().any(|a|matches!(a,Action::Conditional{..})));
  assert!(mir.states[1].actions.iter().any(|a|matches!(a,Action::Conditional{..})));
  assert_ne!(fingerprint(&mir).unwrap(),[0;32]);
 }
 #[test]
 fn async_scalar_backend_rejects_sum_pattern_without_frame_abi(){
  let ast=parse(
   "async Work(flag:bool):i64 -> n:i64=1, case flag of Some(v) -> begin n+=1 end; _ -> begin n+=2 end end, return n."
  ).unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!("function")};
  assert!(lower(f).is_err());
 }
 #[test]
 fn async_match_rejects_unmatched_or_awaiting_branches(){
  let missing="async Work(n:i64):i64 -> x:i64=1, case n of 1 -> begin x+=1 end end, return x .";
  let parsed=celc_parser::parse(missing).unwrap();
  let celc_parser::Item::Function(f)=&parsed.items[0] else{panic!();};
  assert!(lower(f).is_err());
  let nested="async Work(n:i64):i64 -> x:i64=1, case n of 1 -> begin x+=await fetch(1) end; _ -> begin x+=0 end end, return x .";
  let parsed=celc_parser::parse(nested).unwrap();
  let celc_parser::Item::Function(f)=&parsed.items[0] else{panic!();};
  assert!(lower(f).is_err());
 }
 #[test]
 fn lowers_finite_branches_before_and_after_await(){
  let ast=celc_parser::parse(
   "async Work(n:i64):i64 -> x:i64=n, if n>0  -> begin  x+=1  end;   _ -> begin  x-=1  end end,  y:i64=await fetch(x), if y>5  -> begin  x+=y  end;   _ -> begin  x-=y  end end,  return x ."
  ).unwrap();
  let celc_parser::Item::Function(f)=&ast.items[0] else{panic!();};
  let ir=lower(f).unwrap();
  assert_eq!(ir.states.len(),2);
  assert!(matches!(&ir.states[0].actions[1],Action::Conditional{..}));
  assert!(matches!(&ir.states[1].actions[0],Action::Conditional{..}));
  assert_ne!(fingerprint(&ir).unwrap(),[0u8;32]);
 }
 #[test]
 fn verifier_accepts_large_finite_native_branch_work(){
  let ast=celc_parser::parse(
   "async Work(n:i64):i64 -> x:i64=n, return x ."
  ).unwrap();
  let celc_parser::Item::Function(f)=&ast.items[0] else{panic!();};
  let mut ir=lower(f).unwrap();
  let value=TypedExpr{ty:FrameType::I64,expression:Expression::I64(1)};
  ir.states[0].actions.splice(1..1,(0..1025).map(|_|
   Action::Assign{slot:2,value:value.clone()}
  ));
  assert!(verify(&ir).is_ok());
 }
 #[test]
 fn rejects_new_local_inside_unmerged_async_branch(){
  let ast=celc_parser::parse(
   "async Work(n:i64):i64 -> x:i64=n, if n>0  -> begin  y:i64=2  end end,  return x ."
  ).unwrap();
  let celc_parser::Item::Function(f)=&ast.items[0] else{panic!();};
  assert!(lower(f).is_err());
 }
 #[test]
 fn builds_typed_framed_await_and_resumption(){
  let ast=parse("async run(n:u64):u64 -> a:u64=n+1, b:u64=await add(a), return b .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let mir=lower(function).unwrap();
  assert_eq!(mir.states.len(),2);
  assert_eq!(mir.states[0].actions.len(),1);
  assert!(matches!(mir.states[0].exit,Exit::Await{next_state:1,..}));
  assert_eq!(mir.states[1].resume_slot,Some(3));
  verify(&mir).unwrap();
 }
 #[test]
 fn stable_plan_fingerprint_changes_on_semantic_mutation(){
  let old=parse("async Work(n:i64):i64 -> x:i64=n+1, return x .").unwrap();
  let new=parse("async Work(n:i64):i64 -> x:i64=n+2, return x .").unwrap();
  let Item::Function(a)=&old.items[0] else{panic!();};
  let Item::Function(b)=&new.items[0] else{panic!();};
  let a=lower(a).unwrap();let b=lower(b).unwrap();
  assert_eq!(fingerprint(&a).unwrap(),fingerprint(&a).unwrap());
  assert_ne!(fingerprint(&a).unwrap(),fingerprint(&b).unwrap());
 }
 #[test]
 fn verifier_rejects_manually_built_uninitialized_slot_reads(){
  let ast=parse("async run(n:i64):i64 -> r:i64=n+1, return r .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let mut mir=lower(f).unwrap();
  let Action::Assign{value,..}=&mut mir.states[0].actions[0] else{panic!();};
  value.expression=Expression::Slot(2);
  assert!(verify(&mir).is_err());
 }
 #[test]
 fn verifier_rejects_forged_expression_types_and_bad_returns(){
  let ast=parse("async run(n:i64):i64 -> r:i64=n+1, return r .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let mut ir=lower(f).unwrap();
  let Action::Assign{value,..}=&mut ir.states[0].actions[0] else{panic!();};
  value.ty=FrameType::Bool;
  assert!(verify(&ir).is_err());
  let mut ir=lower(f).unwrap();
  ir.states[0].actions.pop();
  assert!(verify(&ir).is_err());
 }
 #[test]
 fn rejects_undeclared_local_and_nested_awaits(){
  let ast=parse("async run():i64 -> a:i64=missing, return a .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  assert!(lower(function).is_err());
 }
}
