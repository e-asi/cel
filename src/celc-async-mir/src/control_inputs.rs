//! Ordered expressions and control inputs become scoped locals on the CFG.
//! A loop condition is evaluated at every header, including after continue;
//! an awaited iterable is evaluated once before constructing its snapshot.
use super::*;
use super::hints::{Hints,plain,child};

fn input_tagged(value: &Expr, condition: bool, base_prefix: &str, tag: &str, ordinal: &mut usize) -> Result<Option<(Statement, Expr)>> {
    if !has_await(value) { return Ok(None); }
    if await_call(value)?.is_none() {
        return fail("an awaited control input must normalize to a direct named await call");
    }
    let name = format!("{base_prefix}{tag}{ordinal}"); *ordinal += 1;
    Ok(Some((Statement::Let { name: name.clone(),
        ty: condition.then(|| Type { name: "bool".into(), arguments: vec![] }), value: value.clone() }, Expr::Variable(name))))
}

pub(super) fn needs_expression(value:&Expr)->bool{
    has_await(value)&&!matches!(bare(value),Expr::Unary{operator,operand} if operator=="await"&&matches!(bare(operand),Expr::Call{arguments,..} if !arguments.iter().any(has_await)))
}
struct Expansion<'a,'b>{ordinal:&'a mut usize,logical:usize,base_prefix:&'static str,val_tag:&'static str,logic_tag:&'static str,input_tag:&'static str,hints:Hints<'b>}
impl Expansion<'_,'_>{
fn save(&mut self,body:&mut Vec<Statement>,value:Expr)->Result<Expr>{
    self.save_typed(body,value,None)
}
fn save_typed(&mut self,body:&mut Vec<Statement>,value:Expr,expected:Option<&Type>)->Result<Expr>{
    // Literals keep the enclosing operation's contextual numeric type.
    if matches!(bare(&value),Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)){return Ok(value);}
    if self.logical>=MAX_SEGMENTS{return fail("async expression expansion exceeds its temporary limit");}
    let name=format!("{}{}{}",self.base_prefix,self.val_tag,self.logical);self.logical+=1;
    // Source ownership was checked before expansion. Snapshot a local read
    // without introducing a synthetic move for read-only calls/comparisons.
    let ty=self.hints.ty(&value,expected);
    let value=if is_local_place_read(&value){
        Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![value]}
    }else{value};
    if let Some(ty)=&ty{self.hints.locals.insert(name.clone(),ty.clone());}
    body.push(Statement::Let{name:name.clone(),ty,value});Ok(Expr::Variable(name))
}
fn arguments_typed(&mut self,arguments:&[Expr],hints:&[Option<Type>])->Result<(Vec<Statement>,Vec<Expr>)>{
    let mut body=vec![];let mut values=vec![];
    for(index,argument)in arguments.iter().enumerate(){
        let hint=hints.get(index).and_then(Option::as_ref);
        let(mut prelude,value)=self.expression_as(argument,hint)?;body.append(&mut prelude);
        // Freeze earlier arguments before a later argument can suspend or
        // mutate a local; do not defer a synchronous call across an await.
        values.push(self.save_typed(&mut body,value,hint)?);
    }
    Ok((body,values))
}
fn expression(&mut self,value:&Expr)->Result<(Vec<Statement>,Expr)>{
    self.expression_as(value,None)
}
fn place(&mut self,value:&Expr)->Result<(Vec<Statement>,Expr)>{match bare(value){
    Expr::Variable(_)=>Ok((vec![],value.clone())),
    Expr::Field{base,name}=>{let(body,base)=self.place(base)?;Ok((body,Expr::Field{base:Box::new(base),name:name.clone()}))},
    Expr::Index{base,index}=>{let(mut body,base)=self.place(base)?;let(mut next,index)=self.expression(index)?;body.append(&mut next);let index=self.save(&mut body,index)?;Ok((body,Expr::Index{base:Box::new(base),index:Box::new(index)}))},
    _=>fail("suspending mutation needs a stable local, field or indexed place"),
}}
fn expression_as(&mut self,value:&Expr,expected:Option<&Type>)->Result<(Vec<Statement>,Expr)>{
    if !has_await(value){return Ok((vec![],value.clone()));}
    match bare(value){
        Expr::Unary{operator,operand} if operator=="await"=>{
            let Expr::Call{callee,arguments}=bare(operand) else{return fail("await requires a named call");};
            if !matches!(bare(callee),Expr::Variable(_)){return fail("await requires a named call");}
            let hints=if let Expr::Variable(name)=bare(callee){self.hints.arguments(name,expected,arguments)}else{vec![]};
            let(body,arguments)=if arguments.iter().any(has_await){self.arguments_typed(arguments,&hints)?}else{(vec![],arguments.clone())};
            Ok((body,Expr::Unary{operator:operator.clone(),operand:Box::new(Expr::Call{callee:callee.clone(),arguments})}))
        },
        Expr::Binary{operator,..} if matches!(operator.as_str(),"&&"|"||")=>self.condition(value),
        Expr::Unary{operator,operand}=>{
            let(mut body,operand)=self.expression(operand)?;
            let operand=self.save(&mut body,operand)?;
            Ok((body,Expr::Unary{operator:operator.clone(),operand:Box::new(operand)}))
        },
        Expr::Binary{operator,left,right}=>{
            if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
                places::validate(left,std::slice::from_ref(right.as_ref()))?;
                let(mut body,left)=self.place(left)?;let hint=self.hints.ty(&left,None);
                // Index checks and compound reads happen before RHS effects,
                // just as in ordinary MIR assignment lowering.
                let previous=if operator!="="||place_has_index(&left){Some(self.save(&mut body,Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![left.clone()]})?)}else{None};
                let(mut prelude,right)=self.expression_as(right,hint.as_ref())?;body.append(&mut prelude);
                let right=self.save_typed(&mut body,right,hint.as_ref())?;
                let right=if operator!="="{let previous=previous.unwrap();
                    Expr::Binary{operator:operator.trim_end_matches('=').into(),left:Box::new(previous),right:Box::new(right)}
                }else{right};
                return Ok((body,Expr::Binary{operator:"=".into(),left:Box::new(left),right:Box::new(right)}));
            }
            let(mut body,left)=self.expression(left)?;
            let left=self.save(&mut body,left)?;
            let(mut prelude,right)=self.expression(right)?;body.append(&mut prelude);
            let right=self.save(&mut body,right)?;
            Ok((body,Expr::Binary{operator:operator.clone(),left:Box::new(left),right:Box::new(right)}))
        },
        Expr::Call{callee,arguments}=>{
            if !matches!(bare(callee),Expr::Variable(_)){return fail("async expression calls require a named function");}
            let Expr::Variable(name)=bare(callee) else{unreachable!()};
            if places::mutator(name){
                let Some((receiver,arguments))=arguments.split_first() else{return fail("async mutation receiver is missing");};
                places::validate(receiver,arguments)?;let(mut body,receiver)=self.place(receiver)?;
                if place_has_index(&receiver){self.save(&mut body,Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![receiver.clone()]})?;}
                // A local mutation target is a stable lexical slot, not a
                // copied collection. Do not mutate an invisible snapshot.
                let hints=self.hints.arguments(name,expected,std::iter::once(receiver.clone()).chain(arguments.iter().cloned()).collect::<Vec<_>>().as_slice());
                let(mut next,values)=self.arguments_typed(arguments,hints.get(1..).unwrap_or(&[]))?;body.append(&mut next);
                return Ok((body,Expr::Call{callee:callee.clone(),arguments:std::iter::once(receiver).chain(values).collect()}));
            }
            let hints=self.hints.arguments(name,expected,arguments);
            let(body,arguments)=self.arguments_typed(arguments,&hints)?;
            Ok((body,Expr::Call{callee:callee.clone(),arguments}))
        },
        Expr::Record{name,fields}=>{
            let arguments=fields.iter().map(|(_,v)|v.clone()).collect::<Vec<_>>();let hints=fields.iter().map(|(field,_)|self.hints.field(name,field)).collect::<Vec<_>>();
            let(body,values)=self.arguments_typed(&arguments,&hints)?;Ok((body,Expr::Record{name:name.clone(),fields:fields.iter().map(|(n,_)|n.clone()).zip(values).collect()}))
        },
        Expr::Array(values)|Expr::BinaryLiteral(values)=>{
            let hint=if matches!(bare(value),Expr::BinaryLiteral(_)){Some(plain("u64"))}else{child(expected,0)};let hints=vec![hint;values.len()];
            let(body,values)=self.arguments_typed(values,&hints)?;Ok((body,if matches!(bare(value),Expr::BinaryLiteral(_)){Expr::BinaryLiteral(values)}else{Expr::Array(values)}))
        },
        Expr::MapLiteral(entries)=>{
            let values=entries.iter().flat_map(|(k,v)|[k.clone(),v.clone()]).collect::<Vec<_>>();let hints=entries.iter().flat_map(|_|[child(expected,0),child(expected,1)]).collect::<Vec<_>>();
            let(body,values)=self.arguments_typed(&values,&hints)?;let mut values=values.into_iter();let entries=std::iter::from_fn(||{let key=values.next()?;Some((key,values.next().unwrap()))}).collect();Ok((body,Expr::MapLiteral(entries)))
        },
        Expr::Field{base,name}=>{let(mut body,base)=self.expression(base)?;let base=self.save(&mut body,base)?;Ok((body,Expr::Field{base:Box::new(base),name:name.clone()}))},
        Expr::Index{base,index}=>{let(mut body,base)=self.expression(base)?;let base=self.save(&mut body,base)?;let(mut next,index)=self.expression(index)?;body.append(&mut next);let index=self.save(&mut body,index)?;Ok((body,Expr::Index{base:Box::new(base),index:Box::new(index)}))},
        Expr::Slice{base,start,end}=>{let(mut body,base)=self.expression(base)?;let base=self.save(&mut body,base)?;let mut bounds=vec![];for bound in [start,end]{bounds.push(if let Some(value)=bound{let(mut next,value)=self.expression(value)?;body.append(&mut next);Some(Box::new(self.save(&mut body,value)?))}else{None});}Ok((body,Expr::Slice{base:Box::new(base),start:bounds.remove(0),end:bounds.remove(0)}))},
        Expr::Case{scrutinee,arms} if !arms.iter().any(|arm|arm.body.iter().any(statement_await))=>{
            let(mut body,s)=self.expression(scrutinee)?;
            let s=self.save(&mut body,s)?;
            Ok((body,Expr::Case{scrutinee:Box::new(s),arms:arms.clone()}))
        },
        _=>fail("await in this aggregate or access expression is not yet supported"),
    }
}
fn condition(&mut self,value:&Expr)->Result<(Vec<Statement>,Expr)>{
    if !has_await(value){return Ok((vec![],value.clone()));}
    match bare(value){
        Expr::Unary{operator,operand} if operator=="!"=>{
            let(body,operand)=self.condition(operand)?;Ok((body,Expr::Unary{operator:operator.clone(),operand:Box::new(operand)}))
        },
        Expr::Binary{operator,left,right} if matches!(operator.as_str(),"&&"|"||")=>{
            let(mut body,left)=self.condition(left)?;
            if self.logical>=MAX_SEGMENTS{return fail("async boolean expansion exceeds its temporary limit");}
            let name=format!("{}{}{}",self.base_prefix,self.logic_tag,self.logical);self.logical+=1;
            let result=Expr::Variable(name.clone());
            body.push(Statement::Let{name,ty:Some(Type{name:"bool".into(),arguments:vec![]}),value:left});
            let(mut selected,right)=self.condition(right)?;
            selected.push(Statement::Expr(Expr::Binary{operator:"=".into(),left:Box::new(result.clone()),right:Box::new(right)}));
            let condition=if operator=="&&"{result.clone()}else{Expr::Unary{operator:"!".into(),operand:Box::new(result.clone())}};
            body.push(Statement::If{condition,then_body:selected,else_body:vec![]});Ok((body,result))
        },
        _=>{
            let(mut body,value)=self.expression(value)?;
            if let Some((binding,value))=input_tagged(&value,true,self.base_prefix,self.input_tag,self.ordinal)?{body.push(binding);Ok((body,value))}
            else{Ok((body,value))}
        },
    }
}
fn expand(&mut self,body: &mut Vec<Statement>) -> Result<()> {
    let mut output=Vec::new();
    for mut statement in std::mem::take(body) {
        match &mut statement {
            Statement::Let{value,ty,..} if needs_expression(value)=>{
                let(prelude,next)=self.expression_as(value,ty.as_ref())?;
                output.extend(prelude);*value=next;
            },
            Statement::Return(Some(value)) if needs_expression(value)=>{
                let hint=self.hints.result.clone();let(prelude,next)=self.expression_as(value,hint.as_ref())?;
                output.extend(prelude);*value=next;
            },
            Statement::Expr(value) if needs_expression(value)=>{let(prelude,next)=self.expression(value)?;output.extend(prelude);*value=next;},
            _=>{},
        }
        if let Statement::Let{name,ty:Some(ty),..}=&statement{self.hints.locals.insert(name.clone(),ty.clone());}
        match &mut statement {
            Statement::If { condition, then_body, else_body } => {
                let old=self.hints.locals.clone();self.expand(then_body)?;self.hints.locals=old.clone();self.expand(else_body)?;self.hints.locals=old;
                if has_await(condition) {
                    let(mut prelude,condition)=self.condition(condition)?;
                    prelude.push(Statement::If { condition,then_body: std::mem::take(then_body), else_body: std::mem::take(else_body) });
                    statement = Statement::Block(prelude);
                }
            }
            Statement::While { condition, body } => {
                let old=self.hints.locals.clone();self.expand(body)?;self.hints.locals=old;
                if has_await(condition) {
                    let(mut next,condition)=self.condition(condition)?;
                    next.push(Statement::If {
                        condition: Expr::Unary { operator: "!".into(), operand: Box::new(condition) },
                        then_body: vec![Statement::Break], else_body: vec![] });
                    next.extend(std::mem::take(body));
                    statement = Statement::While { condition: Expr::Boolean(true), body: next };
                }
            }
            Statement::For { name, iterable, body } => {
                let old=self.hints.locals.clone();if let Some(ty)=child(self.hints.ty(iterable,None).as_ref(),0){self.hints.locals.insert(name.clone(),ty);}self.expand(body)?;self.hints.locals=old;
                if has_await(iterable){
                    let(mut prelude,value)=self.expression(iterable)?;
                    let iterable=if let Some((binding,value))=input_tagged(&value,false,self.base_prefix,self.input_tag,self.ordinal)?{prelude.push(binding);value}else{value};
                    prelude.push(Statement::For{name:name.clone(),iterable,body:std::mem::take(body)});
                    statement=Statement::Block(prelude);
                }
            }
            Statement::Block(body) => {let old=self.hints.locals.clone();self.expand(body)?;self.hints.locals=old;},
            Statement::Match { scrutinee,arms } => {
                let old=self.hints.locals.clone();let ty=self.hints.ty(scrutinee,None);
                for arm in arms.iter_mut(){self.hints.locals=old.clone();if let Some(ty)=&ty{if let Some(p)=matching::binding(ty,&arm.pattern,&self.hints.program.types)?{self.hints.locals.insert(p.name,p.ty);}}self.expand(&mut arm.body)?;}
                self.hints.locals=old;
                if has_await(scrutinee)||arms.iter().flat_map(|arm|&arm.body).any(|stmt|statement_await(stmt)||escapes(stmt,0)){
                    let(mut prelude,value)=self.expression(scrutinee)?;
                    let value=self.save(&mut prelude,value)?;
                    // Always materialize even a literal so the typed CFG can
                    // recover the exact scrutinee type without re-inference.
                    let name=format!("{PREFIX}match{}",self.logical);self.logical+=1;
                    prelude.push(Statement::Let{name:name.clone(),ty:None,value});
                    prelude.push(Statement::Match{scrutinee:Expr::Variable(name),arms:std::mem::take(arms)});
                    statement=Statement::Block(prelude);
                }
            },
            _ => {},
        }
        output.push(statement);
    }
    *body=output;
    Ok(())
}
}
fn is_local_place_read(expr:&Expr)->bool{
 match bare(expr){
  Expr::Variable(name)=>name!="None"&&name!="state",
  Expr::Field{base,..}=>is_local_place_read(base),
  _=>false,
 }
}
fn place_has_index(expr:&Expr)->bool{
 match expr{
  Expr::Index{..}=>true,
  Expr::Field{base,..}=>place_has_index(base),
  Expr::Group(inner)|Expr::Typed{expression:inner,..}=>place_has_index(inner),
  _=>false,
 }
}
pub(super) fn expand(program:&ast::Program,function:&ast::Function,ordinal:&mut usize)->Result<Vec<Statement>>{let mut body=function.body.clone();Expansion{ordinal,logical:0,base_prefix:PREFIX,val_tag:"value",logic_tag:"logic",input_tag:"input",hints:Hints::new(program,function)}.expand(&mut body)?;Ok(body)}

