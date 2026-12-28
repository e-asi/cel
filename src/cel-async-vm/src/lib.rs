//! Source-level stackless continuation executor for the early async subset.
//! It demonstrates real suspension/resume without blocking an Actor worker.
//! No native guest coroutine ABI or live Actor scheduler dispatch is wired yet.
use std::collections::{BTreeMap,HashMap,HashSet};
use std::sync::{Arc,Mutex,MutexGuard};
use cel_coro::{Budget,Continuation,Event,Step};
use cel_schema::{decode,encode,Value};
use celc_continuation::{verify,ContinuationPlan,FrameType};
use celc_parser::{Expr,Statement};

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AwaitRequest{
 pub request_id:u64,
 pub callee:String,
 pub arguments:Vec<Value>,
}
#[derive(Clone)]
pub struct RequestOutbox(Arc<Mutex<Option<AwaitRequest>>>);
impl RequestOutbox{
 pub fn take(&self)->Option<AwaitRequest>{
  self.0.lock().unwrap_or_else(|p|p.into_inner()).take()
 }
}
fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
 mutex.lock().unwrap_or_else(|p|p.into_inner())
}
fn type_matches(value:&Value,ty:FrameType)->bool{
 matches!((value,ty),
  (Value::I64(_),FrameType::I64)|
  (Value::U64(_),FrameType::U64)|
  (Value::Bool(_),FrameType::Bool)|
  (Value::Text(_),FrameType::String))
}
fn numeric(op:&str,left:&Value,right:&Value)->Result<Value,String>{
 match (left,right){
  (Value::I64(a),Value::I64(b))=>{
   let result=match op{
    "+"=>a.checked_add(*b),"-"=>a.checked_sub(*b),
    "*"=>a.checked_mul(*b),"/"=>a.checked_div(*b),
    "%"=>a.checked_rem(*b),_=>None,
   }.ok_or_else(||format!("invalid/overflowing i64 operation {op}"))?;
   Ok(Value::I64(result))
  }
  (Value::U64(a),Value::U64(b))=>{
   let result=match op{
    "+"=>a.checked_add(*b),"-"=>a.checked_sub(*b),
    "*"=>a.checked_mul(*b),"/"=>a.checked_div(*b),
    "%"=>a.checked_rem(*b),_=>None,
   }.ok_or_else(||format!("invalid/overflowing u64 operation {op}"))?;
   Ok(Value::U64(result))
  }
  _=>Err("arithmetic needs matching i64 or u64 operands".into()),
 }
}
/// A single continuation instance. Every local is an owned canonical Value;
/// no pointer into an Actor state object survives suspension.
pub struct PlanMachine{
 plan:Arc<ContinuationPlan>,
 locals:HashMap<String,Value>,
 state:usize,offset:usize,
 pending:Option<(u64,Option<u32>)>,
 instance:u32,
 outbox:RequestOutbox,
 fingerprint:[u8;32],
}
impl PlanMachine{
 pub fn new(
  plan:Arc<ContinuationPlan>,instance:u32,parameters:Vec<Value>
 )->Result<(Self,RequestOutbox),String>{
  verify(&plan).map_err(|e|e.0)?;
  if instance==0{return Err("instance must be nonzero".into());}
  if parameters.len()!=plan.parameter_count{return Err("invalid argument count".into());}
  // The early interpreter has no branch/loop frame for nested statements.
  // Reject them up front instead of silently dropping or replaying effects.
  for state in &plan.states{
   for statement in &state.statements{
    if matches!(statement,Statement::Block(_)|Statement::If{..}|Statement::While{..}|Statement::For{..}){
     return Err("nested async control flow needs CFG continuation lowering".into());
    }
   }
  }
  let mut locals=HashMap::new();
  for (slot,value) in plan.slots.iter().take(plan.parameter_count).zip(parameters){
   if !type_matches(&value,slot.ty){
    return Err(format!("wrong parameter type for {}",slot.name));
   }
   locals.insert(slot.name.clone(),value);
  }
  let outbox=RequestOutbox(Arc::new(Mutex::new(None)));
  let fingerprint:[u8;32]=celc_continuation::fingerprint(&plan).map_err(|e|e.0)?;
  Ok((Self{plan,locals,state:0,offset:0,pending:None,instance,
   outbox:outbox.clone(),fingerprint},outbox))
 }
 /// Canonical, pointer-free continuation snapshot. Frame layout:
 /// {1: instance,2: state,3: statement_offset,4: slot_id -> value,
 ///  5: null or {1: pending_request_id,2: awaited_slot_or_null}}.
 pub fn snapshot(&self)->Result<Vec<u8>,String>{
  let mut locals=BTreeMap::new();
  for slot in &self.plan.slots{
   if let Some(value)=self.locals.get(&slot.name){
    if !type_matches(value,slot.ty){
     return Err(format!("invalid type in frame slot {}",slot.name));
    }
    locals.insert(slot.id, value.clone());
   }
  }
  if locals.len()!=self.locals.len(){
   return Err("frame contains an undeclared local".into());
  }
  let pending=match self.pending{
   Some((id,slot))=>Value::Record(BTreeMap::from([
    (1,Value::U64(id)),
    (2,slot.map(|n|Value::U64(n as u64)).unwrap_or(Value::Null)),
   ])),
   None=>Value::Null,
  };
  let frame=Value::Record(BTreeMap::from([
   (1,Value::U64(self.instance as u64)),
   (2,Value::U64(self.state as u64)),
   (3,Value::U64(self.offset as u64)),
   (4,Value::Record(locals)),
   (5,pending),
   (6,Value::Bytes(self.fingerprint.to_vec())),
  ]));
  encode(&frame).map_err(|e|format!("encode continuation: {e:?}"))
 }
 /// Restore a suspended frame against the SAME compiled continuation plan.
 /// CodeImage version pinning is performed by cel-coro::Frame and Host.
 /// The serialized bytes contain no native pointers or borrowed Actor state.
 pub fn restore(
  plan:Arc<ContinuationPlan>,bytes:&[u8]
 )->Result<(Self,RequestOutbox),String>{
  verify(&plan).map_err(|e|e.0)?;
  let value=decode(bytes).map_err(|e|format!("decode continuation: {e:?}"))?;
  let Value::Record(root)=value else{return Err("frame root must be Record".into());};
  if root.len()!=6{return Err("invalid continuation frame fields".into());}
  let fingerprint:[u8;32]=celc_continuation::fingerprint(&plan).map_err(|e|e.0)?;
  if root.get(&6)!=Some(&Value::Bytes(fingerprint.to_vec())){
   return Err("continuation execution plan fingerprint mismatch".into());
  }
  let number=|id:u32|match root.get(&id){
   Some(Value::U64(n))=>Ok(*n),
   _=>Err(format!("frame field #{id} must be U64")),
  };
  let instance=u32::try_from(number(1)?).map_err(|_|"instance out of range")?;
  if instance==0{return Err("instance must be nonzero".into());}
  let state=usize::try_from(number(2)?).map_err(|_|"state out of range")?;
  let offset=usize::try_from(number(3)?).map_err(|_|"offset out of range")?;
  let Some(segment)=plan.states.get(state) else{return Err("invalid resume state".into());};
  if offset>segment.statements.len(){return Err("invalid frame statement offset".into());}
  let Some(Value::Record(saved))=root.get(&4) else{
   return Err("frame locals must be canonical Record".into());
  };
  let mut locals=HashMap::new();
  let mut seen=HashSet::new();
  for (id,value) in saved{
   let slot=plan.slots.iter().find(|slot|slot.id==*id)
    .ok_or_else(||format!("unknown frame slot #{id}"))?;
   if slot.introduced_in as usize>state||!type_matches(value,slot.ty){
    return Err(format!("out-of-scope or wrong-type frame slot {}",slot.name));
   }
   if !seen.insert(slot.name.clone()){return Err("duplicate frame binding".into());}
   locals.insert(slot.name.clone(),value.clone());
  }
  for slot in plan.slots.iter().take(plan.parameter_count){
   if !locals.contains_key(&slot.name){
    return Err(format!("missing frame argument {}",slot.name));
   }
  }
  let pending=match root.get(&5){
   Some(Value::Null)=>None,
   Some(Value::Record(fields)) if fields.len()==2=>{
    let Some(Value::U64(id))=fields.get(&1) else{
     return Err("invalid pending request".into());
    };
    let result_slot=match fields.get(&2){
     Some(Value::Null)=>None,
     Some(Value::U64(slot))=>Some(u32::try_from(*slot)
      .map_err(|_|"pending slot out of range")?),
     _=>return Err("invalid pending result slot".into()),
    };
    let Some(wait)=&segment.wait else{return Err("pending frame not at an await".into());};
    if offset!=segment.statements.len()||
     *id!=(((instance as u64)<<32)|(wait.ordinal as u64))||
     result_slot!=wait.result_slot{
     return Err("pending frame doesn't match its await site".into());
    }
    Some((*id,result_slot))
   }
   _=>return Err("invalid pending frame value".into()),
  };
  let outbox=RequestOutbox(Arc::new(Mutex::new(None)));
  let machine=Self{plan,locals,state,offset,pending,instance,
   outbox:outbox.clone(),fingerprint};
  Ok((machine,outbox))
 }
 /// Correlation ID of the suspended await, if any. Restored Frames must
 /// be built as cel_coro::Frame::from_waiting rather than Frame::new.
 pub fn pending_request_id(&self)->Option<u64>{
  self.pending.map(|(request_id,_)|request_id)
 }
 /// True when a saved continuation must resume with Continue, not Start.
 pub fn has_started(&self)->bool{
  self.state>0||self.offset>0||self.pending.is_some()
 }
 fn eval_as(&mut self,expr:&Expr,expected:FrameType)->Result<Value,String>{
  let value=self.eval(expr)?;
  if type_matches(&value,expected){return Ok(value);}
  if expected==FrameType::U64{
   if let Expr::Integer(n)=expr{
    if *n>=0{return Ok(Value::U64(*n as u64));}
   }
  }
  Err("async scalar expression type does not match declared slot".into())
 }
 fn eval(&mut self,expr:&Expr)->Result<Value,String>{
  match expr{
   Expr::Case{..}|Expr::Try(_)=>Err("case/try requires the managed continuation backend".into()),
   Expr::Typed{..}=>Err("unexpanded nominal specialization".into()),
   Expr::Integer(n)=>Ok(Value::I64(*n)),
   Expr::UnsignedInteger(n)=>Ok(Value::U64(*n)),
   Expr::Boolean(v)=>Ok(Value::Bool(*v)),
   Expr::String(v)=>Ok(Value::Text(v.clone())),
   Expr::Atom(_)|Expr::Char(_)|Expr::WideInteger(_)|Expr::Float(_)=>Err("atom and floating-point values require recursive value execution".into()),
   Expr::Record{..}|Expr::Array(_)|Expr::Index{..}|Expr::Slice{..}|
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>Err("aggregate/sequence values require typed continuation frames".into()),
   Expr::Variable(name)=>self.locals.get(name).cloned().ok_or_else(||
    format!("unknown local {name}")),
   Expr::Group(inner)=>self.eval(inner),
   Expr::Unary{operator,operand}=>{
    if let Some(target)=celc_parser::narrow::typed_int_literal_target(operator){
     return match target{
      "i64"|"u64"=>self.eval(operand),
      _=>Err("narrow/wide integer suffixes require recursive value execution".into()),
     };
    }
    let value=self.eval(operand)?;
    match (operator.as_str(),value){
     ("-",Value::I64(n))=>n.checked_neg().map(Value::I64)
      .ok_or_else(||"integer negation overflow".into()),
     ("!",Value::Bool(n))=>Ok(Value::Bool(!n)),
     _=>Err("unsupported unary operation in async scalar VM".into()),
    }
   }
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     let Expr::Variable(name)=left.as_ref() else{
      return Err("assignment target must be a local".into());
     };
     let existing=self.locals.get(name).cloned()
      .ok_or_else(||format!("unknown local {name}"))?;
     let rhs=if matches!(existing,Value::U64(_)){
      self.eval_as(right,FrameType::U64)?
     }else{self.eval(right)?};
     let result=if operator=="="{rhs}else{
      numeric(&operator[..1],&existing,&rhs)?
     };
     if !self.locals.contains_key(name){return Err("assignment to unbound local".into());}
     self.locals.insert(name.clone(),result.clone());
     return Ok(result);
    }
    let lhs=self.eval(left)?;
    if operator=="&&"{
     let Value::Bool(value)=lhs else{return Err("andalso needs bool".into());};
     if !value{return Ok(Value::Bool(false));}
     let Value::Bool(rhs)=self.eval(right)? else{return Err("andalso needs bool".into());};
     return Ok(Value::Bool(rhs));
    }
    if operator=="||"{
     let Value::Bool(value)=lhs else{return Err("orelse needs bool".into());};
     if value{return Ok(Value::Bool(true));}
     let Value::Bool(rhs)=self.eval(right)? else{return Err("orelse needs bool".into());};
     return Ok(Value::Bool(rhs));
    }
    // Evaluate each expression ONCE. A coercion may rewrite only an
    // already-computed nonnegative integer LITERAL, never re-evaluate an
    // expression with local assignments or other observable work.
    let mut rhs=self.eval(right)?;
    if matches!(lhs,Value::U64(_))&&matches!(rhs,Value::I64(_)){
     if let Expr::Integer(n)=right.as_ref(){
      if *n>=0{rhs=Value::U64(*n as u64);}
     }
    }
    let lhs=if matches!(rhs,Value::U64(_))&&matches!(lhs,Value::I64(_)){
     if let Expr::Integer(n)=left.as_ref(){
      if *n>=0{Value::U64(*n as u64)}else{lhs}
     }else{lhs}
    }else{lhs};
    match operator.as_str(){
     "+"|"-"|"*"|"/"|"%"=>numeric(operator,&lhs,&rhs),
     "=="=>Ok(Value::Bool(lhs==rhs)),
     "!="=>Ok(Value::Bool(lhs!=rhs)),
     "<"|"<="|">"|">="=>{
      let compare=match (&lhs,&rhs){
       (Value::I64(a),Value::I64(b))=>a.cmp(b),
       (Value::U64(a),Value::U64(b))=>a.cmp(b),
       _=>return Err("ordering requires matching integer types".into()),
      };
      let good=match operator.as_str(){
       "<"=>compare.is_lt(),"<="=>compare.is_le(),
       ">"=>compare.is_gt(),_=>compare.is_ge(),
      };
      Ok(Value::Bool(good))
     }
     _=>Err("unsupported binary operator in async VM".into()),
    }
   }
   Expr::Call{..}|Expr::Field{..}=>Err("call/field outside await is not supported".into()),
  }
 }
 fn statement(&mut self,stmt:&Statement)->Result<Option<Value>,String>{
  match stmt{
   Statement::For{..}=>Err("for traversal is not supported by async continuation frames".into()),
   Statement::Let{name,ty:_,value}=>{
    let expected=self.plan.slots.iter().find(|slot|slot.name==*name)
     .ok_or_else(||format!("unknown frame slot {name}"))?.ty;
    let value=self.eval_as(value,expected)?;
    if !type_matches(&value,expected){
     return Err(format!("frame slot {name} initialized with wrong type"));
    }
    self.locals.insert(name.clone(),value);Ok(None)
   }
   Statement::Expr(expr)=>{self.eval(expr)?;Ok(None)}
   Statement::Return(value)=>{
    let value=match (value,self.plan.result){
     (Some(expr),Some(expected))=>self.eval_as(expr,expected)?,
     (Some(expr),None)=>self.eval(expr)?,
     (None,_)=>Value::Null,
    };
    if let Some(expected)=self.plan.result{
     if !type_matches(&value,expected){return Err("invalid async return type".into());}
    }else if value!=Value::Null{return Err("void async return must use Null in the continuation frame".into());}
    Ok(Some(value))
   }
   _=>Err("nested async statement not supported".into()),
  }
 }
 fn advance(&mut self,budget:&mut Budget)->Step{
  if self.state>=self.plan.states.len(){
   return Step::Failed("continuation state out of range".into());
  }
  let count=self.plan.states[self.state].statements.len();
  while self.offset<count{
   if !budget.poll(){return Step::Yield;}
   let statement=self.plan.states[self.state].statements[self.offset].clone();
   match self.statement(&statement){
    Ok(Some(result))=>return match encode(&result){
     Ok(bytes)=>Step::Complete(bytes),Err(err)=>Step::Failed(format!("{err:?}")),
    },
    Ok(None)=>self.offset+=1,
    Err(err)=>return Step::Failed(err),
   }
  }
  if !budget.poll(){return Step::Yield;}
  let site=self.plan.states[self.state].wait.clone();
  let Some(site)=site else{
   if self.plan.result.is_some(){
    return Step::Failed("missing explicit async return".into());
   }
   return match encode(&Value::Null){
    Ok(bytes)=>Step::Complete(bytes),Err(err)=>Step::Failed(format!("{err:?}")),
   };
  };
  let mut arguments=Vec::new();
  for arg in &site.arguments{
   match self.eval(arg){
    Ok(value)=>arguments.push(value),
    Err(err)=>return Step::Failed(err),
   }
  }
  let request_id=((self.instance as u64)<<32)|(site.ordinal as u64);
  let request=AwaitRequest{request_id,callee:site.callee,arguments};
  // One outstanding effect per continuation. The Host MUST drain this
  // outbox after resume() returns and schedule any result asynchronously.
  *lock(&self.outbox.0)=Some(request);
  self.pending=Some((request_id,site.result_slot));
  Step::Waiting{request_id}
 }
}
impl Continuation for PlanMachine{
 fn resume(&mut self,event:Event,budget:&mut Budget)->Step{
  match event{
   Event::Reply{request_id,body}=>{
    let Some((expected,slot))=self.pending else{
     return Step::Failed("reply without awaited request".into());
    };
    if request_id!=expected{
     return Step::Failed("correlation mismatch".into());
    }
    let result=match decode(&body){
     Ok(value)=>value,Err(e)=>return Step::Failed(format!("invalid reply: {e:?}")),
    };
    if let Some(id)=slot{
     let Some(field)=self.plan.slots.iter().find(|field|field.id==id) else{
      return Step::Failed("invalid resumed frame slot".into());
     };
     if !type_matches(&result,field.ty){
      return Step::Failed("await result type mismatch".into());
     }
     self.locals.insert(field.name.clone(),result);
    }
    self.pending=None;
    self.state+=1;self.offset=0;
   }
   Event::Timeout{request_id}=>{
    if !matches!(self.pending,Some((id,_)) if id==request_id){
     return Step::Failed("timeout without matching awaited request".into());
    }
    self.pending=None;
    return Step::Failed("await timeout".into());
   },
   Event::Cancel=>{self.on_cancel();return Step::Failed("cancelled".into());}
   Event::Start|Event::Continue=>{
    if self.pending.is_some(){return Step::Failed("await still pending".into());}
   }
  }
  self.advance(budget)
 }
 fn checkpoint(&self)->Option<Vec<u8>>{
  if self.pending.is_some(){self.snapshot().ok()}else{None}
 }
 fn on_cancel(&mut self){
  self.pending=None;
  *lock(&self.outbox.0)=None;
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::{parse,Item};
 use celc_continuation::lower;
 use cel_code_lifetime::CodeImage;
 use cel_coro::Frame;
 #[test]
 fn full_width_unsigned_literal_survives_async_vm_execution(){
  let ast=parse("async work():u64 -> return 18446744073709551615.").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(function).unwrap());
  let (mut machine,_)=PlanMachine::new(plan,1,vec![]).unwrap();
  assert_eq!(machine.resume(Event::Start,&mut Budget::new(16)),
   Step::Complete(encode(&Value::U64(u64::MAX)).unwrap()));
 }
 #[test]
 fn unsigned_frame_literals_are_coerced_only_when_nonnegative(){
  let ast=parse("async work(balance:u64):u64 -> result:u64=balance+1, return result .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(function).unwrap());
  let (mut machine,_)=PlanMachine::new(plan,1,vec![Value::U64(7)]).unwrap();
  let result=machine.resume(Event::Start,&mut Budget::new(16));
  assert_eq!(result,Step::Complete(encode(&Value::U64(8)).unwrap()));
 }
 #[test]
 fn wrong_correlated_reply_does_not_consume_waiting_state(){
  let ast=parse("async work():i64 -> n:i64=await query(), return n .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(f).unwrap());
  let (mut machine,_outbox)=PlanMachine::new(plan,23,vec![]).unwrap();
  let wanted=((23u64)<<32)|1;
  assert_eq!(machine.resume(Event::Start,&mut Budget::new(8)),
   Step::Waiting{request_id:wanted});
  let saved=machine.snapshot().unwrap();
  assert!(matches!(
   machine.resume(Event::Reply{request_id:wanted+1,body:vec![]},&mut Budget::new(8)),
   Step::Failed(_)));
  assert_eq!(machine.snapshot().unwrap(),saved);
  let bytes=encode(&Value::I64(25)).unwrap();
  assert_eq!(machine.resume(Event::Reply{request_id:wanted,body:bytes.clone()},&mut Budget::new(8)),
   Step::Complete(bytes));
 }
 #[test]
 fn canonical_waiting_frame_roundtrip_without_pointers(){
  let ast=parse("async work(id:i64):i64 -> n:i64=await fetch(id), return n .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(function).unwrap());
  let (mut machine,outbox)=PlanMachine::new(plan.clone(),19,vec![Value::I64(5)]).unwrap();
  let mut budget=Budget::new(10);
  let first=machine.resume(Event::Start,&mut budget);
  assert_eq!(first,Step::Waiting{request_id:((19u64)<<32)|1});
  assert!(outbox.take().is_some());
  let frame=machine.snapshot().unwrap();
  let (mut restored,outbox)=PlanMachine::restore(plan,&frame).unwrap();
  assert!(outbox.take().is_none());
  assert_eq!(restored.snapshot().unwrap(),frame);
  let result=encode(&Value::I64(12)).unwrap();
  let completed=restored.resume(Event::Reply{
   request_id:((19u64)<<32)|1,body:result.clone()
  },&mut Budget::new(10));
  assert_eq!(completed,Step::Complete(result));
 }
 #[test]
 fn refuses_same_shape_frame_with_changed_execution_plan(){
  let first=parse("async work(n:i64):i64 -> x:i64=await fetch(n), return x .").unwrap();
  let second=parse("async work(n:i64):i64 -> x:i64=await fetch(n), return x+1 .").unwrap();
  let Item::Function(old)=&first.items[0] else{panic!();};
  let Item::Function(new)=&second.items[0] else{panic!();};
  let (mut machine,_)=PlanMachine::new(Arc::new(lower(old).unwrap()),3,
   vec![Value::I64(5)]).unwrap();
  assert!(matches!(machine.resume(Event::Start,&mut Budget::new(10)),
   Step::Waiting{..}));
  let bytes=machine.snapshot().unwrap();
  assert!(PlanMachine::restore(Arc::new(lower(new).unwrap()),&bytes).is_err());
 }
 #[test]
 fn restored_plan_machine_works_in_resumed_waiting_frame(){
  let ast=parse("async ask():i64 -> n:i64=await fetch(), return n .").unwrap();
  let Item::Function(f)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(f).unwrap());
  let (mut machine,_)=PlanMachine::new(plan.clone(),27,vec![]).unwrap();
  let wanted=(27u64<<32)|1;
  assert_eq!(machine.resume(Event::Start,&mut Budget::new(8)),
   Step::Waiting{request_id:wanted});
  let persisted=machine.snapshot().unwrap();
  let (resumed,_)=PlanMachine::restore(plan,&persisted).unwrap();
  assert_eq!(resumed.pending_request_id(),Some(wanted));
  let code=Arc::new(CodeImage::new(1,[3;32],1,()));
  let frame=Frame::from_waiting(code,resumed,wanted).unwrap();
  let answer=encode(&Value::I64(29)).unwrap();
  assert_eq!(frame.resume(Event::Reply{request_id:wanted,body:answer.clone()},8),
   Ok(Step::Complete(answer)));
 }
 #[test]
 fn malformed_waiting_frame_rejected(){
  let ast=parse("async work():i64 -> n:i64=await read(), return n .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(function).unwrap());
  let fake=Value::Record(BTreeMap::from([
   (1,Value::U64(2)),(2,Value::U64(0)),(3,Value::U64(0)),
   (4,Value::Record(BTreeMap::new())),
   (5,Value::Record(BTreeMap::from([
    (1,Value::U64(999)),(2,Value::U64(1))
   ])))
  ]));
  assert!(PlanMachine::restore(plan,&encode(&fake).unwrap()).is_err());
 }
 #[test]
 fn nonblocking_await_reply_resume(){
  let ast=parse("async work(id:i64):i64 -> answer:i64=await fetch(id), return answer .").unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!();};
  let plan=Arc::new(lower(function).unwrap());
  let (machine,outbox)=PlanMachine::new(plan,7,vec![Value::I64(5)]).unwrap();
  let frame=Frame::new(Arc::new(CodeImage::new(1,[1;32],1,())),machine);
  let request_id=((7u64)<<32)|1;
  assert_eq!(frame.resume(Event::Start,5).unwrap(),Step::Waiting{request_id});
  let effect=outbox.take().unwrap();
  assert_eq!(effect.callee,"fetch");
  assert_eq!(effect.arguments,vec![Value::I64(5)]);
  let body=encode(&Value::I64(42)).unwrap();
  assert_eq!(frame.resume(Event::Reply{request_id,body:body.clone()},5).unwrap(),
   Step::Complete(body));
 }
}
