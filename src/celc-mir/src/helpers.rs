//! Deterministic selection of concrete synchronous helpers reachable from
//! compiler-provided roots. Await targets remain external intents.
use std::collections::{HashMap,HashSet,VecDeque};
use celc_parser::{Program,Function,Item,Statement,Expr};
use crate::Error;
pub fn reachable(program:&Program,roots:&[Function])->Result<Vec<Function>,Error>{
 fn expression(expr:&Expr,names:&mut Vec<String>,depth:usize)->Result<(),Error>{
  let _ = depth;
  match expr{
   Expr::Call{callee,arguments}=>{
    if let Expr::Variable(name)=callee.as_ref(){names.push(name.clone());}
    else{expression(callee,names,depth+1)?;}
    for value in arguments{expression(value,names,depth+1)?;}
   }
   Expr::Unary{operator,operand} if operator=="await"=>{
    let mut operand=operand.as_ref();
    while let Expr::Group(inner)=operand{operand=inner;}
    if let Expr::Call{arguments,..}=operand{
     for value in arguments{expression(value,names,depth+1)?;}
    }
   },
   Expr::Unary{operand,..}|Expr::Group(operand)|Expr::Field{base:operand,..}|Expr::Typed{expression:operand,..}=>expression(operand,names,depth+1)?,
   Expr::Case{scrutinee,arms}=>{
    expression(scrutinee,names,depth+1)?;
    for arm in arms{body(&arm.body,names,depth+1)?;}
   },
   Expr::Try(t)=>{
    body(&t.body,names,depth+1)?;
    if let Some((_,e))=&t.of_matcher{expression(e,names,depth+1)?;}
    if let Some((_,_,e))=&t.catch_matcher{expression(e,names,depth+1)?;}
    body(&t.after_body,names,depth+1)?;
   },
   Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>{
    expression(left,names,depth+1)?;expression(right,names,depth+1)?;
   }
   Expr::Slice{base,start,end}=>{
    expression(base,names,depth+1)?;for value in start.iter().chain(end){expression(value,names,depth+1)?;}
   }
   Expr::Array(values)=>for value in values{expression(value,names,depth+1)?;},
   Expr::Record{fields,..}=>for (_,value) in fields{expression(value,names,depth+1)?;},
   Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
    for value in celc_parser::comprehension::children(expr){expression(value,names,depth+1)?;},
   _=>{},
  }
  Ok(())
 }
 fn body(statements:&[Statement],names:&mut Vec<String>,depth:usize)->Result<(),Error>{
  let _ = depth;
  for statement in statements{
   match statement{
    Statement::Let{value,..}|Statement::Expr(value)|Statement::Return(Some(value))=>expression(value,names,0)?,
    Statement::Block(statements)=>body(statements,names,depth+1)?,
    Statement::If{condition,then_body,else_body}=>{
     expression(condition,names,0)?;body(then_body,names,depth+1)?;body(else_body,names,depth+1)?;
    }
    Statement::While{condition,body:statements}=>{expression(condition,names,0)?;body(statements,names,depth+1)?;}
    Statement::For{iterable,body:statements,..}=>{expression(iterable,names,0)?;body(statements,names,depth+1)?;}
    Statement::Match{scrutinee,arms}=>{
     expression(scrutinee,names,0)?;for arm in arms{body(&arm.body,names,depth+1)?;}
    }
    _=>{},
   }
  }Ok(())
 }
 let mut index=HashMap::new();
 for item in &program.items{
  if let Item::Function(function)=item{
   if index.insert(function.name.clone(),function).is_some(){
    return Err(Error{message:"duplicate helper function name".into()});
   }
  }
 }
 let mut queue=Vec::new();for root in roots{body(&root.body,&mut queue,0)?;}
 let mut queue=VecDeque::from(queue);let mut selected=HashSet::new();
 while let Some(name)=queue.pop_front(){
  let Some(function)=index.get(&name) else{continue;};
  if !selected.insert(name){continue;}
  if function.is_async||!function.type_params.is_empty(){
   return Err(Error{message:"resumable helpers require concrete synchronous functions".into()});
  }
  let mut names=Vec::new();body(&function.body,&mut names,0)?;queue.extend(names);
 }
 Ok(program.items.iter().filter_map(|item|match item{
  Item::Function(function) if selected.contains(&function.name)=>Some(function.clone()),_=>None,
 }).collect())
}
