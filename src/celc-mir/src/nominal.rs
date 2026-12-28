//! Closed-world nominal type and Actor instances. Concrete schemas reach the
//! ordinary ownership/layout/Actor passes; no erased message ABI is introduced.
use super::*;
use celc_parser::Actor;
const INSTANCE:&str="__cel_instance_";
pub fn parameters<'a>(name:&str,types:&'a [TypeDecl])->Option<&'a [String]>{types.iter().find_map(|d|match d{
 TypeDecl::Struct(s)if s.name==name=>Some(s.type_params.as_slice()),TypeDecl::Enum(e)if e.name==name=>Some(e.type_params.as_slice()),_=>None,
})}
pub fn has_types(types:&[TypeDecl])->bool{types.iter().any(|d|match d{TypeDecl::Struct(s)=>!s.type_params.is_empty(),TypeDecl::Enum(e)=>!e.type_params.is_empty()})}
fn uses_patterns(expr:&Expr)->bool{
 match expr{
  Expr::Call{callee,arguments}=>matches!(callee.as_ref(),Expr::Variable(name)
   if matches!(name.as_str(),"__cel_format_values"|"to_string"|"__cel_codec_to_json"|"__cel_codec_to_term"|"__cel_codec_uct_encode"|"__cel_codec_uct_decode"|"__cel_codec_uct_decode_default"|"__cel_codec_term_eq"|"__cel_codec_iolist_size"|"__cel_codec_iolist_to_binary"|list_patterns::MATCH_EQUAL|list_patterns::MATCH_SHAPE|list_patterns::MATCH_SUBJECT|list_patterns::SCAN|celc_parser::FIELD_INDEX_MARKER)
    || name.ends_with("::from_json") || name.ends_with("::from_term"))||
   matches!(callee.as_ref(),Expr::Field{..})||
   uses_patterns(callee)||arguments.iter().any(uses_patterns),
  Expr::Case{scrutinee,arms}=>uses_patterns(scrutinee)||arms.iter().any(|arm|
   celc_parser::block_has_expression(&arm.body,&uses_patterns)),
  Expr::Try(t)=>t.of_matcher.as_ref().is_some_and(|(_,e)|uses_patterns(e))
   ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|uses_patterns(e))
   ||celc_parser::block_has_expression(&t.body,&uses_patterns)
   ||celc_parser::block_has_expression(&t.after_body,&uses_patterns),
  Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>uses_patterns(left)||uses_patterns(right),
  Expr::Typed{expression,..}|Expr::Group(expression)|Expr::Unary{operand:expression,..}|
  Expr::Field{base:expression,..}=>uses_patterns(expression),
  Expr::Record{fields,..}=>fields.iter().any(|(_,value)|uses_patterns(value)),
  Expr::Array(values)=>values.iter().any(uses_patterns),
  Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>
   celc_parser::comprehension::children(expr).into_iter().any(uses_patterns),
  Expr::Slice{base,start,end}=>uses_patterns(base)||start.iter().chain(end).any(|bound|uses_patterns(bound)),
  _=>false,
 }
}
pub fn needed(p:&Program)->bool{
 let function_uses_patterns=|function:&Function|celc_parser::block_has_expression(&function.body,&uses_patterns);
 heap::needed(p)||crate::traits::needed(p)||has_types(&p.types)||p.items.iter().any(|item|match item{
  Item::Function(function)=>function_uses_patterns(function),
  Item::Actor(actor)=>!actor.type_params.is_empty()||actor.handlers.iter().any(function_uses_patterns)||
   actor.state.iter().any(|field|uses_patterns(&field.initial)),
 })
}
/// Make a selected generic root reachable without executing a constructor.
pub fn actor_entry(p:&Program,selector:&str)->Result<(Program,String)>{
 let ty=celc_parser::parse_type(selector).map_err(|e|Error(e.into_iter().map(|e|e.message).collect::<Vec<_>>().join("; ")))?;
 let a=p.items.iter().find_map(|i|if let Item::Actor(a)=i{(a.name==ty.name).then_some(a)}else{None}).ok_or_else(||Error(format!("unknown Actor entry {selector}")))?;
 if a.type_params.len()!=ty.arguments.len(){return fail(format!("Actor {} requires {} type arguments",a.name,a.type_params.len()));}
 if ty.arguments.is_empty(){return Ok((p.clone(),ty.name));}
 let marker="__cel_nominal_entry";
 if p.items.iter().any(|i|matches!(i,Item::Function(f)if f.name==marker)){return fail("reserved generic Actor entry marker");}
 let mut p=p.clone();p.items.push(Item::Function(Function{name:marker.into(),type_params:vec![],type_bounds:vec![],where_clause:vec![],is_async:false,public:false,message_id:None,
  params:vec![celc_parser::Parameter{name:"capability".into(),ty:Type{name:"ActorRef".into(),arguments:vec![ty.clone()]}}],output:None,body:vec![]}));
 Ok((p,instance_name(&ty)?))
}
fn declaration(d:&TypeDecl)->(&str,&[String],&[Option<String>]){match d{TypeDecl::Struct(s)=>(&s.name,&s.type_params,&s.type_bounds),TypeDecl::Enum(e)=>(&e.name,&e.type_params,&e.type_bounds)}}
pub(super) fn predicates(d:&TypeDecl)->&[celc_parser::WherePredicate]{match d{TypeDecl::Struct(s)=>&s.where_clause,TypeDecl::Enum(e)=>&e.where_clause}}
fn bindings(params:&[String],args:&[Type])->Result<HashMap<String,String>>{
 if params.len()!=args.len(){return fail("nominal type argument count mismatch");}
 params.iter().zip(args).map(|(p,t)|Ok((p.clone(),type_name(t)?))).collect()
}
pub(crate) fn instance_name(t:&Type)->Result<String>{
 let text=type_name(t)?;let mut a=0xcbf29ce484222325u64;let mut b=0x84222325cbf29ce4u64;
 for byte in text.bytes(){a=(a^u64::from(byte)).wrapping_mul(0x100000001b3);b=(b^u64::from(byte)).wrapping_mul(0x100000001b3);}
 Ok(format!("{INSTANCE}{a:016x}{b:016x}"))
}
fn bounds(params:&[String],constraints:&[Option<String>],predicates:&[celc_parser::WherePredicate],args:&[Type],traits:Option<&crate::traits::Registry>)->Result<()>{
  if params.len()!=args.len()||params.len()!=constraints.len(){return fail("nominal type argument/constraint count mismatch");}
 if let Some(registry)=traits{return registry.finish_requirements(params,constraints,predicates,&mut bindings(params,args)?);}
 for(p,(bound,t))in params.iter().zip(constraints.iter().zip(args)){
  if bound.as_deref().is_some_and(|b|!matches!(b,"Scalar"|"Integer"|"Bool")){continue;}
  if !bound_allows(bound.as_deref(),&type_name(t)?){return fail(format!("type {} violates constraint {bound:?} on {p}",type_name(t)?));}
 }Ok(())
}
fn schema_type(t:&Type,vars:&[String],types:&[TypeDecl],actors:&HashMap<String,Actor>,depth:usize)->Result<()>{
 if depth>crate::sum_layout::max_type_depth(){return fail("nominal type nesting exceeds configured depth budget");}
 if vars.contains(&t.name){if !t.arguments.is_empty(){return fail("generic variable cannot have arguments");}return Ok(());}
 if crate::traits::projection(&t.name).is_some_and(|(owner,_)|vars.iter().any(|v|v==owner)){
  if !t.arguments.is_empty(){return fail("associated types cannot have type arguments");}return Ok(());
 }
 if let Some(d)=types.iter().find(|d|declaration(d).0==t.name){if declaration(d).1.len()!=t.arguments.len(){return fail(format!("type {} has wrong type argument count",t.name));}}
 else if let Some(a)=actors.get(&t.name){if a.type_params.len()!=t.arguments.len(){return fail(format!("Actor {} has wrong type argument count",t.name));}}
 else{let arity=match t.name.as_str(){"i64"|"u64"|"i128"|"u128"|"f32"|"f64"|"bool"|"atom"|"char"|celc_parser::VOID_TYPE|"String"|"string"|"Text"|"Binary"|"Json"|"Ref"|"TimerRef"|"Timeout"|"ExitReason"|"ProcessInfo"=>0,
  "Pid"|"MonitorRef" if t.arguments.len()<=1=>t.arguments.len(),
  name if celc_parser::narrow::NarrowInt::from_name(name).is_some()=>0,
  celc_parser::TUPLE_TYPE if t.arguments.len()<=celc_parser::MAX_TUPLE_FIELDS=>t.arguments.len(),
  "Fn" if !t.arguments.is_empty()=>t.arguments.len(),"Heap"|"Owned"|"Option"|"Vec"|"Slice"|"Shared"|"ActorRef"|"ChildRef"|"RemoteRef"|"RequestRef"|"RemoteMonitorRef"=>1,"Result"|"Map"|"Array"=>2,_=>return fail(format!("unknown nominal field/signature type {}",t.name))};
  if t.arguments.len()!=arity{return fail(format!("type {} has wrong type argument count",t.name));}
 }
 for(i,t2)in t.arguments.iter().enumerate(){if t.name=="Array"&&i==1{if !t2.arguments.is_empty()||t2.name.parse::<usize>().map_or(true,|n|n>isize::MAX as usize){return fail("invalid generic array length");}}else{schema_type(t2,vars,types,actors,depth+1)?;}}
 Ok(())
}
pub(crate) fn validate_signature_type(t:&Type,vars:&[String],p:&Program)->Result<()>{let actors=p.items.iter().filter_map(|i|if let Item::Actor(a)=i{Some((a.name.clone(),a.clone()))}else{None}).collect();schema_type(t,vars,&p.types,&actors,0)}
pub(super) fn validate_instance_with_traits(t:&Type,types:&[TypeDecl],actors:&HashMap<String,Actor>,traits:Option<&crate::traits::Registry>)->Result<()>{
 schema_type(t,&[],types,actors,0)?;
 fn check(t:&Type,types:&[TypeDecl],actors:&HashMap<String,Actor>,traits:Option<&crate::traits::Registry>)->Result<()>{
  if let Some(d)=types.iter().find(|d|declaration(d).0==t.name){let(_,params,bs)=declaration(d);bounds(params,bs,predicates(d),&t.arguments,traits)?;}
  if let Some(a)=actors.get(&t.name){bounds(&a.type_params,&a.type_bounds,&a.where_clause,&t.arguments,traits)?;}
  for(i,a)in t.arguments.iter().enumerate(){if t.name!="Array"||i!=1{check(a,types,actors,traits)?;}}Ok(())
 }check(t,types,actors,traits)
}
fn validate_templates(p:&Program)->Result<()>{
 let actors=p.items.iter().filter_map(|i|if let Item::Actor(a)=i{Some((a.name.clone(),a.clone()))}else{None}).collect::<HashMap<_,_>>();
 let mut names=HashSet::new();
 for(name,params,bs)in p.types.iter().map(declaration).chain(actors.values().map(|a|(a.name.as_str(),a.type_params.as_slice(),a.type_bounds.as_slice()))){
  let capability=|name:&str|matches!(name,"Pid"|"TimerRef"|"Timeout"|"ExitReason"|"ProcessInfo"|"ActorRef"|"MonitorRef"|"ChildRef"|"RemoteRef"|"RequestRef"|"RemoteMonitorRef"|"Ref"|"ActorExit"|"ActorExitSignal"|"SupervisionInfo"|"ChildInfo"|"NodeInfo"|"NodeMonitorRef"|"NodeDown"|"RemoteActorDown");
  if !names.insert(name)||builtin_type_name(name)||capability(name)||[INSTANCE,"__cel_local_","__cel_shared_","__cel_fn_"].iter().any(|p|name.starts_with(p)){return fail("duplicate or reserved nominal declaration name");}
  if params.len()>8||params.len()!=bs.len(){return fail("invalid nominal generic parameter count");}
  let mut distinct=HashSet::new();for(param,bound)in params.iter().zip(bs){
   if !symbol(param)||builtin_type_name(param)||capability(param)||param.starts_with("__cel_")||!distinct.insert(param){return fail("invalid nominal type parameter");}
   if !crate::traits::Registry::from_program(p).valid_bound(bound.as_deref()){return fail("unsupported nominal generic constraint");}
  }
 }
 let registry=crate::traits::Registry::from_program(p);
 for d in &p.types{let(_,ps,bs)=declaration(d);registry.validate_requirements(ps,bs,predicates(d),p)?;if ps.is_empty(){registry.finish_requirements(ps,bs,predicates(d),&mut HashMap::new())?;}}
 for a in actors.values(){registry.validate_requirements(&a.type_params,&a.type_bounds,&a.where_clause,p)?;if a.type_params.is_empty(){registry.finish_requirements(&[],&[],&a.where_clause,&mut HashMap::new())?;}}
 for d in &p.types{let(_,vars,bs)=declaration(d);match d{TypeDecl::Struct(s)=>for f in &s.fields{schema_type(&f.ty,vars,&p.types,&actors,0)?;registry.validate_projections(&f.ty,vars,bs,None)?;},TypeDecl::Enum(e)=>for v in &e.variants{if let Some(t)=&v.payload{schema_type(t,vars,&p.types,&actors,0)?;registry.validate_projections(t,vars,bs,None)?;}}}}
 for a in actors.values(){for t in a.params.iter().map(|p|&p.ty).chain(a.state.iter().map(|s|&s.ty)).chain(a.handlers.iter().flat_map(|h|h.params.iter().map(|p|&p.ty).chain(h.output.iter()))){schema_type(t,&a.type_params,&p.types,&actors,0)?;registry.validate_projections(t,&a.type_params,&a.type_bounds,None)?;}}
 Ok(())
}
// Complete substitution includes explicit constructor types inside expressions.
pub(super) fn substitute_expr(e:&Expr,b:&HashMap<String,String>)->Result<Expr>{map_expr(e,&mut |t|substitute(t,b))}
fn map_expr(e:&Expr,ty:&mut impl FnMut(&Type)->Result<Type>)->Result<Expr>{
 if let Some(e)=celc_parser::comprehension::map_children(e,&mut |e|map_expr(e,ty)){return e;}
 Ok(match e{
  Expr::Case{scrutinee,arms}=>Expr::Case{scrutinee:Box::new(map_expr(scrutinee,ty)?),
   arms:arms.iter().map(|arm|Ok(celc_parser::MatchArm{
    pattern:arm.pattern.clone(),body:map_body(&arm.body,ty)?,
   })).collect::<Result<_>>()?},
  Expr::Try(t)=>Expr::Try(Box::new(celc_parser::TryCatchExpr{
   body:map_body(&t.body,ty)?,
   of_matcher:match &t.of_matcher{Some((s,e))=>Some((s.clone(),Box::new(map_expr(e,ty)?))),None=>None},
   catch_matcher:match &t.catch_matcher{Some((s,ht,e))=>Some((s.clone(),*ht,Box::new(map_expr(e,ty)?))),None=>None},
   after_body:map_body(&t.after_body,ty)?,
  })),
  Expr::Typed{ty:t,expression}=>Expr::Typed{ty:ty(t)?,expression:Box::new(map_expr(expression,ty)?)},
  Expr::Call{callee,arguments}=>Expr::Call{callee:Box::new(map_expr(callee,ty)?),arguments:arguments.iter().map(|e|map_expr(e,ty)).collect::<Result<_>>()?},
  Expr::Unary{operator,operand}=>Expr::Unary{operator:operator.clone(),operand:Box::new(map_expr(operand,ty)?)},
  Expr::Binary{operator,left,right}=>Expr::Binary{operator:operator.clone(),left:Box::new(map_expr(left,ty)?),right:Box::new(map_expr(right,ty)?)},
  Expr::Group(e)=>Expr::Group(Box::new(map_expr(e,ty)?)),Expr::Field{base,name}=>Expr::Field{base:Box::new(map_expr(base,ty)?),name:name.clone()},
  Expr::Record{name,fields}=>Expr::Record{name:name.clone(),fields:fields.iter().map(|(n,e)|Ok((n.clone(),map_expr(e,ty)?))).collect::<Result<_>>()?},
  Expr::Array(v)=>Expr::Array(v.iter().map(|e|map_expr(e,ty)).collect::<Result<_>>()?),
  Expr::Index{base,index}=>Expr::Index{base:Box::new(map_expr(base,ty)?),index:Box::new(map_expr(index,ty)?)},
  Expr::Slice{base,start,end}=>Expr::Slice{base:Box::new(map_expr(base,ty)?),start:start.as_deref().map(|e|map_expr(e,ty).map(Box::new)).transpose()?,end:end.as_deref().map(|e|map_expr(e,ty).map(Box::new)).transpose()?},
  _=>e.clone(),
 })
}
fn map_body(body:&[Statement],ty:&mut impl FnMut(&Type)->Result<Type>)->Result<Vec<Statement>>{
 let mut body=body.to_vec();
 map_block(&mut body,ty)?;
 Ok(body)
}
fn map_block(body:&mut [Statement],ty:&mut impl FnMut(&Type)->Result<Type>)->Result<()>{
 for s in body{match s{
  Statement::Let{ty:annotation,value,..}=>{*annotation=annotation.as_ref().map(&mut *ty).transpose()?;*value=map_expr(value,ty)?;},
  Statement::Return(Some(e))|Statement::Expr(e)=>*e=map_expr(e,ty)?,
  Statement::If{condition,then_body,else_body}=>{*condition=map_expr(condition,ty)?;map_block(then_body,ty)?;map_block(else_body,ty)?;},
  Statement::While{condition,body}=>{*condition=map_expr(condition,ty)?;map_block(body,ty)?;},
  Statement::For{iterable,body,..}=>{*iterable=map_expr(iterable,ty)?;map_block(body,ty)?;},
  Statement::Block(body)=>map_block(body,ty)?,Statement::Match{scrutinee,arms}=>{*scrutinee=map_expr(scrutinee,ty)?;for a in arms{map_block(&mut a.body,ty)?;}},_=>{},
 }}Ok(())
}
pub(crate) fn substitute_body(body:&mut [Statement],b:&HashMap<String,String>)->Result<()>{
 map_block(body,&mut |ty|substitute(ty,b))
}
struct Expansion<'a>{source:&'a Program,cache:HashMap<String,Type>,identities:HashMap<String,String>,active:HashSet<String>,types:Vec<TypeDecl>,actors:Vec<Actor>,heaps:Vec<(Type,Type,Type)>,formatters:std::collections::BTreeMap<String,Type>,comparisons:std::collections::BTreeMap<String,Type>,codecs:std::collections::BTreeMap<(String,String),Type>}
impl<'a> Expansion<'a>{
 fn new(source:&'a Program)->Self{Self{source,cache:HashMap::new(),identities:HashMap::new(),active:HashSet::new(),types:Vec::new(),actors:Vec::new(),heaps:Vec::new(),formatters:Default::default(),comparisons:Default::default(),codecs:Default::default()}}
 fn ty(&mut self,t:&Type)->Result<Type>{
  if matches!(t.name.as_str(),"Heap"|"Owned"){
   if t.arguments.len()!=1{return fail("Heap/Owned requires one payload type");}let key=type_name(t)?;if let Some(t)=self.cache.get(&key){return Ok(t.clone());}
   if self.cache.len()>=celc_parser::value_limits::max_specializations().map_err(Error)?{return fail("nominal instance budget exceeded");}
   let name=if t.name=="Owned"{heap::owned_identity(t,self.source)?}else{heap::identity(t,self.source)?};if let Some(old)=self.identities.insert(name.clone(),key.clone()){if old!=key{return fail("Heap identity collision");}}let result=typ(&name);self.cache.insert(key,result.clone());self.types.push(if t.name=="Owned"{heap::owned_carrier(name.clone())}else{heap::carrier(name.clone())});self.heaps.push((t.clone(),result.clone(),t.arguments[0].clone()));return Ok(result);
  }
  if self.active.len()>crate::sum_layout::max_type_depth(){return fail("nominal instance nesting exceeds configured depth budget");}
  let definition=self.source.types.iter().find(|d|declaration(d).0==t.name).cloned();
  let actor=self.source.items.iter().find_map(|i|if let Item::Actor(a)=i{(a.name==t.name).then(||a.clone())}else{None});
  let params=definition.as_ref().map(|d|declaration(d).1).or_else(||actor.as_ref().map(|a|a.type_params.as_slice()));
  if let Some(params)=params{if params.len()!=t.arguments.len(){return fail(format!("{} requires {} type arguments",t.name,params.len()));}}
  if params.is_none_or(|p|p.is_empty()){return Ok(Type{name:t.name.clone(),arguments:t.arguments.iter().enumerate().map(|(i,t2)|if t.name=="Array"&&i==1{Ok(t2.clone())}else{self.ty(t2)}).collect::<Result<_>>()?});}
  let key=type_name(t)?;if self.active.contains(&key){return fail("recursive nominal layout is not supported");}
if let Some(t)=self.cache.get(&key){return Ok(t.clone());}
  if self.cache.len()>=celc_parser::value_limits::max_specializations().map_err(Error)?{return fail("nominal instance budget exceeded");}
  let name=instance_name(t)?;if let Some(old)=self.identities.insert(name.clone(),key.clone()){if old!=key{return fail("nominal instance identity collision");}}
  if self.source.types.iter().any(|d|declaration(d).0==name)||self.source.items.iter().any(|i|matches!(i,Item::Actor(a)if a.name==name&&!a.type_params.is_empty())){return fail("nominal instance conflicts with source declaration");}
  let result=typ(&name);self.cache.insert(key.clone(),result.clone());self.active.insert(key.clone());
  let mut b=bindings(params.unwrap(),&t.arguments)?;
  let registry=crate::traits::Registry::from_program(self.source);
  if let Some(d)=&definition{registry.finish_requirements(declaration(d).1,declaration(d).2,predicates(d),&mut b)?;}
  if let Some(a)=&actor{registry.finish_requirements(&a.type_params,&a.type_bounds,&a.where_clause,&mut b)?;}
  if let Some(mut d)=definition{match &mut d{
   TypeDecl::Struct(s)=>{s.name=name.clone();s.type_params.clear();s.type_bounds.clear();s.where_clause.clear();for f in &mut s.fields{f.ty=self.ty(&substitute(&f.ty,&b)?)?;}},
   TypeDecl::Enum(e)=>{e.name=name.clone();e.type_params.clear();e.type_bounds.clear();e.where_clause.clear();for v in &mut e.variants{v.payload=v.payload.as_ref().map(|t|self.ty(&substitute(t,&b)?)).transpose()?;}},
  }self.types.push(d);}
  if let Some(mut a)=actor{a.name=name;a.type_params.clear();a.type_bounds.clear();a.where_clause.clear();
   for p in &mut a.params{p.ty=substitute(&p.ty,&b)?;}for f in &mut a.state{f.ty=substitute(&f.ty,&b)?;f.initial=substitute_expr(&f.initial,&b)?;}
   for h in &mut a.handlers{for p in &mut h.params{p.ty=substitute(&p.ty,&b)?;}h.output=h.output.as_ref().map(|t|substitute(t,&b)).transpose()?;substitute_body(&mut h.body,&b)?;}
   for u in &mut a.upgrades{substitute_body(&mut u.body,&b)?;}
   self.actors.push(a);
  }self.active.remove(&key);Ok(result)
 }
 fn expr(&mut self,e:&Expr)->Result<Expr>{
  if let Expr::Typed{ty,expression}=e{
   let target=self.ty(ty)?;
   if let Expr::Call{callee,arguments}=expression.as_ref(){
    if let Expr::Variable(name) = callee.as_ref() {
     if let Some(kind) = name.strip_prefix("__cel_codec_") {
      if matches!(kind, "to_json" | "from_json" | "to_term" | "from_term" | "uct_encode" | "uct_decode" | "uct_decode_default" | "term_eq" | "iolist_size" | "iolist_to_binary") {
       let fn_name = format!("__cel_codec_fn_{kind}_{}", instance_name(&target)?);
       self.codecs.insert((kind.to_owned(), fn_name.clone()), target);
       return Ok(Expr::Call {
        callee: Box::new(Expr::Variable(fn_name)),
        arguments: arguments.iter().map(|arg| self.expr(arg)).collect::<Result<_>>()?,
       });
      }
     }
    }
    if matches!(callee.as_ref(), Expr::Variable(name) if name == "__cel_format_values") {
     let name = format!("__cel_format_{}", instance_name(&target)?);
     self.formatters.insert(name.clone(), target);
     return Ok(Expr::Call { callee: Box::new(Expr::Variable(name)),
      arguments: arguments.iter().map(|arg| self.expr(arg)).collect::<Result<_>>()? });
    }
    if matches!(callee.as_ref(),Expr::Variable(name) if name==list_patterns::MATCH_EQUAL){
     let lowered_args:Vec<Expr>=arguments.iter().map(|arg|self.expr(arg)).collect::<Result<_>>()?;
     if target.arguments.is_empty() && lowered_args.len()==2 {
      if matches!(target.name.as_str(),"i8"|"i16"|"i32"|"i64"|"i128"|"u8"|"u16"|"u32"|"u64"|"u128"|"bool"|"char"|"atom"){
       return Ok(Expr::Binary{operator:"==".into(),left:Box::new(lowered_args[0].clone()),right:Box::new(lowered_args[1].clone())});
      }
      if target.name=="String"{
       return Ok(Expr::Call{callee:Box::new(Expr::Variable("str_eq".into())),arguments:lowered_args});
      }
      if target.name=="Ref"{
       return Ok(Expr::Call{callee:Box::new(Expr::Variable("ref_eq".into())),arguments:lowered_args});
      }
     }
     let name=format!("__cel_heap_match_{}",instance_name(&target)?);
     if self.comparisons.insert(name.clone(),target.clone()).is_some_and(|old|old!=target){
      return fail("pattern comparison type identity collision");
     }
     return Ok(Expr::Call{callee:Box::new(Expr::Variable(name)),arguments:lowered_args});
    }
   }
   return self.expr(&rename_owner(expression,&ty.name,&target.name));
  }
  if let Some(e)=celc_parser::comprehension::map_children(e,&mut |e|self.expr(e)){return e;}
  Ok(match e{
   Expr::Case{scrutinee,arms}=>{
    let mut arms=arms.clone();
    for arm in &mut arms{self.body(&mut arm.body)?;}
    Expr::Case{scrutinee:Box::new(self.expr(scrutinee)?),arms}
   },
   Expr::Try(t)=>{
    let mut body=t.body.clone();
    self.body(&mut body)?;
    let of_matcher=match &t.of_matcher{
     Some((s,e))=>Some((s.clone(),Box::new(self.expr(e)?))),
     None=>None,
    };
    let catch_matcher=match &t.catch_matcher{
     Some((s,ht,e))=>Some((s.clone(),*ht,Box::new(self.expr(e)?))),
     None=>None,
    };
    let mut after_body=t.after_body.clone();
    self.body(&mut after_body)?;
    Expr::Try(Box::new(celc_parser::TryCatchExpr{body,of_matcher,catch_matcher,after_body}))
   },
   Expr::Call{callee,arguments}=>Expr::Call{callee:Box::new(self.expr(callee)?),arguments:arguments.iter().map(|e|self.expr(e)).collect::<Result<_>>()?},
   Expr::Unary{operator,operand}=>Expr::Unary{operator:operator.clone(),operand:Box::new(self.expr(operand)?)},
   Expr::Binary{operator,left,right}=>Expr::Binary{operator:operator.clone(),left:Box::new(self.expr(left)?),right:Box::new(self.expr(right)?)},
   Expr::Group(e)=>Expr::Group(Box::new(self.expr(e)?)),Expr::Field{base,name}=>Expr::Field{base:Box::new(self.expr(base)?),name:name.clone()},
   Expr::Record{name,fields}=>Expr::Record{name:name.clone(),fields:fields.iter().map(|(n,e)|Ok((n.clone(),self.expr(e)?))).collect::<Result<_>>()?},
   Expr::Array(v)=>Expr::Array(v.iter().map(|e|self.expr(e)).collect::<Result<_>>()?),
   Expr::Index{base,index}=>Expr::Index{base:Box::new(self.expr(base)?),index:Box::new(self.expr(index)?)},
   Expr::Slice{base,start,end}=>Expr::Slice{base:Box::new(self.expr(base)?),start:start.as_deref().map(|e|self.expr(e).map(Box::new)).transpose()?,end:end.as_deref().map(|e|self.expr(e).map(Box::new)).transpose()?},
   _=>e.clone(),
  })
 }
 fn body(&mut self,body:&mut [Statement])->Result<()>{for s in body{match s{
  Statement::Let{ty,value,..}=>{*ty=ty.as_ref().map(|t|self.ty(t)).transpose()?;*value=self.expr(value)?;},Statement::Return(Some(e))|Statement::Expr(e)=>*e=self.expr(e)?,
  Statement::Block(b)=>self.body(b)?,Statement::If{condition,then_body,else_body}=>{*condition=self.expr(condition)?;self.body(then_body)?;self.body(else_body)?;},
  Statement::While{condition,body}=>{*condition=self.expr(condition)?;self.body(body)?;},Statement::For{iterable,body,..}=>{*iterable=self.expr(iterable)?;self.body(body)?;},
  Statement::Match{scrutinee,arms}=>{*scrutinee=self.expr(scrutinee)?;for a in arms{self.body(&mut a.body)?;}},_=>{},
 }}Ok(())}
 fn function(&mut self,f:&mut Function)->Result<()>{f.where_clause.clear();for p in &mut f.params{p.ty=self.ty(&p.ty)?;}f.output=f.output.as_ref().map(|t|self.ty(t)).transpose()?;self.body(&mut f.body)}
 fn finish(&mut self,p:&Program)->Result<Program>{
  let mut result=p.clone();result.types.retain(|d|declaration(d).1.is_empty());
  for d in &mut result.types{match d{TypeDecl::Struct(s)=>{s.where_clause.clear();for f in &mut s.fields{f.ty=self.ty(&f.ty)?;}},TypeDecl::Enum(e)=>{e.where_clause.clear();for v in &mut e.variants{v.payload=v.payload.as_ref().map(|t|self.ty(t)).transpose()?;}}}}
  for i in &mut result.items{match i{Item::Function(f)=>self.function(f)?,Item::Actor(a)=>{
   a.where_clause.clear();
   for p in &mut a.params{p.ty=self.ty(&p.ty)?;}for f in &mut a.state{f.ty=self.ty(&f.ty)?;f.initial=self.expr(&f.initial)?;}
   for h in &mut a.handlers{self.function(h)?;}for u in &mut a.upgrades{self.body(&mut u.body)?;}
  }}}
  let mut index=0;while index<self.heaps.len(){let payload=self.heaps[index].2.clone();self.heaps[index].2=self.ty(&payload)?;index+=1;}
  result.types.extend(self.types.clone());
  for(source,carrier,payload)in &self.heaps{result.items.extend(heap::functions(source,carrier,payload,&result.types)?);}
  if !self.formatters.is_empty() {
   for (name, ty) in &self.formatters {
    result.items.extend(heap::format_functions(name, ty, &self.heaps, &self.identities, &result.types)?);
   }
  }
  if !self.codecs.is_empty() {
   for ((kind, name), ty) in &self.codecs {
    result.items.extend(heap::codec_functions(kind, name, ty, &result.types)?);
   }
  }
  if !self.comparisons.is_empty(){
   let mut lists=self.identities.iter().filter(|(_,descriptor)|descriptor.strip_prefix(list_patterns::LINKED_LIST)
    .is_some_and(|rest|rest.starts_with('<'))).map(|(name,_)|name.clone()).collect::<Vec<_>>();
   lists.sort();
   for (name,ty) in &self.comparisons{
    result.items.extend(heap::match_functions(name,ty,&lists,&result.types)?);
   }
  }
  Ok(result)
 }
}
fn rename_owner(e:&Expr,source:&str,target:&str)->Expr{match e{
 Expr::Variable(n)if n==source=>Expr::Variable(target.into()),Expr::Variable(n)if n.starts_with(&format!("{source}::"))=>Expr::Variable(format!("{target}{}",&n[source.len()..])),
 Expr::Record{name,fields}if name==source=>Expr::Record{name:target.into(),fields:fields.clone()},
 Expr::Call{callee,arguments}=>Expr::Call{callee:Box::new(rename_owner(callee,source,target)),arguments:arguments.clone()},_=>e.clone(),
}}
pub(super) fn validate_layout(t:&Type,types:&[TypeDecl],registry:&crate::traits::Registry)->Result<()>{
 validate_instance_with_traits(t,types,&HashMap::new(),Some(registry))?;
 let(traits,impls)=registry.declarations();let source=Program{aliases:Vec::new(),traits,impls,module:None,imports:vec![],types:types.to_vec(),items:vec![],spans:Default::default()};let mut expansion=Expansion::new(&source);let t=expansion.ty(&callable_placeholder(t))?;
 let mut definitions=types.iter().filter(|d|declaration(d).1.is_empty()).cloned().collect::<Vec<_>>();
 for d in &mut definitions{match d{TypeDecl::Struct(s)=>for f in &mut s.fields{f.ty=expansion.ty(&callable_placeholder(&f.ty))?;},TypeDecl::Enum(e)=>for v in &mut e.variants{v.payload=v.payload.as_ref().map(|t|expansion.ty(&callable_placeholder(t))).transpose()?;}}}
 definitions.extend(expansion.types);super::super::sum_layout::ValueShape::parse_with_defs(&t,&definitions).map(|_|()).map_err(|e|Error(e.0))
}
#[derive(Clone,Default)]
pub struct Registry{origins:HashMap<String,Type>}
impl Registry{
 pub fn restore(&self,t:&Type)->Type{if let Some(original)=self.origins.get(&t.name){return original.clone();}Type{name:t.name.clone(),arguments:t.arguments.iter().map(|a|self.restore(a)).collect()}}
 pub fn merge(&mut self,other:&Self)->Result<()>{for(n,t)in &other.origins{if self.origins.get(n).is_some_and(|old|old!=t){return fail("retained nominal identity collision");}self.origins.insert(n.clone(),t.clone());}Ok(())}
 pub fn retain_names(&mut self,names:&HashSet<String>){self.origins.retain(|name,_|names.contains(name));}
 pub fn display_name(&self,name:&str)->Option<String>{self.origins.get(name).and_then(|t|type_name(t).ok())}
}
pub fn prepare(p:&Program)->Result<Program>{Ok(prepare_registered(p)?.0)}
pub fn prepare_registered(p:&Program)->Result<(Program,Registry)>{
 if p.items.iter().any(|i|matches!(i,Item::Function(f)if heap::operation(&f.name))){return fail("Heap operation names are reserved");}
 let normalized=celc_parser::local_infer::normalize_program(p);
 let p=normalized.as_ref().unwrap_or(p);
 let prepared=crate::traits::lower(p)?;
 let normalized_after_traits=celc_parser::local_infer::normalize_program(&prepared);
 let p=normalized_after_traits.as_ref().unwrap_or(&prepared);
 validate_templates(p)?;let mut actors=Vec::<Actor>::new();
 loop{let mut source=p.clone();source.items.extend(actors.iter().cloned().map(Item::Actor));
  let specialized=specialize_inner(&source)?;let mut expansion=Expansion::new(p);let mut result=expansion.finish(&specialized)?;result.traits.clear();result.impls.clear();
  let mut added=false;for a in expansion.actors{if !actors.iter().any(|old|old.name==a.name){actors.push(a);added=true;}}
  if !added{
   let origins=expansion.identities.into_iter().map(|(name,descriptor)|Ok((name,concrete(&descriptor)?))).collect::<Result<HashMap<_,_>>>()?;
   for actor in &actors{
    let Some(template)=origins.get(&actor.name)else{continue};
    for handler in &actor.handlers{
     let original=celc_parser::actor_handler_span_key(&template.name,&handler.name);
     if let Some(spans)=p.spans.get(&original){
      result.spans.insert(celc_parser::actor_handler_span_key(&actor.name,&handler.name),spans.clone());
     }
    }
   }
   return Ok((result,Registry{origins}));
  }
 }
}
