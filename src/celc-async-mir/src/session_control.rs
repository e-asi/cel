//! Independent-value adapter for the shared lexical async CFG.
use super::*;
use crate::control;

pub(super) fn lower(program:&ast::Program,source:&ast::Function,retained:&[Parameter],parameters:Vec<ValueShape>,result:Option<ValueShape>,helpers:&[ast::Function])->Result<Function>{
    let graph=control::lower(program,&source.name,retained,false)?;
    let mut segments=Vec::new();
    for (index,node) in graph.into_iter().enumerate(){
        let mut body=node.body;let mut carried=Vec::new();
        let mut types=program.types.clone();
        let (exit,output)=match node.exit{
            control::Exit::Match{scrutinee,arms}=>{
                let(ty,statement,targets)=control::matching::packet(scrutinee,arms,&mut types,index)?;body.push(statement);
                (Exit::Match{targets},Some(ty))
            },
            control::Exit::Complete=>{carried.extend_from_slice(retained);(Exit::Complete,source.output.clone())},
            control::Exit::Await{callee,arguments,result,carry,bind_result,next,..}=>{
                check_await_target(&callee)?;
                let mut argument_shapes=Vec::new();
                for (ordinal,(parameter,value)) in arguments.into_iter().enumerate(){
                    let name=format!("{PREFIX}argument{ordinal}");argument_shapes.push(shape(&parameter.ty,&program.types)?);
                    body.push(Statement::Let{name:name.clone(),ty:Some(parameter.ty.clone()),value});
                    carried.push(Parameter{name,ty:parameter.ty});
                }
                capture(&carry,&mut body,&mut carried);
                body.push(Statement::Return(None));
                (Exit::Await{callee,arguments:argument_shapes,result:result.as_ref().map(|ty|shape(ty,&program.types)).transpose()?,
                    carry:shapes(&carry,&program.types)?,bind_result,next},None)
            }
            control::Exit::Jump{next,carry}=>{
                capture(&carry,&mut body,&mut carried);body.push(Statement::Return(None));
                (Exit::Jump{next,carry:shapes(&carry,&program.types)?},None)
            }
            control::Exit::Branch{condition,yes,no,carry}=>{
                let name=format!("{PREFIX}condition");let ty=Type{name:"bool".into(),arguments:vec![]};
                body.push(Statement::Let{name:name.clone(),ty:Some(ty.clone()),value:condition});
                capture(&carry,&mut body,&mut carried);body.push(Statement::Return(Some(Expr::Variable(name))));
                (Exit::Branch{yes,no,carry:shapes(&carry,&program.types)?},Some(ty))
            }
        };
        let plan=compile_segment(&types,node.parameters,output,body,index,helpers,&carried)?;
        segments.push(Segment{plan,exit});
    }
    Ok(Function{parameters,result,segments})
}
fn capture(carry:&[Parameter],body:&mut Vec<Statement>,carried:&mut Vec<Parameter>){
    for (index,parameter) in carry.iter().enumerate(){
        let name=format!("{PREFIX}carry{index}");
        body.push(Statement::Let{name:name.clone(),ty:Some(parameter.ty.clone()),value:clone_expr(Expr::Variable(parameter.name.clone()))});
        carried.push(Parameter{name,ty:parameter.ty.clone()});
    }
}
fn shapes(parameters:&[Parameter],types:&[TypeDecl])->Result<Vec<ValueShape>>{parameters.iter().map(|parameter|shape(&parameter.ty,types)).collect()}
