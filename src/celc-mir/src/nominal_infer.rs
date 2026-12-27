use super::*;
impl State{
 pub(super) fn trait_infer(&self,e:&Expr,locals:&HashMap<String,String>)->Option<String>{
  let Expr::Call{callee,arguments}=e else{return None};let Expr::Variable(name)=callee.as_ref()else{return None};
  let (declaring,method)=self.traits.method(name).ok()??;if method.params.len()!=arguments.len(){return None;}
  let mut vars=HashSet::from(["Self".into()]); for tp in &method.type_params{vars.insert(tp.clone());} let mut b=HashMap::new();
  for(p,a)in method.params.iter().zip(arguments){let hint=resolved_hint(&p.ty,&vars,&b);if let Some(actual)=self.infer_argument(a,locals,hint.as_deref()){bind_formal(&p.ty,&actual,&vars,&mut b).ok()?;}}
  self.traits.extend_bindings(&["Self".into()],&[Some(declaring)],&mut b).ok()?;
  type_name(&substitute(method.output.as_ref()?,&b).ok()?).ok()
 }
 fn dependent_bindings(&self,params:&[String],bounds:&[Option<String>],predicates:&[celc_parser::WherePredicate],args:&[Type])->Option<HashMap<String,String>>{
  let mut b=params.iter().zip(args).map(|(p,t)|Some((p.clone(),type_name(t).ok()?))).collect::<Option<HashMap<_,_>>>()?;
  self.traits.finish_requirements(params,bounds,predicates,&mut b).ok()?;Some(b)
 }
 pub(super) fn struct_fields(&self,ty:&Type)->Option<Vec<celc_parser::Parameter>>{
  let decl=self.types.iter().find_map(|d|if let TypeDecl::Struct(s)=d{(s.name==ty.name).then_some(s)}else{None})?;
  let b=self.dependent_bindings(&decl.type_params,&decl.type_bounds,&decl.where_clause,&ty.arguments)?;
  decl.fields.iter().map(|p|Some(celc_parser::Parameter{name:p.name.clone(),ty:substitute(&p.ty,&b).ok()?})).collect()
 }
 pub(super) fn enum_payload(&self,ty:&Type,variant:&str)->Option<Option<Type>>{
  let decl=self.types.iter().find_map(|d|if let TypeDecl::Enum(e)=d{(e.name==ty.name).then_some(e)}else{None})?;
  if decl.type_params.len()!=ty.arguments.len(){return None;}
  let b=self.dependent_bindings(&decl.type_params,&decl.type_bounds,&decl.where_clause,&ty.arguments)?;
  decl.variants.iter().find(|v|v.name==variant)?.payload.as_ref().map(|t|substitute(t,&b)).transpose().ok()
 }
 pub(super) fn record_type(&self,name:&str,fields:&[(String,Expr)],locals:&HashMap<String,String>,expected:Option<&str>)->Option<Type>{
  let decl=self.types.iter().find_map(|d|if let TypeDecl::Struct(s)=d{(s.name==name).then_some(s)}else{None})?;
  if decl.type_params.is_empty(){return Some(typ(name));}
  if let Some(t)=expected.and_then(|t|concrete(t).ok()).filter(|t|t.name==name){return Some(t);}
  let vars=decl.type_params.iter().cloned().collect::<HashSet<_>>();let mut b=HashMap::new();
  for (name,e)in fields{
   // Synthesized defaults are contextual. Infer the nominal arguments from
   // explicit fields first, then typecheck every field in nominal_expr.
   if matches!(e,Expr::Call{callee,..}if matches!(callee.as_ref(),Expr::Variable(n)if celc_parser::record_lowering::field_helper_parts(n).is_some())){continue;}
   let formal=&decl.fields.iter().find(|p|p.name==*name)?.ty;let hint=resolved_hint(formal,&vars,&b);let actual=self.infer_argument(e,locals,hint.as_deref())?;bind_formal(formal,&actual,&vars,&mut b).ok()?;
  }
  self.traits.infer_bindings(&decl.type_params,&decl.type_bounds,&decl.where_clause,&mut b).ok()?;
  Some(Type{name:name.into(),arguments:decl.type_params.iter().map(|p|concrete(b.get(p)?).ok()).collect::<Option<_>>()?})
 }
 pub(super) fn enum_type(&self,name:&str,args:&[Expr],locals:&HashMap<String,String>,expected:Option<&str>)->Option<Type>{
  let(owner,variant)=name.rsplit_once("::")?;
  let decl=self.types.iter().find_map(|d|if let TypeDecl::Enum(e)=d{(e.name==owner).then_some(e)}else{None})?;
  if decl.type_params.is_empty(){return Some(typ(owner));}
  if let Some(t)=expected.and_then(|t|concrete(t).ok()).filter(|t|t.name==owner){return Some(t);}
  let payload=decl.variants.iter().find(|v|v.name==variant)?.payload.as_ref()?;
  let vars=decl.type_params.iter().cloned().collect::<HashSet<_>>();let mut b=HashMap::new();
  bind_formal(payload,&self.infer(args.first()?,locals)?,&vars,&mut b).ok()?;
  self.traits.infer_bindings(&decl.type_params,&decl.type_bounds,&decl.where_clause,&mut b).ok()?;
  Some(Type{name:owner.into(),arguments:decl.type_params.iter().map(|p|concrete(b.get(p)?).ok()).collect::<Option<_>>()?})
 }
 pub(super) fn actor_type(&self,e:&Expr)->Option<Type>{match e{
  Expr::Typed{ty,..}if self.actors.contains_key(&ty.name)=>Some(ty.clone()),Expr::Variable(n)if self.actors.contains_key(n)=>Some(typ(n)),Expr::Group(e)=>self.actor_type(e),_=>None,
 }}
 pub(super) fn actor_signature(&self,e:&Expr)->Option<(Vec<Type>,Option<Type>)>{
  let(ty,name)=match e{Expr::Typed{ty,expression}=>{let Expr::Variable(n)=expression.as_ref()else{return None;};(ty.clone(),n.rsplit_once("::")?.1)},Expr::Variable(n)=>{let(owner,member)=n.rsplit_once("::")?;(typ(owner),member)},_=>return None};
  let a=self.actors.get(&ty.name)?;if ty.arguments.len()!=a.type_params.len(){return None;}
  let b=self.dependent_bindings(&a.type_params,&a.type_bounds,&a.where_clause,&ty.arguments)?;
  let h=a.handlers.iter().find(|h|h.name==name)?;
  Some((h.params.iter().map(|p|substitute(&p.ty,&b).ok()).collect::<Option<_>>()?,h.output.as_ref().map(|t|substitute(t,&b)).transpose().ok()?))
 }
 pub(super) fn actor_infer(&self,e:&Expr,locals:&HashMap<String,String>)->Option<String>{
  let Expr::Call{callee,arguments}=e else{return None;};let Expr::Variable(n)=callee.as_ref()else{return None;};
  match n.as_str(){
   "spawn"|"self"=>Some(format!("ActorRef<{}>",type_name(&self.actor_type(arguments.first()?)?).ok()?)),
   "request"|"make_ref"=>Some("Ref".into()),"ref_eq"=>Some("bool".into()),"try_request"=>Some("Result<Ref,String>".into()),
   "receive"=>{let out=self.actor_signature(arguments.get(1)?)?.1?;Some(format!("Result<Option<{}>,String>",type_name(&out).ok()?))},
   "call"=>{let Expr::Call{callee,..}=arguments.get(1)? else{return None;};type_name(&self.actor_signature(callee)?.1?).ok()},
   "select" if arguments.len()==2=>{let first=self.infer(arguments.first()?,locals)?;if first=="Vec<Ref>"{Some("Result<Option<u64>,String>".into())}else{Some(first)}},
   _=>None,
  }
 }
 pub(super) fn nominal_expr(&mut self,e:&Expr,locals:&HashMap<String,String>,expected:Option<&str>)->Result<Option<Expr>>{
  if let Expr::Call{callee,arguments}=e{
   if let Expr::Variable(name)=callee.as_ref(){
    if let Some(value)=self.sequence_pattern_expr(name,arguments,locals,expected)?{return Ok(Some(value));}
    if matches!(name.as_str(), "__cel_codec_to_json" | "__cel_codec_to_term" | "__cel_codec_uct_encode" | "__cel_codec_iolist_size" | "__cel_codec_iolist_to_binary") {
     let [arg] = arguments.as_slice() else { return fail("codec encode expects 1 argument"); };
     let value = self.expr(arg, locals, None)?;
     let ty = self.infer(&value, locals).and_then(|n| concrete(&n).ok())
      .ok_or_else(|| Error("codec encode requires a concrete argument type".into()))?;
     return Ok(Some(Expr::Typed {
      ty,
      expression: Box::new(Expr::Call { callee: callee.clone(), arguments: vec![value] }),
     }));
    }
    if name == "__cel_codec_term_eq" {
     let [lhs, rhs] = arguments.as_slice() else { return fail("term_eq expects 2 arguments"); };
     let lv = self.expr(lhs, locals, None)?;
     let ty_name = self.infer(&lv, locals)
      .ok_or_else(|| Error("term_eq requires a concrete Term argument type".into()))?;
     let ty = concrete(&ty_name).map_err(|e| Error(e.0))?;
     let rv = self.expr(rhs, locals, Some(&ty_name))?;
     return Ok(Some(Expr::Typed {
      ty,
      expression: Box::new(Expr::Call { callee: callee.clone(), arguments: vec![lv, rv] }),
     }));
    }
    if matches!(name.as_str(), "__cel_codec_uct_decode" | "__cel_codec_uct_decode_default") {
     let exp_ty = expected.and_then(|n| concrete(n).ok())
      .and_then(|t| if t.name == "Result" && t.arguments.len() == 2 { Some(t.arguments[0].clone()) } else { None })
      .ok_or_else(|| Error("uct_decode requires an expected Result<Term, String> type".into()))?;
     let lowered_args = if name == "__cel_codec_uct_decode" {
      let [bytes, allowed] = arguments.as_slice() else { return fail("uct_decode expects 2 arguments"); };
      vec![self.expr(bytes, locals, Some("Binary"))?, self.expr(allowed, locals, Some("Vec<atom>"))?]
     } else {
      let [bytes] = arguments.as_slice() else { return fail("uct_decode_default expects 1 argument"); };
      vec![self.expr(bytes, locals, Some("Binary"))?]
     };
     return Ok(Some(Expr::Typed {
      ty: exp_ty,
      expression: Box::new(Expr::Call { callee: callee.clone(), arguments: lowered_args }),
     }));
    }
    if let Some((owner, kind)) = name.strip_suffix("::from_json").map(|o| (o, "__cel_codec_from_json"))
     .or_else(|| name.strip_suffix("::from_term").map(|o| (o, "__cel_codec_from_term")))
    {
     let [arg] = arguments.as_slice() else { return fail("codec decode expects 1 argument"); };
     if self.traits.inherent_target(owner, "to_json")?.is_none() {
      return fail(format!("type `{owner}` does not derive codec; declare `struct/enum {owner} codec`"));
     }
     let expected_arg = if kind == "__cel_codec_from_json" { "String" } else { "Binary" };
     let value = self.expr(arg, locals, Some(expected_arg))?;
     return Ok(Some(Expr::Typed {
      ty: typ(owner),
      expression: Box::new(Expr::Call {
       callee: Box::new(Expr::Variable(kind.into())),
       arguments: vec![value],
      }),
     }));
    }
    if name == "to_string" {
     let [arg] = arguments.as_slice() else { return fail("to_string expects 1 argument"); };
     let value = self.expr(arg, locals, None)?;
     let ty = self.infer(&value, locals).and_then(|n| concrete(&n).ok())
      .ok_or_else(|| Error("to_string requires a concrete argument type".into()))?;
     if ty.arguments.is_empty() && ty.name == "String" {
      return Ok(Some(Expr::Call { callee: Box::new(Expr::Variable("str_clone".into())), arguments: vec![value] }));
     }
     if ty.arguments.is_empty() && matches!(ty.name.as_str(), "i8"|"i16"|"i32"|"i64"|"i128"|"u8"|"u16"|"u32"|"u64"|"u128"|"f32"|"f64"|"bool"|"char"|"atom") {
      let pat = if matches!(ty.name.as_str(), "char"|"atom") { "~s" } else { "~p" };
      let arr_ty = Type { name: "Array".into(), arguments: vec![ty, typ("1")] };
      return Ok(Some(Expr::Typed {
       ty: arr_ty,
       expression: Box::new(Expr::Call {
        callee: Box::new(Expr::Variable("__cel_format_values".into())),
        arguments: vec![Expr::String(pat.into()), Expr::Array(vec![value])],
       }),
      }));
     }
     return fail(format!("to_string does not support `{}`; use io_lib:format(\"~p\", [value]) instead", ty.name));
    }
    if name == "__cel_format_values" {
     let [pattern, values] = arguments.as_slice() else { return fail("format expects a template and arguments"); };
     let values = self.expr(values, locals, None)?;
     let ty = self.infer(&values, locals).and_then(|name| concrete(&name).ok())
      .ok_or_else(|| Error("format requires a concrete argument type".into()))?;
     return Ok(Some(Expr::Typed { ty, expression: Box::new(Expr::Call { callee: callee.clone(),
      arguments: vec![self.expr(pattern, locals, Some("String"))?, values] }) }));
    }
    if name==list_patterns::MATCH_EQUAL{
     let [left,right]=arguments.as_slice() else{return fail("pattern equality requires two operands");};
     let left=self.expr(left,locals,None)?;
     let right=self.expr(right,locals,None)?;
     let ty=self.infer(&left,locals).and_then(|name|concrete(&name).ok())
      .ok_or_else(||Error("cannot infer the type of a repeated pattern binding".into()))?;
     let right_ty=self.infer(&right,locals).and_then(|name|concrete(&name).ok());
     if right_ty.as_ref()!=Some(&ty){return fail("repeated pattern bindings must have the same type");}
     return Ok(Some(Expr::Typed{ty,expression:Box::new(Expr::Call{callee:callee.clone(),arguments:vec![left,right]})}));
    }
    if name==celc_parser::FIELD_INDEX_MARKER{
     let [Expr::Record{name:struct_name,fields}]=arguments.as_slice() else{
      return fail("field index requires #StructType.field");
     };
     let [(field_name,_)]=fields.as_slice() else{
      return fail("field index requires a single field name");
     };
     let ty=Type{name:struct_name.clone(),arguments:Vec::new()};
     let declared=self.struct_fields(&ty).ok_or_else(||Error(format!("unknown struct type {struct_name} in #{struct_name}.{field_name}")))?;
     let idx=declared.iter().position(|p|p.name==*field_name)
      .ok_or_else(||Error(format!("unknown field {field_name} in #{struct_name}.{field_name}")))?;
     return Ok(Some(Expr::UnsignedInteger(idx as u64)));
    }
    if name==list_patterns::MATCH_SHAPE{
     let [value,shape]=arguments.as_slice() else{return fail("pattern shape requires a subject and a shape");};
     let value=self.expr(value,locals,None)?;
     let ty=self.infer(&value,locals).and_then(|name|concrete(&name).ok())
      .ok_or_else(||Error("cannot infer the type of the pattern subject".into()))?;
     match shape{
      Expr::String(name) if matches!(name.as_str(),"Map"|"Binary")&&ty.name==*name=>{},
      Expr::Record{name,fields} if name==celc_parser::TUPLE_TYPE&&ty.name==*name&&ty.arguments.len()==fields.len()=>{},
      Expr::Record{name,fields} if name==&ty.name&&name!=celc_parser::TUPLE_TYPE=>{
       let declared=self.struct_fields(&ty).ok_or_else(||Error("record pattern requires a struct subject".into()))?;
       if let Some((field,_))=fields.iter().find(|(name,_)|!declared.iter().any(|p|p.name==*name)){
        return fail(format!("unknown field {field} in struct pattern"));
       }
      },
      _=>return fail("pattern shape does not match the subject type"),
     }
     return Ok(Some(value));
    }
   }
  }
  if let Expr::Call{callee,arguments}=e{if let Expr::Variable(name)=callee.as_ref(){if heap::operation(name){
   let[arg]=arguments.as_slice()else{return fail("heap/own new/unbox require one value");};
   let unpack=name=="heap_unbox"||name=="own_unbox";
   let kind=if heap::owned_operation(name){"Owned"}else{"Heap"};
   let wanted=expected.and_then(|s|concrete(s).ok()).filter(|t|t.name=="Result").and_then(|t|t.arguments.first().cloned());
   let payload_hint=if unpack{None}else{wanted.filter(|t|t.name.as_str()==kind).and_then(|t|t.arguments.first().cloned())};
   let arg=self.expr(arg,locals,payload_hint.as_ref().map(type_name).transpose()?.as_deref())?;
   let arg_type=payload_hint.or_else(||self.infer(&arg,locals).and_then(|t|concrete(&t).ok())).ok_or_else(||Error("Heap/Owned operation needs a concrete payload type".into()))?;
   let(carrier_type,payload)=if unpack{if arg_type.name.as_str()!=kind||arg_type.arguments.len()!=1{return fail("unbox expects a Heap<T> or Owned<T>");}(arg_type.clone(),arg_type.arguments[0].clone())}else{(Type{name:kind.into(),arguments:vec![arg_type.clone()]},arg_type.clone())};
   let result=Type{name:"Result".into(),arguments:vec![if unpack{payload.clone()}else{carrier_type.clone()},typ("String")]};let target=heap::helper(&carrier_type,unpack)?;
   self.signatures.insert(target.clone(),(vec![if unpack{carrier_type}else{payload}],Some(result)));
   return Ok(Some(Expr::Call{callee:Box::new(Expr::Variable(target)),arguments:vec![arg]}));
  }}}
  if let Expr::Call{callee,arguments}=e{if let Expr::Variable(name)=callee.as_ref(){if let Some((declaring,method))=self.traits.method(name)?{
   if method.params.len()!=arguments.len(){return fail("trait method argument count mismatch");}
   let mut vars=HashSet::from(["Self".into()]); for tp in &method.type_params{vars.insert(tp.clone());} let mut b=HashMap::new();
   if let(Some(out),Some(want))=(&method.output,expected){bind_formal(out,want,&vars,&mut b)?;}
   for(p,a)in method.params.iter().zip(arguments){let hint=resolved_hint(&p.ty,&vars,&b);if let Some(actual)=self.infer_argument(a,locals,hint.as_deref()){bind_formal(&p.ty,&actual,&vars,&mut b)?;}}
   self.traits.extend_bindings(&["Self".into()],&[Some(declaring)],&mut b)?;
   let self_type=concrete(b.get("Self").ok_or_else(||Error("trait method needs a concrete Self context".into()))?)?;
   let target=self.traits.target(name,&self_type)?;
   return Ok(Some(self.expr(&Expr::Call{callee:Box::new(Expr::Variable(target)),arguments:arguments.clone()},locals,expected)?));
  }}}
  if let Expr::Typed{ty,expression}=e{
   if self.templates.contains_key(&ty.name){return Ok(None);}
   self.validate_concrete(ty)?;
   if self.actors.contains_key(&ty.name){return Ok(Some(e.clone()));}
   return Ok(Some(self.expr(expression,locals,Some(&type_name(ty)?))?));
  }
  if let Expr::Call{callee,arguments}=e{if let Expr::Typed{ty,expression}=callee.as_ref(){
   if self.templates.contains_key(&ty.name){return Ok(None);}
   if self.actors.contains_key(&ty.name){let signature=self.actor_signature(callee).ok_or_else(||Error("unknown generic Actor handler".into()))?;
    if arguments.len()!=signature.0.len(){return fail("generic Actor message argument count mismatch");}
    return Ok(Some(Expr::Call{callee:callee.clone(),arguments:arguments.iter().zip(&signature.0).map(|(e,t)|self.expr(e,locals,Some(&type_name(t)?))).collect::<Result<_>>()?}));
   }
   return Ok(Some(self.expr(&Expr::Call{callee:expression.clone(),arguments:arguments.clone()},locals,Some(&type_name(ty)?))?));
  }}
  if let Expr::Record{name,fields}=e{if nominal::parameters(name,&self.types).is_some_and(|p|!p.is_empty()){
   let ty=self.record_type(name,fields,locals,expected).ok_or_else(||Error(format!("cannot infer generic record {name}; provide a concrete type")))?;self.validate_concrete(&ty)?;
   let declared=self.struct_fields(&ty).ok_or_else(||Error("generic record fields could not be instantiated".into()))?;
   let fields=fields.iter().map(|(n,v)|{let p=declared.iter().find(|p|p.name==*n).ok_or_else(||Error(format!("unknown generic record field {n}")))?;Ok((n.clone(),self.expr(v,locals,Some(&type_name(&p.ty)?))?))}).collect::<Result<_>>()?;
   return Ok(Some(Expr::Typed{ty,expression:Box::new(Expr::Record{name:name.clone(),fields})}));
  }}
  let (name,args)=match e{Expr::Variable(n)=>(n.as_str(),None),Expr::Call{callee,arguments}=>match callee.as_ref(){Expr::Variable(n)=>(n.as_str(),Some(arguments.as_slice())),_=>return Ok(None)},_=>return Ok(None)};
  if let Some((owner,variant))=name.rsplit_once("::"){if nominal::parameters(owner,&self.types).is_some_and(|p|!p.is_empty()){
   let ty=self.enum_type(name,args.unwrap_or(&[]),locals,expected).ok_or_else(||Error(format!("cannot infer generic enum {owner}; provide a concrete type")))?;self.validate_concrete(&ty)?;
   let payload=self.enum_payload(&ty,variant).ok_or_else(||Error("unknown generic enum variant".into()))?;
   let expression=if let Some(args)=args{
    if args.len()!=usize::from(payload.is_some()){return fail("generic enum constructor arity mismatch");}
    Expr::Call{callee:Box::new(Expr::Variable(name.into())),arguments:args.iter().map(|e|self.expr(e,locals,payload.as_ref().map(type_name).transpose()?.as_deref())).collect::<Result<_>>()?}
   }else{if payload.is_some(){return fail("enum payload is required");}e.clone()};
   return Ok(Some(Expr::Typed{ty,expression:Box::new(expression)}));
  }}Ok(None)
 }
}
