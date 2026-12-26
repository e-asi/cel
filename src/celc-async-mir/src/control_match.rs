//! A checked tagged packet carries only the selected match arm's live inputs.
use super::*;
use celc_mir::sum_layout::ValueShape;
pub(crate) fn binding(ty:&Type,pattern:&ast::Pattern,types:&[ast::TypeDecl])->Result<Option<Parameter>>{
 let ast::Pattern::Variant{name,binding:Some(binding)}=pattern else{return Ok(None)};
 if binding=="_"{return Ok(None)}
 let payload=match(ty.name.as_str(),name.as_str()){
  ("Option","Some")|("Result","Ok")=>ty.arguments.first().cloned(),
  ("Result","Err")=>ty.arguments.get(1).cloned(),
  _=>types.iter().find_map(|definition|match definition{
   ast::TypeDecl::Enum(definition) if definition.name==ty.name=>{let vname=name.rsplit_once("::").map_or(name.as_str(),|(_,v)|v);definition.variants.iter().find(|variant|variant.name==vname).and_then(|variant|variant.payload.clone())},_=>None,
  }),
 }.ok_or_else(||Error("async match payload type is missing".into()))?;
 Ok(Some(Parameter{name:binding.clone(),ty:payload}))
}
pub(crate) fn packet(scrutinee:Expr,arms:Vec<MatchTarget>,types:&mut Vec<ast::TypeDecl>,index:usize)->Result<(Type,Statement,Vec<usize>)>{
 if arms.is_empty(){return fail("async match requires at least one arm");}
 let name=format!("{PREFIX}packet{index}");let mut variants=vec![];let mut body=vec![];let mut targets=vec![];
 for(ordinal,arm)in arms.into_iter().enumerate(){
  let record=format!("{name}_arm{ordinal}");let variant=format!("Arm{ordinal}");
  let mut fields=vec![];let mut values=vec![];
  for(index,parameter)in arm.parameters.into_iter().enumerate(){
   let field=format!("slot{index}");fields.push(Parameter{name:field.clone(),ty:parameter.ty});
   let value=Expr::Call{callee:Box::new(Expr::Variable("clone".into())),arguments:vec![Expr::Variable(parameter.name)]};
   values.push((field,value));
  }
  if fields.is_empty(){fields.push(Parameter{name:"unit".into(),ty:Type{name:"bool".into(),arguments:vec![]}});values.push(("unit".into(),Expr::Boolean(false)));}
  types.push(ast::TypeDecl::Struct(ast::StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:record.clone(),fields,public:false}));
  variants.push(ast::EnumVariant{name:variant.clone(),payload:Some(Type{name:record.clone(),arguments:vec![]})});
  body.push(ast::MatchArm{pattern:arm.pattern,body:vec![Statement::Return(Some(Expr::Call{
   callee:Box::new(Expr::Variable(format!("{name}::{variant}"))),arguments:vec![Expr::Record{name:record,fields:values}],
  }))]});targets.push(arm.target);
 }
 types.push(ast::TypeDecl::Enum(ast::EnumDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:name.clone(),variants,public:false}));
 let ty=Type{name,arguments:vec![]};ValueShape::parse_with_defs(&ty,types).map_err(|error|Error(error.0))?;
 Ok((ty,Statement::Match{scrutinee,arms:body},targets))
}
pub(crate) fn verify<'a>(shape:Option<&ValueShape>,targets:&[usize],mut parameters:impl FnMut(usize)->Option<&'a [ValueShape]>)->Result<()>{
 let Some(ValueShape::Enum{variants,..})=shape else{return fail("async match boundary requires a tagged packet")};
 if targets.is_empty()||targets.len()!=variants.len(){return fail("async match arm count mismatch");}
 for((_,payload),target)in variants.iter().zip(targets){
  let parameters=parameters(*target).ok_or_else(||Error("async match target out of range".into()))?;
  let Some(ValueShape::Struct{fields,..})=payload else{return fail("async match payload requires an input record")};
  if parameters.is_empty(){if fields.len()!=1||fields[0].1!=ValueShape::Bool{return fail("invalid empty match packet");}}
  else if fields.len()!=parameters.len()||fields.iter().zip(parameters).any(|((_,shape),expected)|shape!=expected){return fail("async match target signature mismatch");}
 }Ok(())
}