pub(super) fn hoist_expr_for_try(hints:&Hints<'_>,value:&Expr,expected:Option<&Type>,ordinal:&mut usize)->Result<(Vec<Statement>,Expr)>{
    let start=*ordinal;
    let mut exp=Expansion{ordinal,logical:start,base_prefix:"__cel_async_",val_tag:"tval_",logic_tag:"tlogic_",input_tag:"tinput_",hints:hints.clone()};
    let res=exp.expression_as(value,expected)?;
    let next_ord=exp.logical.max(*exp.ordinal);
    *ordinal=next_ord;
    Ok(res)
}

#[cfg(test)]
mod tests {
    #[test]
    fn awaited_inputs_keep_type_ownership_and_expression_guards() {
        for source in [
            "async bad():i64 -> 1. async entry() -> if await bad() -> begin  end end .",
            "sync():bool -> true. async entry() -> while await sync(){break}.",
            "async bad():bool -> true. async entry() -> for item in await bad(){}.",
            "async yes():bool -> true. async entry() -> __cel_async_control_input0=true,if await yes() -> begin  end end .",
            "async take(value:String):bool -> true. async entry():String -> text=\"moved\",if await take(text) -> begin  end end, return text.",
            "async take(value:String):bool -> true. async entry() -> text=\"moved\",while await take(text){}.",
            "async take(value:String):Vec<i64> -> return vec_from([1]). async entry():String -> text=\"moved\",for item in await take(text){},return text.",
        ] {
            let ast=celc_parser::parse(source).unwrap();
            assert!(crate::owned::lower_program(&ast,"entry").is_err(),"{source}");
        }
    }
    #[test]
    fn packed_word_uses_the_awaited_integer_type_through_a_case() {
        let ast=celc_parser::parse(r#"async number():i64 -> return -2.
            async entry(flag:bool):Binary ->
                return <<(case flag of true -> await number(); false -> 3 end):64/little>>
            ."#).unwrap();
        crate::owned::lower_program(&ast,"entry").unwrap();
    }

    #[test]
    fn awaited_inputs_support_more_than_256_sites() {
        let source=format!("async yes():bool -> true. async entry() -> {}.",vec!["if await yes() -> begin end end"; 260].join(", "));
        let ast=celc_parser::parse(&source).unwrap();
        crate::owned::lower_program(&ast,"entry").unwrap();
    }
}

