//! Context preservation for compiler-created expression temporaries. The
//! regular HIR checks both original source and the expanded source.
use super::*;
#[derive(Clone)]
pub(crate) struct Hints<'a>{pub program:&'a ast::Program,pub locals:HashMap<String,Type>,pub actor_fields:HashMap<String,Type>,pub result:Option<Type>}
pub(crate) fn plain(name:&str)->Type{Type{name:name.into(),arguments:vec![]}}
pub(crate) fn child(ty:Option<&Type>,at:usize)->Option<Type>{ty.and_then(|ty|ty.arguments.get(at)).cloned()}
impl<'a> Hints<'a>{
 pub fn new(program:&'a ast::Program,function:&ast::Function)->Self{Self{program,locals:function.params.iter().map(|p|(p.name.clone(),p.ty.clone())).collect(),actor_fields:HashMap::new(),result:function.output.clone()}}
 pub fn field(&self,owner:&str,name:&str)->Option<Type>{self.program.types.iter().find_map(|ty|match ty{ast::TypeDecl::Struct(s)if s.name==owner=>s.fields.iter().find(|p|p.name==name).map(|p|p.ty.clone()),_=>None})}
 pub fn arguments(&self,name:&str,expected:Option<&Type>,args:&[Expr])->Vec<Option<Type>>{
  if let Some(t)=self.locals.get(name).filter(|t|t.name=="Fn"){return t.arguments.split_last().map(|(_,args)|args.iter().cloned().map(Some).collect()).unwrap_or_default();}
  if let Some(function)=self.program.items.iter().find_map(|i|match i{Item::Function(f)if f.name==name=>Some(f),_=>None}){return function.params.iter().map(|p|Some(p.ty.clone())).collect();}
  if let Some((params,_))=ast::value_builtins::signature(name){return params.into_iter().map(Some).collect();}
  if let Some((owner,variant))=name.rsplit_once("::"){if let Some(payload)=self.program.types.iter().find_map(|ty|match ty{ast::TypeDecl::Enum(e)if e.name==owner=>e.variants.iter().find(|v|v.name==variant).and_then(|v|v.payload.clone()),_=>None}){return vec![Some(payload)];}}
  match name{
   "Some"|"Ok"|"clone"=>vec![if name=="clone"{expected.cloned()}else{child(expected,0)}],"Err"=>vec![child(expected,1)],
   "vec_push"|"vec_insert"=>{let receiver=args.first().and_then(|v|self.ty(v,None));let mut values=vec![receiver.clone()];if name=="vec_insert"{values.push(Some(plain("u64")));}values.push(child(receiver.as_ref(),0));values},
   "map_put"=>{let receiver=args.first().and_then(|v|self.ty(v,None));vec![receiver.clone(),child(receiver.as_ref(),0),child(receiver.as_ref(),1)]},
   _=>vec![None;args.len()],
  }
 }
 pub fn ty(&self,value:&Expr,expected:Option<&Type>)->Option<Type>{match bare(value){
  Expr::Try(t)=>{
   let mut b_scope=self.clone();
   let mut body_ty=Some(plain(celc_parser::VOID_TYPE));
   if let Some((ast::Statement::Expr(tail),prefix))=t.body.split_last(){
    for st in prefix{
     if let ast::Statement::Let{name,ty,value}=st{
      if let Some(inferred)=ty.clone().or_else(||b_scope.ty(value,None)){
       b_scope.locals.insert(name.clone(),inferred);
      }
     }
    }
    body_ty=b_scope.ty(tail,if t.of_matcher.is_some(){None}else{expected});
   }
   if let Some((scrut,of_e))=&t.of_matcher{
    let mut o_scope=self.clone();
    if let Some(bt)=body_ty{o_scope.locals.insert(scrut.clone(),bt);}
    if let Some(ot)=o_scope.ty(of_e,expected){return Some(ot);}
   }else if let Some(bt)=body_ty{
    return Some(bt);
   }
   if let Some((c_scrut,ht,catch_e))=&t.catch_matcher{
    let mut c_scope=self.clone();
    let tup_ty=Type{
     name:ast::TUPLE_TYPE.into(),
     arguments:if *ht{vec![plain("atom"),plain("atom"),plain("String")]}else{vec![plain("atom"),plain("atom")]},
    };
    c_scope.locals.insert(c_scrut.clone(),tup_ty);
    return c_scope.ty(catch_e,expected);
   }
   expected.cloned()
  },
  Expr::Case{scrutinee,arms}=>{
   if let Some(hint)=ast::coalesce::constructor_hint(scrutinee,arms){
    return expected.cloned().or_else(||self.ty(hint,None));
   }
   let source=self.ty(scrutinee,None)?;
   arms.iter().find_map(|arm|{
    let (ast::Statement::Expr(value),prefix)=arm.body.split_last()? else{return None;};
    let mut scope=self.clone();
    if let Some(parameter)=super::matching::binding(&source,&arm.pattern,&self.program.types).ok()?{
     scope.locals.insert(parameter.name,parameter.ty);
    }
    for statement in prefix{
     if let ast::Statement::Let{name,ty,value}=statement{
      scope.locals.insert(name.clone(),ty.clone().or_else(||scope.ty(value,None))?);
     }
    }
    scope.ty(value,expected)
   })
  },
  Expr::Variable(name)=>self.locals.get(name).cloned().or_else(||expected.cloned()),
  Expr::Unary{operator,operand}if matches!(operator.as_str(),"await"|"bnot")=>self.ty(operand,expected),
  Expr::Unary{operator,operand}if operator=="try"=>child(self.ty(operand,self.result.as_ref()).as_ref(),0),
  Expr::Unary{operator,..}if celc_parser::list_patterns::pack_word_endian(operator).is_some()=>Some(plain("Binary")),
  Expr::Unary{operator,..}if celc_parser::list_patterns::is_to_u64_bits(operator)=>Some(plain("u64")),
  Expr::Unary{operator,..}if operator=="!"=>Some(plain("bool")),
  Expr::Unary{operator,..}if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>{
   Some(plain(celc_parser::narrow::typed_int_literal_target(operator).unwrap()))
  }
  Expr::Unary{operator,..}if celc_parser::narrow::checked_cast_target(operator).is_some()=>{
   let t=celc_parser::narrow::checked_cast_target(operator).unwrap();
   Some(celc_parser::Type{name:"Option".into(),arguments:vec![plain(t)]})
  }
  Expr::Call{callee,arguments}=>{if let Some(ty)=self.ty(callee,None){if ty.name=="Fn"{return ty.arguments.last().cloned();}}let Expr::Variable(name)=bare(callee)else{return None;};
   if name=="shared_new"{return expected.cloned().filter(|t|t.name=="Result"&&t.arguments.first().is_some_and(|t|t.name=="Shared")).or_else(||arguments.first().and_then(|e|self.ty(e,None)).map(|t|Type{name:"Result".into(),arguments:vec![Type{name:"Shared".into(),arguments:vec![t]},plain("String")]}));}
   if matches!(name.as_str(),"shared_get"|"shared_swap"|"shared_add"|"shared_set"){let t=arguments.first().and_then(|e|self.ty(e,None)).filter(|t|t.name=="Shared").and_then(|t|child(Some(&t),0));return t.map(|t|Type{name:"Result".into(),arguments:vec![if name=="shared_set"{plain("bool")}else{t},plain("String")]});}
   if name=="fn_ref"{if let Some(Expr::Variable(target))=arguments.first().map(bare){if let Ok(f)=crate::callables::resolve_function(self.program,target,arguments.len()-1,expected){return Some(Type{name:"Fn".into(),arguments:f.params.iter().skip(arguments.len()-1).map(|p|p.ty.clone()).chain(std::iter::once(f.output.clone().unwrap_or_else(||plain(celc_parser::VOID_TYPE)))).collect()});}}}
   if let Some(ty)=self.locals.get(name){if ty.name=="Fn"{return ty.arguments.last().cloned();}}
   self.program.items.iter().find_map(|i|match i{Item::Function(f)if f.name==*name=>f.output.clone(),_=>None})
    .or_else(||ast::value_builtins::signature(name).map(|(_,out)|out))
    .or_else(||if let Some((owner,_))=name.rsplit_once("::"){self.program.types.iter().any(|t|matches!(t,ast::TypeDecl::Enum(e)if e.name==owner)).then(||plain(owner))}else{None})
    .or_else(||match name.as_str(){
     "len"|"str_len"|"vec_capacity"=>Some(plain("u64")),
     "clone"|"vec_clone"=>arguments.first().and_then(|arg|self.ty(arg,expected)),
     "vec_pop"|"vec_remove"|"map_get"|"map_remove"=>{let receiver=arguments.first().and_then(|arg|self.ty(arg,None));child(receiver.as_ref(),usize::from(name.starts_with("map_"))).map(|value|Type{name:"Option".into(),arguments:vec![value]})},
     "map_at"=>{let receiver=arguments.first().and_then(|arg|self.ty(arg,None))?;(receiver.name=="Map"&&receiver.arguments.len()==2).then(||Type{name:ast::TUPLE_TYPE.into(),arguments:receiver.arguments})},
     "vec_from"=>{let elem_hint=child(expected,0);arguments.first().and_then(|arg|match arg{ast::Expr::Array(items)=>items.iter().find_map(|item|self.ty(item,elem_hint.as_ref())),_=>child(self.ty(arg,None).as_ref(),0)}).map(|element|Type{name:"Vec".into(),arguments:vec![element]}).or_else(||expected.cloned())},
     "str_eq"|"str_contains"|"str_starts_with"|"str_ends_with"|"str_is_empty"|"vec_is_empty"|"map_is_empty"|"map_has"=>Some(plain("bool")),
     "str_concat"|"str_slice"|"str_clone"=>Some(plain("String")),
     "binary_new"|"binary_concat"|"binary_slice"=>Some(plain("Binary")),
     ast::list_patterns::MATCH_INDEXED_ITEM|ast::list_patterns::MATCH_INDEXED_TAIL=>
      ast::list_patterns::indexed_pattern_type(&self.ty(arguments.first()?,None)?,name==ast::list_patterns::MATCH_INDEXED_TAIL),
     "str_find"=>Some(Type{name:"Option".into(),arguments:vec![plain("u64")]}),
     _=>expected.cloned(),
    })},
  // A tuple has no nominal declaration. Preserve each field type when
  // suspensions or `?` cause a tuple literal to be saved in a temporary.
  Expr::Record { name, fields } if name == ast::TUPLE_TYPE => {
   if let Some(tuple) = expected.filter(|ty| ty.name == *name && ty.arguments.len() == fields.len()) {
    return Some(tuple.clone());
   }
   let arguments = fields.iter().map(|(_, value)| self.ty(value, None)).collect::<Option<_>>()?;
   Some(Type { name: name.clone(), arguments })
  },
  Expr::Record{name,..}=>Some(plain(name)),
  Expr::Field{base,name}=>if matches!(bare(base),Expr::Variable(n)if n=="state"){self.actor_fields.get(name).cloned()}else{self.ty(base,None).and_then(|owner|if owner.name==ast::TUPLE_TYPE{let arity=owner.arguments.len();owner.arguments.into_iter().enumerate().find_map(|(idx,item)|(*name==ast::tuple_field(arity,idx)).then_some(item))}else{self.field(&owner.name,name)})},
  Expr::Index{base,..}=>child(self.ty(base,None).as_ref(),0),
  Expr::Array(values)=>expected.cloned().or_else(||values.first().and_then(|v|self.ty(v,None)).map(|element|Type{name:"Array".into(),arguments:vec![element,plain(&values.len().to_string())]})),
  Expr::Slice{base,..}=>self.ty(base,None).map(|owner|if owner.name=="Array"{Type{name:"Slice".into(),arguments:vec![owner.arguments[0].clone()]}}else{owner}),
  Expr::Binary{operator,left,right}=>if matches!(operator.as_str(),"=="|"!="|"<"|">"|"<="|">="|"&&"|"||"){Some(plain("bool"))}else{
   expected.cloned().or_else(||{
    if ast::float::is_literal_expression(left){self.ty(right,None).filter(|ty|matches!(ty.name.as_str(),"f32"|"f64"))}else{None}
   }).or_else(||self.ty(left,None)).or_else(||self.ty(right,None))
  },
  Expr::Boolean(_)=>Some(plain("bool")),Expr::String(_)=>Some(plain("String")),Expr::Integer(_)=>expected.cloned().or_else(||Some(plain("i64"))),Expr::UnsignedInteger(_)=>Some(plain("u64")),
  Expr::Float(_)=>Some(plain(expected.filter(|ty| matches!(ty.name.as_str(),"f32"|"f64")).map_or("f64",|ty|ty.name.as_str()))),
  Expr::WideInteger(_)=>Some(plain(expected.filter(|ty| matches!(ty.name.as_str(),"i128"|"u128")).map_or("u128",|ty|ty.name.as_str()))),
  Expr::Char(_)=>Some(plain("char")),Expr::Atom(_)=>Some(plain("atom")),
  Expr::Comprehension{output,qualifiers}=>{
   let mut scope=self.clone();for qualifier in qualifiers{match qualifier{
    ast::Qualifier::Generate{name,iterable}=>{if let Some(ty)=child(scope.ty(iterable,None).as_ref(),0){scope.locals.insert(name.clone(),ty);}},
    ast::Qualifier::BinaryGenerate{name,..}=>{scope.locals.insert(name.clone(),plain("u64"));},
    ast::Qualifier::MapGenerate{key,value,iterable}=>{let ty=scope.ty(iterable,None);if let Some(ty)=child(ty.as_ref(),0){scope.locals.insert(key.clone(),ty);}
if let Some(ty)=child(ty.as_ref(),1){scope.locals.insert(value.clone(),ty);}},
    _=>{},
   }}
   match output{
    ast::ComprehensionOutput::List(head)=>scope.ty(head,child(expected,0).as_ref()).map(|ty|Type{name:"Vec".into(),arguments:vec![ty]}),
    ast::ComprehensionOutput::Map{key,value}=>Some(Type{name:"Map".into(),arguments:vec![scope.ty(key,child(expected,0).as_ref())?,scope.ty(value,child(expected,1).as_ref())?]}),
    ast::ComprehensionOutput::Binary(_)=>Some(plain("Binary")),
   }
  },
  Expr::MapLiteral(entries)=>expected.cloned().or_else(||entries.first().and_then(|(k,v)|Some(Type{name:"Map".into(),arguments:vec![self.ty(k,None)?,self.ty(v,None)?]}))),
  Expr::BinaryLiteral(_)=>Some(plain("Binary")),_=>expected.cloned(),
 }}
}
