//! Lower ? before continuation carriers or Actor reply/state wrappers change
//! the function result type. Only the success arm owns the rest of the scope.
use super::*;
use super::hints::{Hints,plain,child};
const TRY_PREFIX:&str="__cel_propagation_";
pub(super) fn has_try(expr:&Expr)->bool{
 if let Expr::Case{scrutinee,arms}=expr{
  return has_try(scrutinee)||arms.iter().any(|arm|ast::block_has_expression(&arm.body,&has_try));
 }
 if let Expr::Try(t)=expr{
  return ast::block_has_expression(&t.body,&has_try)
   ||t.of_matcher.as_ref().is_some_and(|(_,e)|has_try(e))
   ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|has_try(e))
   ||ast::block_has_expression(&t.after_body,&has_try);
 }
 matches!(expr,Expr::Unary{operator,..}if operator=="try")||children(expr).into_iter().any(has_try)
}
fn work(expr:&Expr)->bool{
 if let Expr::Case{scrutinee,arms}=expr{
  return has_await(expr)||work(scrutinee)||arms.iter().any(|arm|
   needed(&arm.body)||ast::block_has_return(&arm.body));
 }
 if let Expr::Try(t)=expr{
  return has_await(expr)||needed(&t.body)||ast::block_has_return(&t.body)
   ||t.of_matcher.as_ref().is_some_and(|(_,e)|work(e))
   ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|work(e))
   ||needed(&t.after_body)||ast::block_has_return(&t.after_body);
 }
 has_try(expr)||matches!(bare(expr),Expr::Comprehension{..}if has_await(expr))||children(expr).into_iter().any(work)
}
fn needed_stmt(s:&Statement)->bool{expressions(s).into_iter().any(work)||bodies(s).into_iter().any(needed_stmt)}
pub(super) fn needed(body:&[Statement])->bool{body.iter().any(needed_stmt)}
enum Action{Statement(Statement),Try{input:Expr,success:String,payload:String,failure:ast::MatchArm}}
fn materialize(actions:Vec<Action>,mut rest:Vec<Statement>)->Vec<Statement>{for action in actions.into_iter().rev(){match action{
 Action::Statement(statement)=>rest.insert(0,statement),
 Action::Try{input,success,payload,failure}=>{
  rest=vec![Statement::Match{scrutinee:input,arms:vec![ast::MatchArm{pattern:ast::Pattern::Variant{name:success,binding:Some(payload)},body:rest},failure]}];
 },
}}rest}

// `?` with active defers is already a case expression at this point. The
// success arm forwards its payload and the failure arm exits the function.
// Carry the remainder of the expression in the success arm, as for plain `?`.
fn terminal_result_error(arms:&[ast::MatchArm])->Option<&ast::MatchArm>{
 let [success,failure]=arms else{return None;};
 let ast::Pattern::Variant{name:ok,binding:Some(bound)}=&success.pattern else{return None;};
 let [Statement::Expr(Expr::Variable(value))]=success.body.as_slice() else{return None;};
 if ok!="Ok"||bound!=value{return None;}
 if !matches!(&failure.pattern,ast::Pattern::Variant{name,..} if name=="Err"){return None;}
 matches!(failure.body.last(),Some(Statement::Return(_))).then_some(failure)
}

