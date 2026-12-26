//! Structured select lowering. Branches are concrete calls with a common
//! result type (use an enum to tag heterogeneous outcomes). Arguments are moved
//! once into scoped tasks; no interpreter-only future value escapes into MIR.
use super::{CodegenError,local_actor::display_error};
use celc_parser::{Program,Item,Function,Actor,Parameter,Type,Statement as S,Expr as E};
use std::collections::HashMap;
const PREFIX:&str="__cel_select_";
const SHELL_TASK_PREFIX:&str="__cel_select_ShellTask";
pub fn is_shell_task(name:&str)->bool{name.starts_with(SHELL_TASK_PREFIX)}
type Result<T>=std::result::Result<T,CodegenError>;
fn bad<T>(message:impl Into<String>)->Result<T>{Err(CodegenError(message.into()))}
fn var(s:&str)->E{E::Variable(s.into())}
fn call(name:&str,args:Vec<E>)->E{E::Call{callee:Box::new(var(name)),arguments:args}}
fn wait(name:&str,args:Vec<E>)->E{E::Unary{operator:"await".into(),operand:Box::new(call(name,args))}}
fn plain(name:&str)->Type{Type{name:name.into(),arguments:vec![]}}
fn bare(mut value:&E)->&E{loop{match value{E::Group(inner)=>value=inner,E::Unary{operator,operand}if operator=="await"=>value=operand,_=>return value}}}
pub(crate) fn is_task_selection(args:&[E])->bool{
 !matches!(args,[refs,timeout] if !matches!(bare(refs),E::Call{..})||!matches!(bare(timeout),E::Call{..}))
}
struct Branch{params:Vec<Type>,args:Vec<E>,body:E,result:Option<Type>}
struct Expansion{functions:HashMap<String,Function>,actors:HashMap<String,Actor>,generated:Vec<Item>,sites:usize,in_shell_entry:bool}
impl Expansion{
 fn branch(&self,expression:&E)->Result<Branch>{
  let expression=bare(expression);
  let E::Call{callee,arguments}=expression else{return bad("select branches must be named calls; use select(refs, timeout_ms) for existing requests");};
  let E::Variable(name)=callee.as_ref()else{return bad("select does not accept indirect calls");};
  if name=="receive"{return bad("select existing requests with select(refs, timeout_ms), then receive the selected Ref; receive must run in its owning Actor");}
  if name=="call"{
   let [receiver,E::Call{callee,arguments}]=arguments.as_slice()else{return bad("select Actor branch requires call(ref,Actor::Handler(args))");};
   let E::Variable(selector)=callee.as_ref()else{return bad("select message must name its Actor");};
   let(owner,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("select message must name its Actor".into()))?;
   let actor=self.actors.get(owner).ok_or_else(||CodegenError("unknown select Actor".into()))?;
   let handler=actor.handlers.iter().find(|h|h.name==handler).ok_or_else(||CodegenError("unknown select Handler".into()))?;
   if arguments.len()!=handler.params.len(){return bad("select message argument count mismatch");}
   let mut params=vec![Type{name:"ActorRef".into(),arguments:vec![plain(owner)]}];params.extend(handler.params.iter().map(|p|p.ty.clone()));
   let mut args=vec![self.expr(receiver)?];args.extend(arguments.iter().map(|arg|self.expr(arg)).collect::<Result<Vec<_>>>()?);
   let message=call(selector,(1..params.len()).map(|n|var(&format!("p{n}"))).collect());
   return Ok(Branch{params,args,body:wait("call",vec![var("p0"),message]),result:handler.output.clone()});
  }
  let function=self.functions.get(name).ok_or_else(||CodegenError(format!("unknown select branch {name}")))?;
  if !function.type_params.is_empty(){return bad("select branch needs a concrete signature; wrap a generic call in a concrete function");}
  if arguments.len()!=function.params.len(){return bad("select branch argument count mismatch");}
  Ok(Branch{params:function.params.iter().map(|p|p.ty.clone()).collect(),args:arguments.iter().map(|arg|self.expr(arg)).collect::<Result<_>>()?,
   body:call(name,(0..arguments.len()).map(|n|var(&format!("p{n}"))).collect()),result:function.output.clone()})
 }
 fn expr(&self,value:&E)->Result<E>{Ok(value.clone())}
 fn select(&mut self,args:&[E])->Result<E>{
  // Ref selection runs in the caller's inbox. It must not move a receive
  // into a helper Actor, whose inbox has a different owner.
  if !is_task_selection(args){
   return Ok(call("wait_any",args.iter().map(|arg|self.expression(arg)).collect::<Result<_>>()?));
  }
  if args.len()<2{return bad("select needs at least 2 branches");}
  let id=self.sites;self.sites+=1;
  let arguments=args.iter().map(|arg|self.expression(arg)).collect::<Result<Vec<_>>>()?;
  let branches=arguments.iter().map(|arg|self.branch(arg)).collect::<Result<Vec<_>>>()?;
  let output=branches[0].result.clone();if branches.iter().any(|b|b.result!=output){return bad("select branches must return the same type; wrap different outcomes in a shared enum");}
  let result=output.clone().unwrap_or_else(||plain("bool"));
  let task_prefix=if self.in_shell_entry{SHELL_TASK_PREFIX}else{"__cel_select_Task"};
  let actor=format!("{task_prefix}{id}");let helper=format!("{PREFIX}run{id}");
  let mut handlers=Vec::new();let mut parameters=Vec::new();let mut values=Vec::new();let mut statements=Vec::new();
  for(index,branch)in branches.into_iter().enumerate(){
   let name=format!("Branch{index}");let params=branch.params.iter().enumerate().map(|(n,ty)|Parameter{name:format!("p{n}"),ty:ty.clone()}).collect::<Vec<_>>();
   let body=if output.is_some(){vec![S::Return(Some(branch.body))]}else{vec![S::Expr(branch.body),S::Return(Some(E::Boolean(true)))]};
   handlers.push(Function{name:name.clone(),type_params:vec![],type_bounds:vec![],where_clause:vec![],is_async:true,public:false,message_id:Some(index as u32+1),params,output:Some(result.clone()),body});
   let mut names=Vec::new();
   for(ty,arg)in branch.params.into_iter().zip(branch.args){let name=format!("input{}",parameters.len());names.push(name.clone());parameters.push(Parameter{name,ty});values.push(arg);}
   statements.push(format!("task{index}:ActorRef<{actor}>=await spawn_scoped({actor}), reply{index}:Ref=await request(task{index},{actor}::{name}({}))",names.join(",")));
  }
  let keys=(0..args.len()).map(|n|format!("reply{n}")).collect::<Vec<_>>().join(",");
  statements.push(format!("keys:Vec<Ref>=vec_from([{keys}]), selected:u64=0, case await wait_any(keys,18446744073709551615) of Ok(value) -> begin case value of Some(index) -> begin selected=index end; None -> begin assert(false) end end end; Err(error) -> begin assert(false) end end"));
  let stop=(0..args.len()).map(|n|format!("await cancel_request(reply{n}), await stop(task{n},{actor}), ")).collect::<String>();
  // Parse a typed function scaffold, then replace its placeholder result type
  // with the exact recursive type. No user expression is string-interpolated.
  for index in 0..args.len(){statements.push(format!("if selected=={index} -> begin value:__SelectResult=await task_result(reply{index},{actor}::Branch{index}), await adopt_scoped(task{index},{actor}), {stop}{} end end",if output.is_some(){"return value"}else{"return"}));}
  statements.push(format!("assert(false), {}",if output.is_some(){format!("return await task_result(reply0,{actor}::Branch0)")}else{"return".into()}));
  let body_src=statements.join(",\n");
  let scaffold=format!("async {helper}(){} ->\n{body_src}.",if output.is_some(){":__SelectResult"}else{""});
  let parsed=celc_parser::parse(&scaffold).map_err(|e|CodegenError(format!("select scaffold: {e:?}")))?;
  let Item::Function(mut function)=parsed.items.into_iter().next().unwrap()else{unreachable!()};
  fn replace(body:&mut [S],ty:&Type){for statement in body{match statement{S::Let{ty:Some(found),..}if found.name=="__SelectResult"=>*found=ty.clone(),S::If{then_body,else_body,..}=>{replace(then_body,ty);replace(else_body,ty);},_=>{}}}}
  replace(&mut function.body,&result);function.params=parameters;function.output=output;
  self.generated.push(Item::Actor(Actor{name:actor,type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],state_version:None,params:vec![],state:vec![],handlers,upgrades:vec![]}));self.functions.insert(helper.clone(),function.clone());self.generated.push(Item::Function(function));
  Ok(call(&helper,values))
 }
 fn expression(&mut self,value:&E)->Result<E>{
  if let E::Call{callee,arguments}=value{if matches!(callee.as_ref(),E::Variable(name)if name=="select"){return self.select(arguments);}}
  if let Some(mapped)=celc_parser::comprehension::map_children(value,&mut |v|self.expression(v)){return mapped;}
  Ok(match value{
   E::Call{callee,arguments}=>E::Call{callee:callee.clone(),arguments:arguments.iter().map(|a|self.expression(a)).collect::<Result<_>>()?},
   E::Unary{operator,operand}=>E::Unary{operator:operator.clone(),operand:Box::new(self.expression(operand)?)},
   E::Binary{operator,left,right}=>E::Binary{operator:operator.clone(),left:Box::new(self.expression(left)?),right:Box::new(self.expression(right)?)},
   E::Group(v)=>E::Group(Box::new(self.expression(v)?)),E::Field{base,name}=>E::Field{base:Box::new(self.expression(base)?),name:name.clone()},
   E::Record{name,fields}=>E::Record{name:name.clone(),fields:fields.iter().map(|(n,v)|Ok((n.clone(),self.expression(v)?))).collect::<Result<_>>()?},
   E::Array(values)=>E::Array(values.iter().map(|v|self.expression(v)).collect::<Result<_>>()?),
   E::Index{base,index}=>E::Index{base:Box::new(self.expression(base)?),index:Box::new(self.expression(index)?)},
   E::Slice{base,start,end}=>E::Slice{base:Box::new(self.expression(base)?),start:start.as_deref().map(|v|self.expression(v).map(Box::new)).transpose()?,end:end.as_deref().map(|v|self.expression(v).map(Box::new)).transpose()?},
   E::Case{scrutinee,arms}=>E::Case{scrutinee:Box::new(self.expression(scrutinee)?),arms:arms.iter().map(|a|Ok(celc_parser::MatchArm{pattern:a.pattern.clone(),body:self.body(&a.body)?})).collect::<Result<_>>()?},
   other=>other.clone(),
  })
 }
 fn body(&mut self,body:&[S])->Result<Vec<S>>{body.iter().map(|s|Ok(match s{
  S::Let{name,ty,value}=>S::Let{name:name.clone(),ty:ty.clone(),value:self.expression(value)?},
  S::Expr(value)=>S::Expr(self.expression(value)?),S::Return(value)=>S::Return(value.as_ref().map(|v|self.expression(v)).transpose()?),
  S::Block(body)=>S::Block(self.body(body)?),S::While{condition,body}=>S::While{condition:self.expression(condition)?,body:self.body(body)?},
  S::For{name,iterable,body}=>S::For{name:name.clone(),iterable:self.expression(iterable)?,body:self.body(body)?},
  S::If{condition,then_body,else_body}=>S::If{condition:self.expression(condition)?,then_body:self.body(then_body)?,else_body:self.body(else_body)?},
  S::Match{scrutinee,arms}=>S::Match{scrutinee:self.expression(scrutinee)?,arms:arms.iter().map(|a|Ok(celc_parser::MatchArm{pattern:a.pattern.clone(),body:self.body(&a.body)?})).collect::<Result<_>>()?},
  other=>other.clone(),
 })).collect()}
}
pub fn expand(program:&Program)->Result<Program>{expand_with_shell_entry(program,None)}
pub(crate) fn expand_with_shell_entry(program:&Program,shell_entry:Option<&str>)->Result<Program>{
 if program.items.iter().any(|item|match item{Item::Function(f)=>f.name.starts_with(PREFIX)||f.name=="select",Item::Actor(a)=>a.name.starts_with(PREFIX)}){return bad("reserved select compiler identifier");}
 if program.types.iter().any(|ty|match ty{celc_parser::TypeDecl::Struct(s)=>s.name.starts_with(PREFIX),celc_parser::TypeDecl::Enum(e)=>e.name.starts_with(PREFIX)}){return bad("reserved select compiler type");}
 let signatures=celc_async_mir::builtins::inject(program).map_err(|e|CodegenError(display_error(&e.0)))?;
 let mut expansion=Expansion{functions:signatures.items.iter().filter_map(|i|match i{Item::Function(f)=>Some((f.name.clone(),f.clone())),_=>None}).collect(),actors:program.items.iter().filter_map(|i|match i{Item::Actor(a)=>Some((a.name.clone(),a.clone())),_=>None}).collect(),generated:vec![],sites:0,in_shell_entry:false};
 let mut output=program.clone();
 for item in &mut output.items{
  expansion.in_shell_entry=matches!(item,Item::Function(f) if shell_entry==Some(f.name.as_str()));
  match item{Item::Function(f)=>f.body=expansion.body(&f.body)?,Item::Actor(a)=>for h in &mut a.handlers{h.body=expansion.body(&h.body)?;}}
 }
 output.items.extend(expansion.generated);Ok(output)
}
