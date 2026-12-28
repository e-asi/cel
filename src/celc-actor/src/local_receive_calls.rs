//! Implicit suspension propagates through ordinary source helper calls.
//! Internal await nodes remain the continuation representation during migration.
use super::*;
use std::collections::HashSet;
fn expression(value:&Expr,waiting:bool,functions:&HashSet<String>)->Expr{
 if let Expr::Unary{operator,operand}=value{
  if operator=="await"{return Expr::Unary{operator:operator.clone(),operand:Box::new(expression(operand,true,functions))};}
 }
 if let Some(value)=celc_parser::comprehension::map_children(value,&mut |value|Ok::<_,()>(expression(value,false,functions))){return value.unwrap();}
 match value{
  Expr::Case{scrutinee,arms}=>Expr::Case{scrutinee:Box::new(expression(scrutinee,false,functions)),
   arms:arms.iter().map(|arm|MatchArm{pattern:arm.pattern.clone(),body:body(&arm.body,functions)}).collect()},
  Expr::Try(t)=>Expr::Try(Box::new(celc_parser::TryCatchExpr{
   body:body(&t.body,functions),
   of_matcher:t.of_matcher.as_ref().map(|(s,e)|(s.clone(),Box::new(expression(e,false,functions)))),
   catch_matcher:t.catch_matcher.as_ref().map(|(s,ht,e)|(s.clone(),*ht,Box::new(expression(e,false,functions)))),
   after_body:body(&t.after_body,functions),
  })),
  Expr::Call{callee,arguments}=>{
   let direct=celc_parser::runtime_primitives::direct_callee(callee)
    .filter(|name|functions.contains(*name)||(celc_async_mir::builtins::is_builtin(name)&&*name!=celc_parser::runtime_primitives::CODE_APPLY));
   let target=if let Some(name)=direct{Box::new(Expr::Variable(name.to_owned()))}
    else{Box::new(expression(callee,false,functions))};
   let call=Expr::Call{callee:target,arguments:arguments.iter().map(|value|expression(value,false,functions)).collect()};
   if !waiting&&direct.is_some(){
    Expr::Unary{operator:"await".into(),operand:Box::new(call)}
   }else{call}
  }
  Expr::Unary{operator,operand}=>Expr::Unary{operator:operator.clone(),operand:Box::new(expression(operand,false,functions))},
  Expr::Group(value)=>Expr::Group(Box::new(expression(value,waiting,functions))),
  Expr::Typed{ty,expression:inner}=>Expr::Typed{ty:ty.clone(),expression:Box::new(expression(inner,waiting,functions))},
  Expr::Binary{operator,left,right}=>Expr::Binary{operator:operator.clone(),left:Box::new(expression(left,false,functions)),right:Box::new(expression(right,false,functions))},
  Expr::Field{base,name}=>Expr::Field{base:Box::new(expression(base,false,functions)),name:name.clone()},
  Expr::Record{name,fields}=>Expr::Record{name:name.clone(),fields:fields.iter().map(|(name,value)|(name.clone(),expression(value,false,functions))).collect()},
  Expr::Array(values)=>Expr::Array(values.iter().map(|value|expression(value,false,functions)).collect()),
  Expr::Index{base,index}=>Expr::Index{base:Box::new(expression(base,false,functions)),index:Box::new(expression(index,false,functions))},
  Expr::Slice{base,start,end}=>Expr::Slice{base:Box::new(expression(base,false,functions)),start:start.as_ref().map(|value|Box::new(expression(value,false,functions))),end:end.as_ref().map(|value|Box::new(expression(value,false,functions)))},
  _=>value.clone(),
 }
}
fn body(statements:&[Statement],functions:&HashSet<String>)->Vec<Statement>{
 statements.iter().map(|statement|match statement{
  Statement::Let{name,ty,value}=>Statement::Let{name:name.clone(),ty:ty.clone(),value:expression(value,false,functions)},
  Statement::Expr(value)=>Statement::Expr(expression(value,false,functions)),Statement::Return(value)=>Statement::Return(value.as_ref().map(|value|expression(value,false,functions))),
  Statement::Block(inner)=>Statement::Block(body(inner,functions)),
  Statement::If{condition,then_body,else_body}=>Statement::If{condition:expression(condition,false,functions),then_body:body(then_body,functions),else_body:body(else_body,functions)},
  Statement::While{condition,body:inner}=>Statement::While{condition:expression(condition,false,functions),body:body(inner,functions)},
  Statement::For{name,iterable,body:inner}=>Statement::For{name:name.clone(),iterable:expression(iterable,false,functions),body:body(inner,functions)},
  Statement::Match{scrutinee,arms}=>Statement::Match{scrutinee:expression(scrutinee,false,functions),arms:arms.iter().map(|arm|MatchArm{pattern:arm.pattern.clone(),body:body(&arm.body,functions)}).collect()},
  _=>statement.clone(),
 }).collect()
}
pub(super) fn prepare(program:&mut Program)->Result<()>{
 loop{
  let functions:HashSet<String>=program.items.iter().filter_map(|item|match item{Item::Function(function) if function.is_async=>Some(function.name.clone()),_=>None}).collect();
  let mut changed=false;
  for item in &mut program.items{
   let mut rewrite=|function:&mut Function|{function.body=body(&function.body,&functions);if !function.is_async&&!function.name.starts_with(OP_PREFIX)&&function.body.iter().any(suspends){function.is_async=true;changed=true;}};
   match item{Item::Function(function)=>rewrite(function),Item::Actor(actor)=>for handler in &mut actor.handlers{rewrite(handler);}}
  }
  if !changed{return Ok(());}
 }
}