struct Expansion<'a>{hints:Hints<'a>,ordinal:usize,questions:usize}
impl Expansion<'_>{
 fn name(&mut self)->Result<String>{if self.ordinal>=MAX_SEGMENTS{return fail("? expansion exceeds its temporary limit");}let name=format!("{TRY_PREFIX}{}",self.ordinal);self.ordinal+=1;Ok(name)}
 fn save(&mut self,actions:&mut Vec<Action>,value:Expr,expected:Option<&Type>)->Result<Expr>{
  if matches!(bare(&value),Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)){return Ok(value);}
  let ty=self.hints.ty(&value,expected);let name=self.name()?;
  let value=if matches!(bare(&value),Expr::Variable(v)if v!="None"){Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![value]}}else{value};
  if let Some(ty)=&ty{self.hints.locals.insert(name.clone(),ty.clone());}
  actions.push(Action::Statement(Statement::Let{name:name.clone(),ty,value}));Ok(Expr::Variable(name))
 }
 fn place(&mut self,value:&Expr)->Result<(Vec<Action>,Expr)>{match bare(value){
  Expr::Variable(_)=>Ok((vec![],value.clone())),
  Expr::Field{base,name}=>{let(actions,base)=self.place(base)?;Ok((actions,Expr::Field{base:Box::new(base),name:name.clone()}))},
  Expr::Index{base,index}=>{let(mut actions,base)=self.place(base)?;let(mut next,index)=self.expression(index,None)?;actions.append(&mut next);let index=self.save(&mut actions,index,None)?;Ok((actions,Expr::Index{base:Box::new(base),index:Box::new(index)}))},
  _=>fail("? mutation needs a stable local, field or indexed place"),
 }}
 fn expression(&mut self,value:&Expr,expected:Option<&Type>)->Result<(Vec<Action>,Expr)>{
  if !work(value){return Ok((vec![],value.clone()));}
  match bare(value){
   Expr::Case{scrutinee,arms}=>{
    if let Some((failure,input_ty))=terminal_result_error(arms).zip(self.hints.ty(scrutinee,None).filter(|ty|ty.name=="Result")){
     let(mut actions,input)=self.expression(scrutinee,Some(&input_ty))?;
     let input=self.save(&mut actions,input,Some(&input_ty))?;
     let payload=self.name()?;
     let old=self.hints.locals.clone();
     if let Some(error)=matching::binding(&input_ty,&failure.pattern,&self.hints.program.types)?{
      self.hints.locals.insert(error.name,error.ty);
     }
     let body=self.body(&failure.body)?;
     self.hints.locals=old;
     if let Some(ty)=input_ty.arguments.first(){self.hints.locals.insert(payload.clone(),ty.clone());}
     let failure=ast::MatchArm{pattern:failure.pattern.clone(),body};
     actions.push(Action::Try{input,success:"Ok".into(),payload:payload.clone(),failure});
     return Ok((actions,Expr::Variable(payload)));
    }
    let ty=expected.cloned().or_else(||self.hints.ty(value,None))
     .ok_or_else(||Error("suspending case requires an inferable result type".into()))?;
    if ty.name==celc_parser::VOID_TYPE{return fail("a void case cannot be used as a value");}
    let mut actions=Vec::new();
    let scrutinee=if ast::coalesce::constructor_hint(scrutinee,arms).is_some(){
     let kind=Type{name:"Option".into(),arguments:vec![ty.clone()]};
     let (mut before,value)=self.expression(scrutinee,Some(&kind))?;
     actions.append(&mut before);
     let name=self.name()?;
     self.hints.locals.insert(name.clone(),kind.clone());
     actions.push(Action::Statement(Statement::Let{name:name.clone(),ty:Some(kind),value}));
     Expr::Variable(name)
    }else{scrutinee.as_ref().clone()};
    let result=self.name()?;
    let slot=Type{name:"Vec".into(),arguments:vec![ty]};
    self.hints.locals.insert(result.clone(),slot.clone());
    let var=Expr::Variable(result.clone());
    let arms=arms.iter().cloned().map(|mut arm|{
     if let Some(Statement::Expr(last))=arm.body.last_mut(){
      *last=Expr::Call{callee:Box::new(Expr::Variable("vec_push".into())),arguments:vec![var.clone(),last.clone()]};
     }
     arm
    }).collect();
    actions.push(Action::Statement(Statement::Let{name:result,ty:Some(slot),
     value:Expr::Call{callee:Box::new(Expr::Variable("vec_new".into())),arguments:vec![]}}));
    let branch=Statement::Match{scrutinee,arms};
    actions.extend(self.body(&[branch])?.into_iter().map(Action::Statement));
    Ok((actions,Expr::Index{base:Box::new(var),index:Box::new(Expr::UnsignedInteger(0))}))
   }
   Expr::Comprehension{output,qualifiers}=>{
    let ty=self.hints.ty(value,expected).ok_or_else(||Error("suspending comprehension requires an inferable collection type".into()))?;
    let accumulator=self.name()?;self.hints.locals.insert(accumulator.clone(),ty.clone());
    let variable=|name:&str|Expr::Variable(name.into());
    let call=|name:&str,arguments:Vec<Expr>|Expr::Call{callee:Box::new(variable(name)),arguments};
    let mut body=match output{
     ast::ComprehensionOutput::List(value)=>vec![Statement::Expr(call("vec_push",vec![variable(&accumulator),value.as_ref().clone()]))],
     ast::ComprehensionOutput::Map{key,value}=>vec![Statement::Expr(call("map_put",vec![variable(&accumulator),key.as_ref().clone(),value.as_ref().clone()]))],
     ast::ComprehensionOutput::Binary(bytes)=>bytes.iter().map(|value|Statement::Expr(call("binary_push",vec![variable(&accumulator),value.clone()]))).collect(),
    };
    for qualifier in qualifiers.iter().rev(){body=match qualifier{
     ast::Qualifier::Filter(condition)=>vec![Statement::If{condition:condition.clone(),then_body:body,else_body:vec![]}],
     ast::Qualifier::Generate{name,iterable}=>vec![Statement::For{name:name.clone(),iterable:iterable.clone(),body}],
     ast::Qualifier::BinaryGenerate{name,iterable}=>{
      let snapshot=self.name()?;let cursor=self.name()?;
      let mut inner=vec![];if name!="_"{inner.push(Statement::Let{name:name.clone(),ty:Some(plain("u64")),value:Expr::Index{base:Box::new(variable(&snapshot)),index:Box::new(variable(&cursor))}});}
      inner.push(Statement::Expr(Expr::Binary{operator:"+=".into(),left:Box::new(variable(&cursor)),right:Box::new(Expr::Integer(1))}));inner.extend(body);
      vec![Statement::Block(vec![Statement::Let{name:snapshot.clone(),ty:Some(plain("Binary")),value:call("clone",vec![iterable.clone()])},
       Statement::Let{name:cursor.clone(),ty:Some(plain("u64")),value:Expr::Integer(0)},
       Statement::While{condition:Expr::Binary{operator:"<".into(),left:Box::new(variable(&cursor)),right:Box::new(call("len",vec![variable(&snapshot)]))},body:inner}])]
     },
     ast::Qualifier::MapGenerate{key,value,iterable}=>{
      // Snapshot the map once per outer combination. The synchronous key
      // projection owns its iteration; lookups use that immutable snapshot.
      let snapshot=self.name()?;let projection=self.name()?;let binding=if key=="_"{self.name()?}else{key.clone()};let payload=if value=="_"{self.name()?}else{value.clone()};
      let keys=Expr::Comprehension{output:ast::ComprehensionOutput::List(Box::new(variable(&projection))),qualifiers:vec![ast::Qualifier::MapGenerate{key:projection,value:"_".into(),iterable:variable(&snapshot)}]};
      let lookup=call("map_get",vec![variable(&snapshot),variable(&binding)]);
      vec![Statement::Block(vec![Statement::Let{name:snapshot.clone(),ty:None,value:call("clone",vec![iterable.clone()])},Statement::For{name:binding,iterable:keys,body:vec![Statement::Match{scrutinee:lookup,arms:vec![ast::MatchArm{pattern:ast::Pattern::Variant{name:"Some".into(),binding:Some(payload)},body},ast::MatchArm{pattern:ast::Pattern::Variant{name:"None".into(),binding:None},body:vec![]}]}]}])]
     },
    };}
    let initial=call(match output{ast::ComprehensionOutput::List(_)=>"vec_new",ast::ComprehensionOutput::Map{..}=>"map_new",ast::ComprehensionOutput::Binary(_)=>"binary_new"},vec![]);
    let mut actions=vec![Action::Statement(Statement::Let{name:accumulator.clone(),ty:Some(ty),value:initial})];
    let old=self.hints.locals.clone();let expanded=self.body(&body)?;self.hints.locals=old;
    actions.extend(expanded.into_iter().map(Action::Statement));Ok((actions,variable(&accumulator)))
   },
   Expr::Unary{operator,operand}if operator=="try"=>{
    self.questions+=1;
    let result=self.hints.result.clone().ok_or_else(||Error("? requires an Option or Result return type".into()))?;
    if !matches!(result.name.as_str(),"Option"|"Result"){return fail("? requires an Option or Result return type");}
    let(mut actions,input)=self.expression(operand,Some(&result))?;let input_ty=self.hints.ty(&input,Some(&result));let input=self.save(&mut actions,input,input_ty.as_ref())?;
    let payload=self.name()?;if let Some(ty)=child(input_ty.as_ref(),0){self.hints.locals.insert(payload.clone(),ty);}
    let error=if result.name=="Result"{Some(self.name()?)}else{None};
    let failed=if let Some(error)=&error{Expr::Call{callee:Box::new(Expr::Variable("Err".into())),arguments:vec![Expr::Variable(error.clone())]}}else{Expr::Variable("None".into())};
    let success=if error.is_some(){"Ok"}else{"Some"}.into();
    let pattern=ast::Pattern::Variant{name:if error.is_some(){"Err"}else{"None"}.into(),binding:error};
    let failure=ast::MatchArm{pattern,body:vec![Statement::Return(Some(failed))]};
    actions.push(Action::Try{input,success,payload:payload.clone(),failure});Ok((actions,Expr::Variable(payload)))
   },
   Expr::Binary{operator,left,right}if matches!(operator.as_str(),"&&"|"||")=>{
    let(mut actions,left)=self.expression(left,Some(&plain("bool")))?;let name=self.name()?;let result=Expr::Variable(name.clone());self.hints.locals.insert(name.clone(),plain("bool"));
    actions.push(Action::Statement(Statement::Let{name,ty:Some(plain("bool")),value:left}));let(selected,right)=self.expression(right,Some(&plain("bool")))?;
    let body=materialize(selected,vec![Statement::Expr(Expr::Binary{operator:"=".into(),left:Box::new(result.clone()),right:Box::new(right)})]);
    actions.push(Action::Statement(Statement::If{condition:if operator=="&&"{result.clone()}else{Expr::Unary{operator:"!".into(),operand:Box::new(result.clone())}},then_body:body,else_body:vec![]}));Ok((actions,result))
   },
   Expr::Unary{operator,operand}=>{
    let hint=if ast::list_patterns::pack_word_endian(operator).is_some()||ast::list_patterns::is_to_u64_bits(operator){None}else{expected};
    let(actions,operand)=self.expression(operand,hint)?;Ok((actions,Expr::Unary{operator:operator.clone(),operand:Box::new(operand)}))
   },
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     places::validate(left,std::slice::from_ref(right.as_ref()))?;let(mut actions,left)=self.place(left)?;let hint=self.hints.ty(&left,None);
     let previous=if operator!="="||place_has_index(&left){Some(self.save(&mut actions,Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![left.clone()]},hint.as_ref())?)}else{None};
     let(mut next,right)=self.expression(right,hint.as_ref())?;actions.append(&mut next);let right=self.save(&mut actions,right,hint.as_ref())?;
     let right=if operator!="="{Expr::Binary{operator:operator.trim_end_matches('=').into(),left:Box::new(previous.unwrap()),right:Box::new(right)}}else{right};
     return Ok((actions,Expr::Binary{operator:"=".into(),left:Box::new(left),right:Box::new(right)}));
    }
    let(mut actions,left)=self.expression(left,None)?;let left=self.save(&mut actions,left,None)?;let(mut next,right)=self.expression(right,None)?;actions.append(&mut next);let right=self.save(&mut actions,right,None)?;
    Ok((actions,Expr::Binary{operator:operator.clone(),left:Box::new(left),right:Box::new(right)}))
   },
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=bare(callee)else{return fail("? expressions require named calls");};let hints=self.hints.arguments(name,expected,arguments);let(mut actions,mut values)=(vec![],vec![]);
    for(index,arg)in arguments.iter().enumerate(){let hint=hints.get(index).and_then(Option::as_ref);
     if index==0&&places::mutator(name){places::validate(arg,&arguments[1..])?;let(mut next,place)=self.place(arg)?;actions.append(&mut next);if place_has_index(&place){self.save(&mut actions,Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![place.clone()]},hint)?;}values.push(place);continue;}
     let(mut next,value)=self.expression(arg,hint)?;actions.append(&mut next);values.push(self.save(&mut actions,value,hint)?);
    }
    Ok((actions,Expr::Call{callee:callee.clone(),arguments:values}))
   },
   Expr::Record{name,fields}=>{let(mut actions,mut values)=(vec![],vec![]);for(field,value)in fields{let hint=self.hints.field(name,field);let(mut next,value)=self.expression(value,hint.as_ref())?;actions.append(&mut next);values.push((field.clone(),self.save(&mut actions,value,hint.as_ref())?));}Ok((actions,Expr::Record{name:name.clone(),fields:values}))},
   Expr::Array(values)|Expr::BinaryLiteral(values)=>{let hint=if matches!(value,Expr::BinaryLiteral(_)){Some(plain("u64"))}else{child(expected,0)};let(mut actions,mut output)=(vec![],vec![]);for value in values{let(mut next,value)=self.expression(value,hint.as_ref())?;actions.append(&mut next);output.push(self.save(&mut actions,value,hint.as_ref())?);}Ok((actions,if matches!(value,Expr::BinaryLiteral(_)){Expr::BinaryLiteral(output)}else{Expr::Array(output)}))},
   Expr::MapLiteral(entries)=>{let(mut actions,mut values)=(vec![],vec![]);for(key,value)in entries{let kh=child(expected,0);let vh=child(expected,1);let(mut next,key)=self.expression(key,kh.as_ref())?;actions.append(&mut next);let key=self.save(&mut actions,key,kh.as_ref())?;let(mut next,value)=self.expression(value,vh.as_ref())?;actions.append(&mut next);values.push((key,self.save(&mut actions,value,vh.as_ref())?));}Ok((actions,Expr::MapLiteral(values)))},
   Expr::Field{base,name}=>{let(mut actions,base)=self.expression(base,None)?;let base=self.save(&mut actions,base,None)?;Ok((actions,Expr::Field{base:Box::new(base),name:name.clone()}))},
   Expr::Index{base,index}=>{let(mut actions,base)=self.expression(base,None)?;let base=self.save(&mut actions,base,None)?;let(mut next,index)=self.expression(index,None)?;actions.append(&mut next);let index=self.save(&mut actions,index,None)?;Ok((actions,Expr::Index{base:Box::new(base),index:Box::new(index)}))},
   Expr::Slice{base,start,end}=>{let(mut actions,base)=self.expression(base,None)?;let base=self.save(&mut actions,base,None)?;let mut bounds=vec![];for bound in [start,end]{bounds.push(if let Some(value)=bound{let(mut next,value)=self.expression(value,None)?;actions.append(&mut next);Some(Box::new(self.save(&mut actions,value,None)?))}else{None});}Ok((actions,Expr::Slice{base:Box::new(base),start:bounds.remove(0),end:bounds.remove(0)}))},
   _=>fail("? in this expression is not supported yet"),
  }
 }
 fn body(&mut self,source:&[Statement])->Result<Vec<Statement>>{
  let mut output=vec![];for(index,statement)in source.iter().enumerate(){let mut statement=statement.clone();let mut actions=vec![];
   if let Statement::Expr(Expr::Case{scrutinee,arms})=&statement{
    if matches!(&source[index],Statement::Expr(expr) if work(expr)){
     output.extend(self.body(&[Statement::Match{scrutinee:scrutinee.as_ref().clone(),arms:arms.clone()}])?);
     continue;
    }
   }
   if let Statement::Expr(Expr::Comprehension{output:comp_out,qualifiers})=&statement{
    if matches!(&source[index],Statement::Expr(expr) if work(expr))
     && ast::comprehension::can_discard_comprehension(comp_out){
     let variable=|name:&str|Expr::Variable(name.into());
     let call=|name:&str,arguments:Vec<Expr>|Expr::Call{callee:Box::new(variable(name)),arguments};
     let mut body=match comp_out{
      ast::ComprehensionOutput::List(value)=>vec![Statement::Expr(value.as_ref().clone())],
      ast::ComprehensionOutput::Map{key,value}=>vec![
       Statement::Expr(key.as_ref().clone()),
       Statement::Expr(value.as_ref().clone()),
      ],
      ast::ComprehensionOutput::Binary(_)=>unreachable!(),
     };
     for qualifier in qualifiers.iter().rev(){body=match qualifier{
      ast::Qualifier::Filter(condition)=>vec![Statement::If{condition:condition.clone(),then_body:body,else_body:vec![]}],
      ast::Qualifier::Generate{name,iterable}=>vec![Statement::For{name:name.clone(),iterable:iterable.clone(),body}],
      ast::Qualifier::BinaryGenerate{name,iterable}=>{
       let snapshot=self.name()?;let cursor=self.name()?;
       let mut inner=vec![];if name!="_"{inner.push(Statement::Let{name:name.clone(),ty:Some(plain("u64")),value:Expr::Index{base:Box::new(variable(&snapshot)),index:Box::new(variable(&cursor))}});}
       inner.push(Statement::Expr(Expr::Binary{operator:"+=".into(),left:Box::new(variable(&cursor)),right:Box::new(Expr::Integer(1))}));inner.extend(body);
       vec![Statement::Block(vec![Statement::Let{name:snapshot.clone(),ty:Some(plain("Binary")),value:call("clone",vec![iterable.clone()])},
        Statement::Let{name:cursor.clone(),ty:Some(plain("u64")),value:Expr::Integer(0)},
        Statement::While{condition:Expr::Binary{operator:"<".into(),left:Box::new(variable(&cursor)),right:Box::new(call("len",vec![variable(&snapshot)]))},body:inner}])]
      },
      ast::Qualifier::MapGenerate{key,value,iterable}=>{
       let snapshot=self.name()?;let projection=self.name()?;let binding=if key=="_"{self.name()?}else{key.clone()};let payload=if value=="_"{self.name()?}else{value.clone()};
       let keys=Expr::Comprehension{output:ast::ComprehensionOutput::List(Box::new(variable(&projection))),qualifiers:vec![ast::Qualifier::MapGenerate{key:projection,value:"_".into(),iterable:variable(&snapshot)}]};
       let lookup=call("map_get",vec![variable(&snapshot),variable(&binding)]);
       vec![Statement::Block(vec![Statement::Let{name:snapshot.clone(),ty:None,value:call("clone",vec![iterable.clone()])},Statement::For{name:binding,iterable:keys,body:vec![Statement::Match{scrutinee:lookup,arms:vec![ast::MatchArm{pattern:ast::Pattern::Variant{name:"Some".into(),binding:Some(payload)},body},ast::MatchArm{pattern:ast::Pattern::Variant{name:"None".into(),binding:None},body:vec![]}]}]}])]
      },
     };}
     let old=self.hints.locals.clone();
     let expanded=self.body(&body)?;
     self.hints.locals=old;
     output.extend(expanded);
     continue;
    }
   }
   match &mut statement{
    Statement::Let{ty,value,name}=>{let hint=ty.clone().or_else(||self.hints.ty(value,None));let(a,v)=self.expression(value,hint.as_ref())?;actions=a;*value=v;if let Some(hint)=hint{self.hints.locals.insert(name.clone(),hint);}},
    Statement::Expr(value)|Statement::Return(Some(value))=>{let returning=matches!(source[index],Statement::Return(_));let changed=work(value);let expected=if returning{self.hints.result.clone()}else{None};let(a,v)=self.expression(value,expected.as_ref())?;actions=a;*value=v;
     let executable=matches!(bare(value),Expr::Call{..})||matches!(bare(value),Expr::Unary{operator,operand}if operator=="await"&&matches!(bare(operand),Expr::Call{..}))||matches!(bare(value),Expr::Binary{operator,..}if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="));
     if changed&&!returning&&!executable{
      let ty=self.hints.ty(value,None);let value=value.clone();statement=Statement::Let{name:self.name()?,ty,value};
     }
    },
    Statement::Block(body)=>{let old=self.hints.locals.clone();*body=self.body(body)?;self.hints.locals=old;},
    Statement::If{condition,then_body,else_body}=>{let(a,v)=self.expression(condition,Some(&plain("bool")))?;actions=a;*condition=v;let old=self.hints.locals.clone();*then_body=self.body(then_body)?;self.hints.locals=old.clone();*else_body=self.body(else_body)?;self.hints.locals=old;},
    Statement::While{condition,body}=>{let old=self.hints.locals.clone();*body=self.body(body)?;self.hints.locals=old;if work(condition){let(a,v)=self.expression(condition,Some(&plain("bool")))?;let mut rest=vec![Statement::If{condition:Expr::Unary{operator:"!".into(),operand:Box::new(v)},then_body:vec![Statement::Break],else_body:vec![]}];rest.append(body);*body=materialize(a,rest);*condition=Expr::Boolean(true);}},
    Statement::For{name,iterable,body}=>{let(a,v)=self.expression(iterable,None)?;actions=a;*iterable=v;let old=self.hints.locals.clone();if let Some(ty)=child(self.hints.ty(iterable,None).as_ref(),0){self.hints.locals.insert(name.clone(),ty);}*body=self.body(body)?;self.hints.locals=old;},
    Statement::Match{scrutinee,arms}=>{let(a,v)=self.expression(scrutinee,None)?;actions=a;*scrutinee=v;let old=self.hints.locals.clone();let ty=self.hints.ty(scrutinee,None);for arm in arms{self.hints.locals=old.clone();if let Some(ty)=&ty{if let Some(p)=matching::binding(ty,&arm.pattern,&self.hints.program.types)?{self.hints.locals.insert(p.name,p.ty);}}arm.body=self.body(&arm.body)?;}self.hints.locals=old;},
    _=>{},
   }
   if actions.iter().any(|a|matches!(a,Action::Try{..})){let mut rest=vec![statement];rest.extend(self.body(&source[index+1..])?);output.extend(materialize(actions,rest));return Ok(output);}
   output.extend(materialize(actions,vec![statement]));
  }Ok(output)
 }
}
pub(super) fn expand(program:&ast::Program,function:&ast::Function)->Result<ast::Function>{
 if !needed(&function.body){return Ok(function.clone());}
 fn reserved(body:&[Statement])->bool{body.iter().any(|s|matches!(s,Statement::Let{name,..}|Statement::For{name,..}if name.starts_with(TRY_PREFIX))||matches!(s,Statement::Match{arms,..}if arms.iter().any(|a|matches!(&a.pattern,ast::Pattern::Variant{binding:Some(name),..}if name.starts_with(TRY_PREFIX))))||expressions(s).into_iter().any(|e|{fn scan(e:&Expr)->bool{matches!(e,Expr::Variable(n)if n.starts_with(TRY_PREFIX))||children(e).into_iter().any(scan)}scan(e)})||reserved(&bodies(s).into_iter().cloned().collect::<Vec<_>>()))}
 if function.params.iter().any(|p|p.name.starts_with(TRY_PREFIX))||reserved(&function.body){return fail("? compiler identifiers are reserved");}
 let mut function=function.clone();if function.output.is_some(){if let Some(Statement::Expr(value))=function.body.last(){*function.body.last_mut().unwrap()=Statement::Return(Some(value.clone()));}}
 let mut expansion=Expansion{hints:Hints::new(program,&function),ordinal:0,questions:0};function.body=expansion.body(&function.body)?;Ok(function)
}

fn place_has_index(expr:&Expr)->bool{
 match expr{
  Expr::Index{..}=>true,
  Expr::Field{base,..}=>place_has_index(base),
  Expr::Group(inner)|Expr::Typed{expression:inner,..}=>place_has_index(inner),
  _=>false,
 }
}
