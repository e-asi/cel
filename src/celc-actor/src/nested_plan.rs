//! Pure MIR lowering for synchronous transactional Actor handlers.
use std::collections::{HashMap,HashSet};
use celc_parser::{Actor,Program,Item,Expr,Statement,Function,Parameter,MatchArm};
use super::{CodegenError,nested_contract::ActorTypeContract};

type Result<T>=std::result::Result<T,CodegenError>;
fn fail<T>(reason:impl Into<String>)->Result<T>{
 Err(CodegenError(reason.into()))
}
fn check_source_name(name:&str)->Result<()>{
 if name.starts_with("__cel_actor_")||name=="state"{
  return fail("Actor handler reserves state and __cel_actor_ local names");
 }
 Ok(())
}
fn guard_pure_handler_expr(expr:&Expr)->Result<()>{
 match expr{
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
   fail("Map/Binary/comprehensions are not supported by the Actor carrier ABI"),
  Expr::Array(values)=>{
   for value in values{guard_pure_handler_expr(value)?;}
   fail("recursive Actor does not support array/slice values")
  }
  Expr::Index{base,index}=>{
   guard_pure_handler_expr(base)?;guard_pure_handler_expr(index)?;
   fail("recursive Actor does not support array/string indexing")
  }
  Expr::Slice{base,start,end}=>{
   guard_pure_handler_expr(base)?;
   for bound in start.iter().chain(end){guard_pure_handler_expr(bound)?;}
   fail("recursive Actor does not support array/string slicing")
  }
  Expr::Try(_)=>fail("recursive Actor native profile does not support try/catch/after"),
  Expr::Unary{operand,..}=>guard_pure_handler_expr(operand),
  Expr::Binary{left,right,..}=>{
   guard_pure_handler_expr(left)?;
   guard_pure_handler_expr(right)
  }
  Expr::Call{callee,arguments}=>{
   let Expr::Variable(name)=callee.as_ref() else{
    return fail("recursive Actor indirect calls are unsupported");
   };
   if !matches!(name.as_str(),"Some"|"None"|"Ok"|"Err"){
    return fail("recursive Actor native helper calls require bounded safe-point analysis");
   }
   for arg in arguments{guard_pure_handler_expr(arg)?;}
   Ok(())
  }
  Expr::Group(inner)=>guard_pure_handler_expr(inner),
  Expr::Record{fields,..}=>{
   for (_,value) in fields{guard_pure_handler_expr(value)?;}
   fail("recursive Actor does not support struct/enum values")
  }
  _=>Ok(())
 }
}
fn rewrite_expr(expr:&Expr,fields:&HashMap<String,String>)->Result<Expr>{
 match expr{
  Expr::Try(_)=>fail("recursive Actor native profile does not support try/catch/after"),
  Expr::Case{scrutinee,arms}=>Ok(Expr::Case{
   scrutinee:Box::new(rewrite_expr(scrutinee,fields)?),
   arms:arms.iter().map(|arm|{
    if let celc_parser::Pattern::Variant{binding:Some(name),..}=&arm.pattern{check_source_name(name)?;}
    Ok(MatchArm{pattern:arm.pattern.clone(),body:rewrite_body(&arm.body,fields,1)?})
   }).collect::<Result<_>>()?,
  }),
  Expr::MapLiteral(..)|Expr::BinaryLiteral(..)|Expr::Comprehension{..}=>
   fail("Map/Binary/comprehensions are not supported by the Actor carrier ABI"),
  Expr::Array(values)=>{
   for value in values{rewrite_expr(value,fields)?;}
   fail("recursive Actor does not support array/slice values")
  }
  Expr::Index{base,index}=>{
   rewrite_expr(base,fields)?;rewrite_expr(index,fields)?;
   fail("recursive Actor does not support array/string indexing")
  }
  Expr::Slice{base,start,end}=>{
   rewrite_expr(base,fields)?;
   for bound in start.iter().chain(end){rewrite_expr(bound,fields)?;}
   fail("recursive Actor does not support array/string slicing")
  }
  Expr::Field{base,name}=>{
   if !matches!(base.as_ref(),Expr::Variable(owner) if owner=="state"){
    return fail("recursive Actor native profile only supports state.field access");
   }
   let name=fields.get(name).ok_or_else(||
    CodegenError(format!("unknown recursive Actor state field: {name}"))
   )?;
   Ok(Expr::Variable(name.clone()))
  }
  Expr::Variable(name) if name=="state"=>
   fail("Actor state must be accessed through a declared field"),
  Expr::Variable(name) if name.starts_with("__cel_actor_")=>
   fail("Actor native compiler-generated state local is not a user-visible identifier"),
  Expr::Group(inner)=>Ok(Expr::Group(Box::new(rewrite_expr(inner,fields)?))),
  Expr::Unary{operator,operand}=>Ok(Expr::Unary{
   operator:operator.clone(),operand:Box::new(rewrite_expr(operand,fields)?),
  }),
  Expr::Binary{operator,left,right}=>{
   Ok(Expr::Binary{
    operator:operator.clone(),
    left:Box::new(rewrite_expr(left,fields)?),
    right:Box::new(rewrite_expr(right,fields)?),
   })
  }
  Expr::Call{callee,arguments}=>Ok(Expr::Call{
   callee:Box::new(rewrite_expr(callee,fields)?),
   arguments:arguments.iter().map(|e|rewrite_expr(e,fields))
    .collect::<Result<Vec<_>>>()?,
  }),
  Expr::Record{fields:values,..}=>{
   for (_,value) in values{rewrite_expr(value,fields)?;}
   fail("recursive Actor does not support struct/enum values")
  }
  _=>Ok(expr.clone()),
 }
}
fn rewrite_body(body:&[Statement],fields:&HashMap<String,String>,
 depth:usize)->Result<Vec<Statement>>{
 let _ = depth;
 body.iter().map(|statement|match statement{
  Statement::Let{name,ty,value}=>{
   check_source_name(name)?;
   guard_pure_handler_expr(value)?;
   Ok(Statement::Let{
    name:name.clone(),ty:ty.clone(),
    value:rewrite_expr(value,fields)?,
   })
  }
  Statement::Return(expr)=>{
   if let Some(expr)=expr{guard_pure_handler_expr(expr)?;}
   Ok(Statement::Return(
    expr.as_ref().map(|v|rewrite_expr(v,fields)).transpose()?
   ))
  },
  Statement::Expr(expr)=>{
   guard_pure_handler_expr(expr)?;
   Ok(Statement::Expr(rewrite_expr(expr,fields)?))
  },
  Statement::Block(inner)=>Ok(Statement::Block(
   rewrite_body(inner,fields,depth+1)?
  )),
  Statement::If{condition,then_body,else_body}=>{
   guard_pure_handler_expr(condition)?;
   Ok(Statement::If{
   condition:rewrite_expr(condition,fields)?,
   then_body:rewrite_body(then_body,fields,depth+1)?,
   else_body:rewrite_body(else_body,fields,depth+1)?,
  })},
  Statement::While{condition,body}=>{
   guard_pure_handler_expr(condition)?;
   Ok(Statement::While{
    condition:rewrite_expr(condition,fields)?,
    body:rewrite_body(body,fields,depth+1)?,
   })
  },
  Statement::For{..}=>fail("for traversal is not supported by recursive Actor handlers"),
  Statement::Match{scrutinee,arms}=>{
   guard_pure_handler_expr(scrutinee)?;
   Ok(Statement::Match{
   scrutinee:rewrite_expr(scrutinee,fields)?,
   arms:arms.iter().map(|arm|{
    if let celc_parser::Pattern::Variant{binding:Some(name),..}=&arm.pattern{
     check_source_name(name)?;
    }
    Ok(MatchArm{
     pattern:arm.pattern.clone(),
     body:rewrite_body(&arm.body,fields,depth+1)?,
    })
   }).collect::<Result<Vec<_>>>()?,
  })},
  Statement::Break=>Ok(Statement::Break),
  Statement::Continue=>Ok(Statement::Continue),
 }).collect()
}
fn source_functions(actor:&Actor)->Result<Program>{
 let mut fields=HashMap::new();
 let mut ordered=actor.state.iter().collect::<Vec<_>>();
 ordered.sort_by_key(|field|field.id);
 let mut params=Vec::new();
 for field in ordered{
  let name=format!("__cel_actor_field_{}",field.name);
  if fields.insert(field.name.clone(),name.clone()).is_some(){
   return fail("duplicate recursive Actor state field name");
  }
  params.push(Parameter{name,ty:field.ty.clone()});
 }
 let mut functions=Vec::new();
 for handler in &actor.handlers{
  if handler.is_async||!handler.type_params.is_empty(){
   return fail("recursive native Actor requires concrete synchronous Handlers");
  }
  let mut names=HashSet::new();
  let mut arguments=params.clone();
  for param in &handler.params{
   check_source_name(&param.name)?;
   if fields.contains_key(&param.name)||!names.insert(&param.name){
    return fail("recursive Handler parameter shadows a state field or another parameter");
   }
   arguments.push(param.clone());
  }
  let name=format!("__cel_actor_{}_{}",actor.name,handler.name);
  functions.push(Item::Function(Function{
   name,type_params:vec![],type_bounds:vec![],where_clause:vec![],
   is_async:false,public:false,message_id:None,
   params:arguments,output:handler.output.clone(),
   body:rewrite_body(&handler.body,&fields,0)?,
  }));
 }
 if functions.is_empty(){
  return fail("recursive native Actor requires at least one Handler");
 }
 Ok(Program{aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(),module:None,imports:Vec::new(),types:Vec::new(),items:functions,spans:Default::default()})
}
pub fn lower_actor_plan(
 program:&Program,actor_name:&str,version:u32
)->Result<(ActorTypeContract,Vec<celc_mir::nested::Function>)>{
 let mut executable=program.clone();
 for item in &mut executable.items{if let Item::Actor(actor)=item{
  if actor.name==actor_name&&actor.upgrades.iter().any(|hook|hook.to!=version){
   return fail("code_change target must match the native Actor schema version");
  }
  actor.upgrades.clear();
 }}
 let contract=ActorTypeContract::compile(&executable,actor_name,version)?;
 let actor=program.items.iter().find_map(|item|match item{
  Item::Actor(actor) if actor.name==actor_name=>Some(actor),_=>None,
 }).ok_or_else(||CodegenError("Actor declaration missing".into()))?;
 let native=source_functions(actor)?;
 let names=contract.state.iter().map(|field|
  format!("__cel_actor_field_{}",field.name)
 ).collect::<Vec<_>>();
 let captures=contract.handlers.iter().map(|handler|(
  format!("__cel_actor_{}_{}",actor_name,handler.name),
  names.clone()
 )).collect::<HashMap<_,_>>();
 let functions=celc_mir::nested::lower_with_captures(&native,&captures)
  .map_err(|e|CodegenError(e.0))?;
 Ok((contract,functions))
}
