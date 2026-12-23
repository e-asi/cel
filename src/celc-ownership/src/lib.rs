//! Conservative v0.1 ownership checks for source AST.
//! A fully sound borrow checker requires typed MIR region/liveness analysis;
//! this pass MUST NOT be advertised as a Rust-equivalent ownership proof.
use std::collections::{HashMap,HashSet};
use std::sync::Arc;
use celc_parser::{Actor,Expr,Function,Item,MatchArm,Parameter,Program,Statement,Type,ComprehensionOutput,Qualifier};
use celc_hir::aggregates::AggregateTypes;
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Diagnostic{pub code:&'static str,pub message:String}
#[derive(Debug,Clone,PartialEq,Eq)]
enum Kind{Copy,Owned,Borrow,Vector(Box<Kind>),Map(Box<Kind>,Box<Kind>),Bytes,Nominal(String),Tuple(Vec<Kind>),Option(Box<Kind>),Result(Box<Kind>,Box<Kind>)}
impl Kind{
 fn is_owned(&self)->bool{!matches!(self,Self::Copy|Self::Borrow)}
 fn payload(&self,name:&str,types:&AggregateTypes)->Self{
  match (self,name){
   (Self::Copy,_)=>Self::Copy,
   (Self::Option(value),"Some")|(Self::Result(value,_),"Ok")|
   (Self::Result(_,value),"Err")=>value.as_ref().clone(),
   (Self::Nominal(nominal),qualified)=>types.variant_payload(nominal,qualified)
    .flatten().map(|ty|Scanner::ty(ty,types)).unwrap_or(Self::Owned),
   _=>Self::Owned,
  }
 }
 fn tuple(elements:Vec<Self>)->Self{
  if elements.iter().all(|element|*element==Self::Copy){Self::Copy}else{Self::Tuple(elements)}
 }
}
#[derive(Clone,PartialEq,Eq)]
struct Binding{
 kind:Kind,moved:bool,
 /// Moved field paths (e.g. "left", "inner.text") for partial moves on structs/tuples.
 moved_fields:HashSet<String>,
 /// Conservative roots of live local borrows. A branch may borrow
 /// different values, so their union is retained until scope exit.
 borrowed_from:Vec<String>,
}
fn field_path(expr:&Expr)->Option<(&str,String)>{
 match expr{
  Expr::Group(inner)|Expr::Typed{expression:inner,..}=>field_path(inner),
  Expr::Field{base,name}=>{
   let mut inner=base.as_ref();
   while let Expr::Group(next)|Expr::Typed{expression:next,..}=inner{inner=next;}
   match inner{
    Expr::Variable(root)=>Some((root.as_str(),name.clone())),
    Expr::Field{..}=>{
     let (root,prefix)=field_path(inner)?;
     Some((root,format!("{prefix}.{name}")))
    }
    _=>None,
   }
  }
  _=>None,
 }
}
fn conflicts_field(moved:&HashSet<String>,path:&str)->bool{
 moved.iter().any(|existing|{
  existing==path
   || (path.len()>existing.len()&&path.starts_with(existing.as_str())&&path.as_bytes()[existing.len()]==b'.')
   || (existing.len()>path.len()&&existing.starts_with(path)&&existing.as_bytes()[path.len()]==b'.')
 })
}
struct LoopExits{
 visible:HashSet<String>,
 breaks:Vec<HashMap<String,Binding>>,
 continues:Vec<HashMap<String,Binding>>,
}
struct Scanner{
 bindings:HashMap<String,Binding>,
 errors:Vec<Diagnostic>,
 loops:Vec<LoopExits>,
 /// Functions are already specialized by the CLI; only declarations
 /// from this program may supply a Copy result classification.
 returns:Arc<HashMap<String,Kind>>,
 readonly_params:Arc<HashMap<String,Vec<bool>>>,
 types:Arc<AggregateTypes>,
 reserved_mutations:HashSet<String>,
 /// Shared recursive/fixed-point budget. A per-loop cap alone would
 /// permit exponential scans of maliciously nested while loops.
 fuel:usize,
}
fn comprehension_any(output:&ComprehensionOutput,qualifiers:&[Qualifier],mut test:impl FnMut(&Expr)->bool)->bool{
 let head=match output{
  ComprehensionOutput::List(value)=>test(value),
  ComprehensionOutput::Map{key,value}=>test(key)||test(value),
  ComprehensionOutput::Binary(values)=>values.iter().any(&mut test),
 };
 head||qualifiers.iter().any(|qualifier|match qualifier{
  Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}=>test(iterable),
  Qualifier::Filter(condition)=>test(condition),
 })
}
impl Scanner{
 fn new()->Self{Self{
  bindings:HashMap::new(),errors:Vec::new(),loops:Vec::new(),
  returns:Arc::new(HashMap::new()),readonly_params:Arc::new(HashMap::new()),types:Arc::new(AggregateTypes::default()),
  reserved_mutations:HashSet::new(),fuel:100_000
 }}
 fn with_returns(returns:&Arc<HashMap<String,Kind>>,readonly_params:&Arc<HashMap<String,Vec<bool>>>,types:&Arc<AggregateTypes>)->Self{
  let mut scanner=Self::new();
  scanner.returns=Arc::clone(returns);
  scanner.readonly_params=Arc::clone(readonly_params);
  scanner.types=Arc::clone(types);
  scanner
 }
 fn diagnose(&mut self,code:&'static str,message:impl Into<String>){
  let message=message.into();
  // Loop fixed-point analysis revisits the same source locations.
  // Without spans, repeated identical diagnostics add no information.
  if !self.errors.iter().any(|error|error.code==code&&error.message==message){
   self.errors.push(Diagnostic{code,message});
  }
 }
 fn ty(ty:&Type,types:&AggregateTypes)->Kind{
  match ty.name.as_str(){
   "bool"|"atom"|"char"|"i128"|"u128"|"i8"|"i16"|"i32"|"i64"|"u8"|"u16"|"u32"|"u64"|
   "f32"|"f64" if ty.arguments.is_empty()=>Kind::Copy,
   // Tagged sum values may be copied only when ALL possible
   // payloads are Copy. In particular, Result<i64,String> is Owned
   // because a failing branch can carry an owned String.
   "Option" if ty.arguments.len()==1=>{
    let inner=Self::ty(&ty.arguments[0],types);
    if inner==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(inner))}
   }
   "Result" if ty.arguments.len()==2=>{
    let ok=Self::ty(&ty.arguments[0],types);let error=Self::ty(&ty.arguments[1],types);
    if ok==Kind::Copy&&error==Kind::Copy{Kind::Copy}else{Kind::Result(Box::new(ok),Box::new(error))}
   }
   "Vec" if ty.arguments.len()==1&&types.value_layout(&ty.arguments[0])
    .is_some_and(|layout|layout.size>0)=>
     Kind::Vector(Box::new(Self::ty(&ty.arguments[0],types))),
   "Map" if ty.arguments.len()==2&&types.value_layout(ty).is_some()=>
    Kind::Map(Box::new(Self::ty(&ty.arguments[0],types)),Box::new(Self::ty(&ty.arguments[1],types))),
   "Binary" if ty.arguments.is_empty()=>Kind::Bytes,
   celc_parser::TUPLE_TYPE=>Kind::tuple(ty.arguments.iter().map(|arg|Self::ty(arg,types)).collect()),
   "Array" if types.is_copy_type(ty)=>Kind::Copy,
   "Slice" if ty.arguments.len()==1&&types.value_layout(&ty.arguments[0]).is_some_and(|layout|layout.size>0)=>{
    let inner=Self::ty(&ty.arguments[0],types);
    if inner==Kind::Copy{Kind::Copy}else{Kind::Vector(Box::new(inner))}
   }
   name if ty.arguments.is_empty()&&types.is_copy_nominal(name)=>Kind::Copy,
   name if ty.arguments.is_empty()&&types.is_valid_nominal(name)=>Kind::Nominal(name.to_owned()),
   name if name.starts_with('&')=>Kind::Borrow,
   _=>Kind::Owned,
  }
 }
 fn parameters(&mut self,params:&[Parameter]){
  for parameter in params{
   self.bindings.insert(parameter.name.clone(),
    Binding{kind:Self::ty(&parameter.ty,&self.types),moved:false,moved_fields:HashSet::new(),
    borrowed_from:Vec::new()});
  }
 }
 /// Resolve local borrow provenance, including alias bindings and
 /// grouped field borrows. We track the enclosing owned root instead
 /// of pretending field-level aliasing is already fully understood.
 fn borrow_roots(&self,expr:&Expr)->Vec<String>{
  match expr{
   Expr::Unary{operator,operand} if operator=="&"=>{
    fn root(expr:&Expr)->Option<&str>{
     match expr{
      Expr::Variable(name)=>Some(name),
      Expr::Group(inner)|Expr::Field{base:inner,..}|Expr::Index{base:inner,..}=>root(inner),
      _=>None,
     }
    }
    if let Some(name)=root(operand){
     if let Some(binding)=self.bindings.get(name){
      if binding.kind==Kind::Borrow{
       return binding.borrowed_from.clone();
      }
     }
     return vec![name.to_owned()];
    }
    self.borrow_roots(operand)
   }
   Expr::Variable(name)=>self.bindings.get(name)
    .map(|binding|binding.borrowed_from.clone()).unwrap_or_default(),
   Expr::Group(inner)|Expr::Typed{expression:inner,..}=>self.borrow_roots(inner),
   Expr::Case{arms,..}=>{
    let mut roots=Vec::new();
    for arm in arms{
     if let Some(Statement::Expr(value))=arm.body.last(){
      let mut local_aliases:HashMap<&str,Vec<String>>=HashMap::new();
      for stmt in &arm.body[..arm.body.len()-1]{
       if let Statement::Let{name,value:init,..}=stmt{
        let mut init_roots=self.borrow_roots(init);
        if init_roots.is_empty(){
         if let Expr::Variable(src)=init{
          if let Some(aliased)=local_aliases.get(src.as_str()){
           init_roots=aliased.clone();
          }
         }
        }
        if !init_roots.is_empty(){
         local_aliases.insert(name.as_str(),init_roots);
        }
       }
      }
      let arm_roots=match value{
       Expr::Variable(name) if local_aliases.contains_key(name.as_str())=>local_aliases[name.as_str()].clone(),
       _=>self.borrow_roots(value),
      };
      for root in arm_roots{
       if !roots.contains(&root){roots.push(root);}
      }
     }
    }
    roots
   }
   _=>Vec::new(),
  }
 }
 fn warn_escaping_roots(&mut self,
  state:&HashMap<String,Binding>,visible:&HashSet<String>
 ){
  // Only bindings that survive the scope boundary can carry dangling
  // aliases into the successor. Origins of references that stay
  // strictly local are irrelevant after their scope ends.
  for (name,binding) in state{
   if !visible.contains(name)||!Self::has_borrow(&binding.kind)||binding.moved{
    continue;
   }
   for root in &binding.borrowed_from{
    if !visible.contains(root){
     self.diagnose("EscapingLocalBorrow",format!(
      "reference {name} borrows local {root} beyond its lexical scope"
     ));
    }
   }
  }
 }
 /// Only named lexical roots have a lifetime that this AST pass
 /// can conservatively bound. References to expression temporaries,
 /// arbitrary call results and nested allocations are prohibited
 /// until typed MIR materializes an owned temporary + region.
 fn borrowed_root(expr:&Expr)->Option<&str>{
  match expr{
   Expr::Variable(name)=>Some(name.as_str()),
   Expr::Group(inner)|Expr::Field{base:inner,..}|Expr::Index{base:inner,..}=>Self::borrowed_root(inner),
   _=>None,
  }
 }
 fn assigned_local(expr:&Expr)->Option<&str>{
  match expr{Expr::Variable(name)=>Some(name),Expr::Group(inner)=>Self::assigned_local(inner),_=>None}
 }
 fn nominal_kind(&self,name:&str)->Kind{
  if self.types.is_copy_nominal(name){Kind::Copy}
  else if self.types.is_valid_nominal(name){Kind::Nominal(name.to_owned())}
  else{Kind::Owned}
 }
 fn field_kind(&self,base:&Kind,name:&str)->Kind{
  match base{
   Kind::Copy=>Kind::Copy,
   Kind::Nominal(nominal)=>self.types.field_type(nominal,name)
    .map(|ty|Self::ty(ty,&self.types)).unwrap_or(Kind::Owned),
   Kind::Tuple(elements)=>elements.iter().enumerate().find_map(|(index,kind)|
    (name==celc_parser::tuple_field(elements.len(),index)).then(||kind.clone())).unwrap_or(Kind::Owned),
   _=>Kind::Owned,
  }
 }
 fn inferred_kind(&self,expr:&Expr,locals:&HashMap<String,Kind>)->Kind{
  match expr{
   Expr::Case{scrutinee,arms}=>{
    let source=self.inferred_kind(scrutinee,locals);
    arms.iter().find_map(|arm|{
     let (Statement::Expr(value),prefix)=arm.body.split_last()? else{return None;};
     let mut locals=locals.clone();
     if let celc_parser::Pattern::Variant{name,binding:Some(binding)}=&arm.pattern{
      locals.insert(binding.clone(),source.payload(name,&self.types));
     }
     for statement in prefix{
      if let Statement::Let{name,ty,value}=statement{
       let kind=ty.as_ref().map(|ty|Self::ty(ty,&self.types)).unwrap_or_else(||self.inferred_kind(value,&locals));
       locals.insert(name.clone(),kind);
      }
     }
     Some(self.inferred_kind(value,&locals))
    }).unwrap_or(Kind::Owned)
   }
   Expr::Typed{expression,..}=>self.inferred_kind(expression,locals),
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Char(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::Atom(_)=>Kind::Copy,
   Expr::String(_)=>Kind::Owned,Expr::BinaryLiteral(_)=>Kind::Bytes,
   Expr::Variable(name)=>locals.get(name).cloned().unwrap_or_else(||
    self.types.constructor(name).map(|variant|self.nominal_kind(variant.enum_name)).unwrap_or(Kind::Owned)),
   Expr::Group(inner)=>self.inferred_kind(inner,locals),
   Expr::Record{name,fields} if name==celc_parser::TUPLE_TYPE=>
    Kind::tuple(fields.iter().map(|(_,value)|self.inferred_kind(value,locals)).collect()),
   Expr::Record{name,..}=>self.nominal_kind(name),
   Expr::Field{base,name}=>self.field_kind(&self.inferred_kind(base,locals),name),
   Expr::Index{base,..}=>match self.inferred_kind(base,locals){
    Kind::Copy|Kind::Bytes=>Kind::Copy,Kind::Vector(element)=>*element,_=>Kind::Owned,
   },
   Expr::Slice{base,..}=>match self.inferred_kind(base,locals){
    Kind::Copy=>Kind::Copy,Kind::Vector(element)=>Kind::Vector(element),Kind::Bytes=>Kind::Bytes,_=>Kind::Owned,
   },
   Expr::Array(values)=>if values.iter().all(|value|self.inferred_kind(value,locals)==Kind::Copy){Kind::Copy}else{Kind::Owned},
   Expr::MapLiteral(entries)=>entries.first().map(|(key,value)|Kind::Map(
    Box::new(self.inferred_kind(key,locals)),Box::new(self.inferred_kind(value,locals))
   )).unwrap_or(Kind::Map(Box::new(Kind::Owned),Box::new(Kind::Owned))),
   Expr::Comprehension{output,qualifiers}=>self.comprehension_kind(output,qualifiers,locals),
   Expr::Unary{operator,operand}=>match operator.as_str(){
    op if celc_parser::list_patterns::pack_word_endian(op).is_some()=>Kind::Bytes,
    "await"=>self.inferred_kind(operand,locals),
    "&"=>Kind::Borrow,
    "try"=>match self.inferred_kind(operand,locals){
     Kind::Copy=>Kind::Copy,Kind::Option(value)|Kind::Result(value,_)=>*value,_=>Kind::Owned,
    },_=>Kind::Copy,
   },
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){return self.inferred_kind(left,locals);}
    if matches!(operator.as_str(),"=="|"!="|"<"|">"|"<="|">="|"&&"|"||")||
     self.inferred_kind(left,locals)==Kind::Copy&&self.inferred_kind(right,locals)==Kind::Copy{Kind::Copy}else{Kind::Owned}
   }
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=callee.as_ref() else{return Kind::Owned;};
    if let Some((_,result))=celc_parser::value_builtins::signature(name){return Self::ty(&result,&self.types);}
    if let Some(variant)=self.types.constructor(name){return self.nominal_kind(variant.enum_name);}
    let first=||arguments.first().map(|value|self.inferred_kind(value,locals)).unwrap_or(Kind::Owned);
    match name.as_str(){
     "clone"=>first(),"str_concat"|"str_slice"|"str_clone"|"str_remove_range"=>Kind::Owned,
     "vec_new"|"vec_with_capacity"=>Kind::Vector(Box::new(Kind::Owned)),
     "vec_from"=>{
      let element=match first(){
       Kind::Vector(element)=>*element,
       Kind::Copy|Kind::Bytes=>Kind::Copy,
       _=>Kind::Owned,
      };
      Kind::Vector(Box::new(element))
     },"vec_clone"=>first(),
     "vec_pop"|"vec_remove"=>{
      let element=match first(){Kind::Vector(element)=>*element,_=>Kind::Owned};
      if name=="vec_remove"{element}else if element==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(element))}
     }
     "map_new"=>Kind::Map(Box::new(Kind::Owned),Box::new(Kind::Owned)),
     "map_get"|"map_remove"=>{
      let value=match first(){Kind::Map(_,value)=>*value,_=>Kind::Owned};
      if value==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(value))}
     }
     "binary_new"|"binary_concat"|"binary_slice"=>Kind::Bytes,
     celc_parser::list_patterns::MATCH_INDEXED_TAIL=>first(),
     celc_parser::list_patterns::MATCH_INDEXED_ITEM=>match first(){
      Kind::Vector(element)=>*element,Kind::Bytes|Kind::Copy=>Kind::Copy,_=>Kind::Owned,
     },
     "Some"=>{let value=first();if value==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(value))}},
     "Ok"=>Kind::Result(Box::new(first()),Box::new(Kind::Owned)),
     "Err"=>Kind::Result(Box::new(Kind::Owned),Box::new(first())),
     "print"|"print_i64"|"print_u64"|"print_bool"|"assert"|"len"|"str_len"|"str_eq"|
     "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
     "vec_capacity"|"vec_is_empty"|"map_has"|"map_is_empty"|"map_put"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear"|
     "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|
     "str_push"|"str_insert"|"str_replace_range"|"str_truncate"|"str_clear"=>Kind::Copy,
     _=>self.returns.get(name).cloned().unwrap_or(Kind::Owned),
    }
   }
  }
 }
 fn qualifier_bindings(&self,qualifier:&Qualifier,source:Kind)->Vec<(String,Kind)>{
  match qualifier{
   Qualifier::Generate{name,..}=>vec![(name.clone(),match source{Kind::Copy=>Kind::Copy,Kind::Vector(element)=>*element,_=>Kind::Owned})],
   Qualifier::MapGenerate{key,value,..}=>{
    let (key_kind,value_kind)=match source{Kind::Map(key,value)=>(*key,*value),_=>(Kind::Owned,Kind::Owned)};
    vec![(key.clone(),key_kind),(value.clone(),value_kind)]
   }
   Qualifier::BinaryGenerate{name,..}=>vec![(name.clone(),Kind::Copy)],Qualifier::Filter(_)=>Vec::new(),
  }
 }
 fn comprehension_kind(&self,output:&ComprehensionOutput,qualifiers:&[Qualifier],locals:&HashMap<String,Kind>)->Kind{
  let mut locals=locals.clone();
  for qualifier in qualifiers{
   let source=match qualifier{
    Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}=>self.inferred_kind(iterable,&locals),
    Qualifier::Filter(_)=>continue,
   };
   for (name,kind) in self.qualifier_bindings(qualifier,source){
    if name!="_"&&!locals.contains_key(&name){locals.insert(name,kind);}
   }
  }
  match output{
   ComprehensionOutput::List(value)=>Kind::Vector(Box::new(self.inferred_kind(value,&locals))),
   ComprehensionOutput::Map{key,value}=>Kind::Map(Box::new(self.inferred_kind(key,&locals)),Box::new(self.inferred_kind(value,&locals))),
   ComprehensionOutput::Binary(_)=>Kind::Bytes,
  }
 }
 fn scan_comprehension(&mut self,output:&ComprehensionOutput,qualifiers:&[Qualifier],index:usize){
  if self.fuel==0{self.diagnose("OwnershipAnalysisLimit","comprehension ownership traversal exceeded its safety budget");return;}
  self.fuel-=1;
  let Some(qualifier)=qualifiers.get(index) else{
   match output{
    ComprehensionOutput::List(value)=>{self.expr(value,true);}
    ComprehensionOutput::Map{key,value}=>{self.expr(key,false);self.expr(value,true);}
    ComprehensionOutput::Binary(values)=>for value in values{self.expr(value,true);},
   }
   return;
  };
  if let Qualifier::Filter(condition)=qualifier{
   self.expr(condition,false);
   fn boolean(expr:&Expr)->Option<bool>{match expr{Expr::Boolean(value)=>Some(*value),Expr::Group(inner)=>boolean(inner),_=>None}}
   match boolean(condition){
    Some(false)=>{},Some(true)=>self.scan_comprehension(output,qualifiers,index+1),
    None=>{let skipped=self.bindings.clone();self.scan_comprehension(output,qualifiers,index+1);self.merge(skipped);}
   }
   return;
  }
  let iterable=match qualifier{
   Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}|Qualifier::BinaryGenerate{iterable,..}=>iterable,
   Qualifier::Filter(_)=>unreachable!(),
  };
  // This source is evaluated once for each enclosing combination. Its
  // snapshot owns the iteration lifetime without borrowing the source.
  let source=self.expr(iterable,false);
  let initial=self.bindings.clone();let visible=initial.keys().cloned().collect::<HashSet<_>>();
  let mut fresh=Vec::new();let mut names=visible.clone();
  for (name,kind) in self.qualifier_bindings(qualifier,source){
   if name=="_"{continue;}
   if !names.insert(name.clone()){self.diagnose("DuplicateBinding",format!("comprehension binding shadows existing local {name}"));}
   else{fresh.push((name,kind));}
  }
  let mut header=initial.clone();let mut exit=initial.clone();
  let max_passes=initial.len().saturating_mul(initial.len().saturating_add(3)).saturating_add(4).min(256);
  let mut converged=false;
  for _ in 0..max_passes{
   self.bindings=header.clone();Self::union(&mut exit,&header);
   for (name,kind) in &fresh{self.bindings.insert(name.clone(),Binding{kind:kind.clone(),moved:false,moved_fields:HashSet::new(),borrowed_from:Vec::new()});}
   self.scan_comprehension(output,qualifiers,index+1);
   let after=self.bindings.clone();self.warn_escaping_roots(&after,&visible);
   let mut next=initial.clone();Self::union(&mut next,&after);
   if next==header{converged=true;break;}header=next;
  }
  if !converged{self.diagnose("OwnershipLoopAnalysisLimit","comprehension move/borrow analysis did not converge within its safety budget");}
  self.bindings=exit;
 }
 fn finish_projection(&mut self,place:&Expr,kind:&Kind,consume:bool){
  if let Some(root)=Self::borrowed_root(place){
   // A field/index evaluation may itself move the root. Copy reads
   // still require a live root; Owned extraction moves the whole root.
   self.expr(&Expr::Variable(root.to_owned()),consume&&kind.is_owned());
  }
 }
 fn live_borrow_of(&self,name:&str)->bool{
  self.bindings.iter().any(|(owner,binding)|
   owner!=name&&binding.kind==Kind::Borrow&&!binding.moved&&
   binding.borrowed_from.iter().any(|root|root==name)
  )
 }
 /// Detect a temporary or pre-existing borrow passed into a suspended
 /// await call. Earlier checks only noticed already-bound &locals and
 /// missed newly created await send(&local) arguments.
 fn has_borrow(kind:&Kind)->bool{
  match kind{
   Kind::Borrow=>true,
   Kind::Tuple(items)=>items.iter().any(Self::has_borrow),
   Kind::Option(inner)=>Self::has_borrow(inner),
   Kind::Result(ok,err)=>Self::has_borrow(ok)||Self::has_borrow(err),
   _=>false,
  }
 }
 fn contains_borrow(&self,expr:&Expr)->bool{
  match expr{
   Expr::Case{scrutinee,arms}=>self.contains_borrow(scrutinee)||arms.iter().any(|arm|
    celc_parser::block_has_expression(&arm.body,&|expr|self.contains_borrow(expr))),
   Expr::Typed{expression,..}=>self.contains_borrow(expression),
   Expr::Variable(name)=>self.bindings.get(name)
    .is_some_and(|binding|binding.kind==Kind::Borrow&&!binding.moved),
   Expr::Unary{operator,operand}=>operator=="&"||self.contains_borrow(operand),
   Expr::Group(inner)|Expr::Field{base:inner,..}=>self.contains_borrow(inner),
   Expr::Binary{left,right,..}=>self.contains_borrow(left)||self.contains_borrow(right),
   Expr::Call{callee,arguments}=>self.contains_borrow(callee)||
    arguments.iter().any(|arg|self.contains_borrow(arg)),
   Expr::Record{fields,..}=>fields.iter().any(|(_,value)|self.contains_borrow(value)),
   Expr::Array(values)=>values.iter().any(|value|self.contains_borrow(value)),
   Expr::MapLiteral(entries)=>entries.iter().any(|(key,value)|self.contains_borrow(key)||self.contains_borrow(value)),
   Expr::BinaryLiteral(values)=>values.iter().any(|value|self.contains_borrow(value)),
   Expr::Comprehension{output,qualifiers}=>comprehension_any(output,qualifiers,|value|self.contains_borrow(value)),
   Expr::Index{base,index}=>self.contains_borrow(base)||self.contains_borrow(index),
   Expr::Slice{base,start,end}=>self.contains_borrow(base)||
    start.as_deref().is_some_and(|value|self.contains_borrow(value))||
    end.as_deref().is_some_and(|value|self.contains_borrow(value)),
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Char(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)=>false,
  }
 }
 /// Actor state is a versioned transactional resource, not an ordinary
 /// serializable parameter to an arbitrary external async operation.
 fn contains_actor_state(expr:&Expr)->bool{
  match expr{
   Expr::Case{scrutinee,arms}=>Self::contains_actor_state(scrutinee)||arms.iter().any(|arm|
    celc_parser::block_has_expression(&arm.body,&Self::contains_actor_state)),
   Expr::Typed{expression,..}=>Self::contains_actor_state(expression),
   Expr::Variable(name)=>name=="state",
   Expr::Unary{operand,..}|Expr::Group(operand)|
   Expr::Field{base:operand,..}=>Self::contains_actor_state(operand),
   Expr::Binary{left,right,..}=>Self::contains_actor_state(left)||
    Self::contains_actor_state(right),
   Expr::Call{callee,arguments}=>Self::contains_actor_state(callee)||
    arguments.iter().any(Self::contains_actor_state),
   Expr::Record{fields,..}=>fields.iter().any(|(_,value)|Self::contains_actor_state(value)),
   Expr::Array(values)=>values.iter().any(Self::contains_actor_state),
   Expr::MapLiteral(entries)=>entries.iter().any(|(key,value)|Self::contains_actor_state(key)||Self::contains_actor_state(value)),
   Expr::BinaryLiteral(values)=>values.iter().any(Self::contains_actor_state),
   Expr::Comprehension{output,qualifiers}=>comprehension_any(output,qualifiers,Self::contains_actor_state),
   Expr::Index{base,index}=>Self::contains_actor_state(base)||Self::contains_actor_state(index),
   Expr::Slice{base,start,end}=>Self::contains_actor_state(base)||
    start.as_deref().is_some_and(Self::contains_actor_state)||
    end.as_deref().is_some_and(Self::contains_actor_state),
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Char(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)=>false,
  }
 }
 fn begin_vector_mutation(&mut self,name:&str)->bool{
  if self.live_borrow_of(name){self.diagnose("AssignWhileBorrowed",
   format!("cannot mutate {name} while a local reference borrows it"));}
  let fresh=self.reserved_mutations.insert(name.to_owned());
  if !fresh{self.diagnose("ConflictingVectorMutation",
   format!("nested mutation of {name} must be split into separate statements"));}
  fresh
 }
 fn vector_mutation(&mut self,name:&str,arguments:&[Expr])->Kind{
  let receiver=match arguments.first().and_then(Self::borrowed_root){
   Some(name) if self.bindings.contains_key(name)=>Some(name.to_owned()),
   _=>{
    if name.starts_with("str_"){
     self.diagnose("StringMutationReceiver","String mutation requires a stable local Variable/Field/Index place");
    }else if name.starts_with("map_")||name.starts_with("binary_"){
     self.diagnose("CollectionMutationReceiver","Map/Binary mutation requires a stable local Variable/Field/Index place");
    }else{
     self.diagnose("VectorMutationReceiver","Vec mutation requires a stable local Variable/Field/Index place");
    }
    None
   }
  };
  let reserved=receiver.as_ref().is_some_and(|name|self.begin_vector_mutation(name));
  let receiver_kind=arguments.first().map(|first|self.expr(first,false));
  let map_value=match &receiver_kind{Some(Kind::Map(_,value))=>(**value).clone(),_=>Kind::Owned};
  let element=match receiver_kind{Some(Kind::Vector(element))=>*element,_=>Kind::Owned};
  for (index,argument) in arguments.iter().enumerate().skip(1){
    let readonly=matches!(name,"vec_extend"|"map_put"|"map_remove"|"binary_extend"|"str_push")&&index==1||
     name=="str_insert"&&index==2||
    name=="str_replace_range"&&index==3;
   self.expr(argument,!readonly);
  }
  if let Some(name)=receiver{
   // Argument evaluation may move the receiver or create another live
   // alias; verify the actual state immediately before the mutation.
   self.expr(&Expr::Variable(name.clone()),false);
   if self.live_borrow_of(&name){self.diagnose("AssignWhileBorrowed",
    format!("cannot mutate {name} while a local reference borrows it"));}
   if reserved{self.reserved_mutations.remove(&name);}
  }
  match name{
   "map_remove"=>if map_value==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(map_value))},
   "vec_pop"=>if element==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(element))},
   "vec_remove"=>element,"str_remove_range"=>Kind::Owned,_=>Kind::Copy,
  }
 }
 fn expr(&mut self,expression:&Expr,consume:bool)->Kind{
  match expression{
   Expr::Case{scrutinee,arms}=>self.scan_match(scrutinee,arms,Some(consume)).1,
   Expr::Typed{expression,..}=>self.expr(expression,consume),
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)=>Kind::Copy,
   Expr::String(_)=>Kind::Owned,
   Expr::Atom(_)|Expr::Char(_)|Expr::WideInteger(_)|Expr::Float(_)=>Kind::Copy,
   Expr::Array(values)=>{
    let mut copy=true;
    for value in values{copy&=self.expr(value,true)==Kind::Copy;}
    if copy{Kind::Copy}else{Kind::Owned}
   }
   Expr::MapLiteral(entries)=>{
    let mut pair=None;
    for (key,value) in entries{
     let key=self.expr(key,false);let value=self.expr(value,true);
     if pair.is_none(){pair=Some((key,value));}
    }
    let (key,value)=pair.unwrap_or((Kind::Owned,Kind::Owned));
    Kind::Map(Box::new(key),Box::new(value))
   }
   Expr::BinaryLiteral(values)=>{
    for value in values{self.expr(value,true);}
    Kind::Bytes
   }
   Expr::Comprehension{output,qualifiers}=>{
    let locals=self.bindings.iter().map(|(name,binding)|(name.clone(),binding.kind.clone())).collect();
    let result=self.comprehension_kind(output,qualifiers,&locals);
    self.scan_comprehension(output,qualifiers,0);
    result
   }
   Expr::Index{base,index}=>{
    let kind=self.expr(base,false);
    self.expr(index,false);
    let element=match kind{Kind::Copy|Kind::Bytes=>Kind::Copy,Kind::Vector(element)=>*element,_=>Kind::Owned};
    self.finish_projection(expression,&element,consume);
    element
   }
   Expr::Slice{base,start,end}=>{
    let kind=self.expr(base,false);
    if let Some(start)=start{self.expr(start,false);}
    if let Some(end)=end{self.expr(end,false);}
    // Array slices are owned Copy snapshots. String slices own their
    // new String and never retain a borrow of the source buffer.
    match kind{Kind::Copy=>Kind::Copy,Kind::Vector(element)=>Kind::Vector(element),Kind::Bytes=>Kind::Bytes,_=>Kind::Owned}
   }
   Expr::Record{name,fields}=>{
    // Consume every initializer, including invalid/unknown fields. HIR
    // checks their types; only a fully checked declaration supplies Copy.
    if name==celc_parser::TUPLE_TYPE{
     return Kind::tuple(fields.iter().map(|(_,value)|self.expr(value,true)).collect());
    }
    for (_,value) in fields{self.expr(value,true);}
    self.nominal_kind(name)
   }
   Expr::Variable(name)=>{
    if let Some(variant)=self.types.constructor(name).filter(|variant|variant.payload.is_none()){
     return self.nominal_kind(variant.enum_name);
    }
    if consume&&self.bindings.get(name).is_some_and(|binding|
      binding.kind.is_owned()&&!binding.moved)&&
      (self.live_borrow_of(name)||self.reserved_mutations.contains(name)){
     self.diagnose("MoveWhileBorrowed",
      format!("cannot move {name} while a live local reference borrows it"));
    }
    let Some(binding)=self.bindings.get_mut(name) else{
     // Names resolved by the HIR checker (including builtins).
     return Kind::Owned;
    };
    if binding.moved{
     self.diagnose("UseAfterMove",format!("use of moved value: {name}"));
     return Kind::Owned;
    }
    if !binding.moved_fields.is_empty(){
     self.diagnose("UseAfterMove",format!("use of partially moved value: {name}"));
     return Kind::Owned;
    }
    let kind=binding.kind.clone();
    if consume&&kind.is_owned(){binding.moved=true;}
    kind
   }
   Expr::Field{base,name}=>{
    if let Some((root,path))=field_path(expression){
     if !root.starts_with(celc_parser::TUPLE_BINDING_PREFIX)&&self.bindings.contains_key(root){
      let root_owned=root.to_owned();
      let parent_kind=self.bindings[&root_owned].kind.clone();
      let mut kind=parent_kind;
      for segment in path.split('.'){kind=self.field_kind(&kind,segment);}
      let is_borrowed=self.live_borrow_of(&root_owned)||self.reserved_mutations.contains(&root_owned);
      let (whole_moved,field_moved)={
       let binding=&self.bindings[&root_owned];
       (binding.moved,conflicts_field(&binding.moved_fields,&path))
      };
      if whole_moved{
       self.diagnose("UseAfterMove",format!("use of moved value: {root_owned}"));
       return kind;
      }
      if field_moved{
       self.diagnose("UseAfterMove",format!("use of moved field: {root_owned}.{path}"));
       return kind;
      }
      if consume&&kind.is_owned(){
       if is_borrowed{
        self.diagnose("MoveWhileBorrowed",
         format!("cannot move {root_owned}.{path} while a live local reference borrows {root_owned}"));
       }
       if let Some(binding)=self.bindings.get_mut(&root_owned){
        binding.moved_fields.insert(path);
       }
      }
      return kind;
     }
    }
    let parent=self.expr(base,false);
    let kind=self.field_kind(&parent,name);
    // Destructuring temporaries are private and each field is consumed at
    // most once, so taking one member does not consume the other members.
    if !matches!(base.as_ref(),Expr::Variable(name) if name.starts_with(celc_parser::TUPLE_BINDING_PREFIX)){
     self.finish_projection(expression,&kind,consume);
    }
    kind
   }
   Expr::Group(inner)=>self.expr(inner,consume),
   Expr::Unary{operator,operand}=>{
    match operator.as_str(){
     op if celc_parser::list_patterns::pack_word_endian(op).is_some()=>{self.expr(operand,false);Kind::Bytes}
     "&"=>{
      match Self::borrowed_root(operand){
       None=>self.diagnose("BorrowTemporary",
        "cannot borrow a temporary expression before typed MIR lifetime lowering"),
       Some(name) if !self.bindings.contains_key(name)&&name!="state"=>
        self.diagnose("BorrowUnknownRoot",
         format!("cannot establish a lexical lifetime for borrow of {name}")),
       Some("state") if !self.bindings.contains_key("state")=>self.diagnose("BorrowActorState",
        "versioned Actor state cannot be referenced outside an owned snapshot"),
       _=>{}
      }
      self.expr(operand,false);
      Kind::Borrow
     }
     "await"=>{
      if self.bindings.values().any(|value|Self::has_borrow(&value.kind)&&!value.moved){
       self.diagnose("BorrowAcrossSuspend",
        "borrowed references cannot survive an await suspension");
      }
      if self.contains_borrow(operand){
       self.diagnose("BorrowIntoAwait",
        "await effect arguments cannot retain temporary or captured references");
      }
      if !self.bindings.contains_key("state")&&Self::contains_actor_state(operand){
       self.diagnose("ActorStateAcrossSuspend",
        "Actor state must be read into canonical owned values before await");
      }
      // Await produces the callee's declared result. Preserve its complete
      // kind: scalars remain Copy, containers retain their element kinds,
      // and undeclared calls still conservatively produce Owned values.
      self.expr(operand,true)
     }
     "try"=>match self.expr(operand,true){
      Kind::Copy=>Kind::Copy,Kind::Option(value)|Kind::Result(value,_)=>*value,_=>Kind::Owned,
     },
     _=>{self.expr(operand,false);Kind::Copy}
    }
   }
   Expr::Call{callee,arguments}=>{
    if let Expr::Variable(name)=callee.as_ref(){
     if matches!(name.as_str(),"vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
      "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|
      "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
      "map_put"|"map_remove"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear"){
      return self.vector_mutation(name,arguments);
     }
    }
    let callee_path=callee_qualified_name(callee);
    let unsafe_send=matches!(callee.as_ref(),
     Expr::Variable(name) if name=="send"||name=="spawn");
    let readonly=callee_path.as_deref().is_some_and(is_readonly_builtin);
    let fn_readonly_params=callee_path.as_deref().and_then(|name|self.readonly_params.get(name)).cloned();
    if !matches!(callee.as_ref(),Expr::Variable(_)){self.expr(callee,false);}
    let mut kinds=Vec::new();
    for (arg_idx,argument) in arguments.iter().enumerate(){
     let arg_readonly=readonly||fn_readonly_params.as_ref().and_then(|flags|flags.get(arg_idx).copied()).unwrap_or(false);
     let kind=self.expr(argument,!arg_readonly);
     if unsafe_send&&kind==Kind::Borrow{
      self.diagnose("NotSend","borrowed references cannot cross an Actor boundary");
     }
     kinds.push(kind);
    }
    if let Expr::Variable(name)=callee.as_ref(){
     if let Some(variant)=self.types.constructor(name){
      if arguments.len()==usize::from(variant.payload.is_some()){
       return self.nominal_kind(variant.enum_name);
      }
      return Kind::Owned;
     }
     // Unknown calls remain Owned (never assume external/native/FFI
     // output is trivially Copy). Builtins return unit, whereas
     // user-declared functions carry their explicit concrete result.
     if matches!(name.as_str(),"str_concat"|"str_slice"|"str_clone"){return Kind::Owned;}
     if name=="map_new"{return Kind::Map(Box::new(Kind::Owned),Box::new(Kind::Owned));}
     if matches!(name.as_str(),"binary_new"|"binary_concat"|"binary_slice"){return Kind::Bytes;}
     if name==celc_parser::list_patterns::MATCH_INDEXED_TAIL{return kinds.into_iter().next().unwrap_or(Kind::Owned);}
     if name==celc_parser::list_patterns::MATCH_INDEXED_ITEM{
      return match kinds.into_iter().next(){
       Some(Kind::Vector(element))=>*element,Some(Kind::Bytes|Kind::Copy)=>Kind::Copy,_=>Kind::Owned,
      };
     }
     if name=="map_get"{
      let value=match kinds.into_iter().next(){Some(Kind::Map(_,value))=>*value,_=>Kind::Owned};
      return if value==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(value))};
     }
     if name=="clone"{return kinds.into_iter().next().unwrap_or(Kind::Owned);}
     if name=="vec_clone"{
      return kinds.into_iter().next().filter(|kind|matches!(kind,Kind::Vector(_)))
       .unwrap_or(Kind::Vector(Box::new(Kind::Owned)));
     }
     if name=="vec_from"{
      let element=match kinds.into_iter().next(){
       Some(Kind::Vector(element))=>*element,
       Some(Kind::Copy|Kind::Bytes)=>Kind::Copy,
       _=>Kind::Owned,
      };
      return Kind::Vector(Box::new(element));
     }
     if matches!(name.as_str(),"vec_new"|"vec_with_capacity"){return Kind::Vector(Box::new(Kind::Owned));}
     if name=="Some"&&kinds.len()==1{
      let value=kinds.remove(0);return if value==Kind::Copy{Kind::Copy}else{Kind::Option(Box::new(value))};
     }
     if matches!(name.as_str(),"Ok"|"Err")&&kinds.len()==1{
      let value=kinds.remove(0);
      return if name=="Ok"{Kind::Result(Box::new(value),Box::new(Kind::Owned))}
       else{Kind::Result(Box::new(Kind::Owned),Box::new(value))};
     }
     if let Some((_,result))=celc_parser::value_builtins::signature(name){return Self::ty(&result,&self.types);}
     if let Some(kind)=self.returns.get(name){return kind.clone();}
     if readonly{return Kind::Copy;}
    }
    Kind::Owned
   }
   Expr::Binary{operator,left,right}=>{
    if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
     let vector_root=if Self::assigned_local(left).is_none(){
      Self::borrowed_root(left).filter(|name|self.bindings.contains_key(*name)).map(str::to_owned)
     }else{None};
     let reserved=vector_root.as_ref().is_some_and(|name|self.begin_vector_mutation(name));
     let roots=self.borrow_roots(right);
     let rhs=self.expr(right,true);
     let mut field_reinit=false;
     if let Some(name)=Self::assigned_local(left){
      if self.live_borrow_of(name)||self.reserved_mutations.contains(name){
       self.diagnose("AssignWhileBorrowed",
        format!("cannot reassign {name} while a local reference borrows it"));
      }
      if let Some(existing)=self.bindings.get_mut(name){
       if operator!="="&&existing.moved{
        self.diagnose("UseAfterMove",
         format!("compound assignment to moved value {name}"));
       }else{
        // Contextual constructors do not always expose the complete
        // declared shape (e.g. None or vec_new). Reinitialization keeps
        // nominal/element metadata while clearing only the moved bit.
        if rhs==Kind::Borrow||!matches!(existing.kind,
         Kind::Option(_)|Kind::Result(_,_)|Kind::Vector(_)|Kind::Map(_,_)|Kind::Nominal(_)){
         existing.kind=rhs.clone();
        }
        existing.moved=false;
        existing.moved_fields.clear();
        existing.borrowed_from=if Self::has_borrow(&rhs){
         roots
        }else{Vec::new()};
       }
      }
     }else if operator=="="&&field_path(left).is_some(){
      field_reinit=true;
      let (root,path)=field_path(left).unwrap();
      let root=root.to_owned();
      if self.live_borrow_of(&root){
       self.diagnose("AssignWhileBorrowed",
        format!("cannot mutate {root} while a local reference borrows it"));
      }
      if let Some(existing)=self.bindings.get_mut(&root){
       let ancestor_moved=existing.moved_fields.iter().any(|existing_path|{
        path.len()>existing_path.len()
         && path.starts_with(existing_path.as_str())
         && path.as_bytes()[existing_path.len()]==b'.'
       });
       if existing.moved{
        self.diagnose("UseAfterMove",format!("use of moved value: {root}"));
       }else if ancestor_moved{
        self.diagnose("UseAfterMove",format!("cannot assign field {root}.{path} through moved parent field"));
       }else{
        existing.moved_fields.retain(|existing_path|{
         !(existing_path==&path
          || (existing_path.len()>path.len()&&existing_path.starts_with(&path)&&existing_path.as_bytes()[path.len()]==b'.'))
        });
       }
      }
     }else{
      if let Some(root)=Self::borrowed_root(left){
       if self.live_borrow_of(root){self.diagnose("AssignWhileBorrowed",
        format!("cannot mutate {root} while a local reference borrows it"));}
      }
      self.expr(left,false);
     }
     if let Some(name)=vector_root{
      if !field_reinit{self.expr(&Expr::Variable(name.clone()),false);}
      if reserved{self.reserved_mutations.remove(&name);}
     }
     return rhs;
    }
    if operator=="&&"||operator=="||"{
     // The LHS always executes. A dynamic LHS has two successors:
     // skip RHS, or evaluate RHS. Preserve facts from BOTH paths:
     // an optional reinitialization cannot clear a prior move, and
     // an optional borrow rebind cannot release the previous root.
     fn constant(expr:&Expr)->Option<bool>{
      match expr{
       Expr::Boolean(value)=>Some(*value),
       Expr::Group(inner)=>constant(inner),
       _=>None,
      }
     }
     self.expr(left,false);
     match constant(left){
      Some(value)=>{
       if value==(operator=="&&"){self.expr(right,false);}
      }
      None=>{
       let skipped=self.bindings.clone();
       self.expr(right,false);
       self.merge(skipped);
      }
     }
     return Kind::Copy;
    }
    let lhs=self.expr(left,false);
    let rhs=self.expr(right,false);
    if matches!(operator.as_str(),"=="|"!="|"<"|">"|"<="|">="|"=:="|"=/=")||
       lhs==Kind::Copy&&rhs==Kind::Copy{
     Kind::Copy
    }else{Kind::Owned}
   }
  }
 }
 fn union(target:&mut HashMap<String,Binding>,
  other:&HashMap<String,Binding>
 ){
  for (name,binding) in target{
   if let Some(after)=other.get(name){
    binding.moved|=after.moved;
    binding.moved_fields.extend(after.moved_fields.iter().cloned());
    if after.kind==Kind::Borrow{
     binding.kind=Kind::Borrow;
     for root in &after.borrowed_from{
      if !binding.borrowed_from.contains(root){
       binding.borrowed_from.push(root.clone());
      }
     }
    }
   }
  }
 }
 fn merge(&mut self,other:HashMap<String,Binding>){
  Self::union(&mut self.bindings,&other);
 }

 /// Track whether a source branch still has a normally executing
 /// successor. A returning, breaking or continuing branch contributes
 /// no bindings to statements after its exit; loop exits are saved
 /// separately and conservatively merged at the enclosing loop exit.
 fn statements(&mut self,body:&[Statement])->bool{
  self.statements_with_tail(body,None)
 }
 fn statements_with_tail(&mut self,body:&[Statement],tail:Option<&Statement>)->bool{
  for (index,statement) in body.iter().enumerate(){
   if self.fuel==0{
    self.diagnose("OwnershipAnalysisLimit",
     "ownership CFG traversal exceeded the per-function safety budget");
    return false;
   }
   self.fuel-=1;
   if let Statement::Let{name,ty,value}=statement{
    if name.starts_with(celc_parser::list_patterns::PREFIX)
     && param_is_strictly_readonly_with_tail(name,&body[index+1..],tail)
    {
     let roots=self.borrow_roots(value);
     let inferred=self.expr(value,false);
     let borrowed=inferred==Kind::Borrow;
     let declared=ty.as_ref().map(|ty|Self::ty(ty,&self.types)).unwrap_or(inferred);
     let kind=if borrowed{Kind::Borrow}else{declared};
     if self.bindings.contains_key(name){
      self.diagnose("DuplicateBinding",
       format!("shadowing requires an explicit scope: {name}"));
     }
     self.bindings.insert(name.clone(),Binding{
      kind:kind.clone(),moved:false,moved_fields:HashSet::new(),
      borrowed_from:if Self::has_borrow(&kind){roots}else{Vec::new()}
     });
     continue;
    }
   }
   if !self.statement(statement){return false;}
  }
  true
 }
 fn block(&mut self,body:&[Statement])->bool{
  let original=self.bindings.clone();
  let live=self.statements(body);
  let after=self.bindings.clone();
  if live{
   let visible=original.keys().cloned().collect::<HashSet<_>>();
   self.warn_escaping_roots(&after,&visible);
  }
  // A lexical block with a live exit carries its LATEST values,
  // including reinitialization of a previously moved variable. Only
  // newly declared names disappear at the block boundary.
  self.bindings=original.into_iter().map(|(name,old)|{
   let state=if live{after.get(&name).cloned().unwrap_or(old)}
    else{old};
   (name,state)
  }).collect();
  live
 }
 fn statement(&mut self,statement:&Statement)->bool{
  match statement{
   Statement::Let{name,ty,value}=>{
    let roots=self.borrow_roots(value);
    let inferred=self.expr(value,true);
    let borrowed=inferred==Kind::Borrow;
    let declared=ty.as_ref().map(|ty|Self::ty(ty,&self.types)).unwrap_or(inferred);
    let kind=if borrowed{Kind::Borrow}else{declared};
    if self.bindings.contains_key(name){
     self.diagnose("DuplicateBinding",
      format!("shadowing requires an explicit scope: {name}"));
    }
    self.bindings.insert(name.clone(),Binding{
     kind:kind.clone(),moved:false,moved_fields:HashSet::new(),
     borrowed_from:if kind==Kind::Borrow{roots}else{Vec::new()}
    });
    true
   }
   Statement::Return(value)=>{
    if let Some(value)=value{
     let kind=self.expr(value,true);
     if kind==Kind::Borrow{
      self.diagnose("EscapingBorrow",
       "cannot return an Actor-local borrowed reference");
     }
    }
    false
   }
   Statement::Expr(expression)=>{
    self.expr(expression,false);
    true
   }
   Statement::Block(body)=>self.block(body),
   Statement::If{condition,then_body,else_body}=>{
    self.expr(condition,false);
    let initial=self.bindings.clone();
    let yes_live=self.block(then_body);
    let yes=self.bindings.clone();
    self.bindings=initial.clone();
    let no_live=self.block(else_body);
    let no=self.bindings.clone();
    // Only live successor branches may supply post-if state. The
    // original pre-if state is NOT an extra CFG edge when both arms
    // explicitly reinitialize a moved value.
    self.bindings=if yes_live{yes}else{no.clone()};
    if yes_live&&no_live{self.merge(no);}
    yes_live||no_live
   }
   Statement::While{condition,body}=>{
    let initial=self.bindings.clone();
    let mut header=initial.clone();
    let mut exit:Option<HashMap<String,Binding>>=None;
    // A loop may execute arbitrarily many times. Compute a MUST-safe
    // conservative union of move/borrow facts across zero or more
    // iterations. The domain is finite: each binding can only add
    // a moved bit, borrowed kind or another tracked borrow root.
    let max_passes=initial.len().saturating_mul(
     initial.len().saturating_add(3)
    ).saturating_add(4).min(256);
    let mut converged=false;
    for _ in 0..max_passes{
     self.bindings=header.clone();
     self.expr(condition,false);
     let after_condition=self.bindings.clone();
     if let Some(existing)=exit.as_mut(){
      Self::union(existing,&after_condition);
     }else{exit=Some(after_condition.clone());}
     self.loops.push(LoopExits{
      visible:after_condition.keys().cloned().collect(),
      breaks:Vec::new(),continues:Vec::new()
     });
     let body_live=self.block(body);
     let body_exit=self.bindings.clone();
     let frame=self.loops.pop().expect("ownership loop frame balanced");
     let mut next=initial.clone();
     if body_live{Self::union(&mut next,&body_exit);}
     for state in &frame.continues{Self::union(&mut next,state);}
     let exit_state=exit.as_mut().expect("loop has an exit state");
     for state in &frame.breaks{Self::union(exit_state,state);}
     if next==header{
      converged=true;
      break;
     }
     header=next;
    }
    if !converged{
     self.diagnose("OwnershipLoopAnalysisLimit",
      "loop move/borrow analysis did not converge within its safety budget");
    }
    self.bindings=exit.unwrap_or(initial);
    true // while condition may fail before the first body iteration
   }
   Statement::For{name,iterable,body}=>{
    // Read the source exactly once. A Vec/Owned projection is not moved
    // and does not install a borrow or reserve its root for the body.
    // Ordinary calls nested in the source still consume their own args.
    let source=self.expr(iterable,false);
    let element=match source{
     Kind::Copy=>Kind::Copy,Kind::Vector(element)=>*element,_=>Kind::Owned,
    };
    let initial=self.bindings.clone();
    let visible=initial.keys().cloned().collect::<HashSet<_>>();
    let bind_item=name!="_"&&!initial.contains_key(name);
    if name!="_"&&!bind_item{
     self.diagnose("DuplicateBinding",format!("for binding shadows existing local {name}"));
    }
    let mut header=initial.clone();
    let mut exit=initial.clone(); // The snapshot can contain zero items.
    let max_passes=initial.len().saturating_mul(
     initial.len().saturating_add(3)
    ).saturating_add(4).min(256);
    let mut converged=false;
    for _ in 0..max_passes{
     self.bindings=header.clone();
     // Exhaustion is an exit from every reached header. The per-item
     // binding is fresh each iteration and is excluded from this state.
     Self::union(&mut exit,&header);
     self.loops.push(LoopExits{
      visible:visible.clone(),breaks:Vec::new(),continues:Vec::new(),
     });
     if bind_item{
      self.bindings.insert(name.clone(),Binding{
       kind:element.clone(),moved:false,moved_fields:HashSet::new(),borrowed_from:Vec::new(),
      });
     }
     let body_live=self.block(body);
     let body_exit=self.bindings.clone();
     if body_live{self.warn_escaping_roots(&body_exit,&visible);}
     let frame=self.loops.pop().expect("ownership for loop frame balanced");
     let mut next=initial.clone();
     if body_live{Self::union(&mut next,&body_exit);}
     for state in &frame.continues{Self::union(&mut next,state);}
     for state in &frame.breaks{Self::union(&mut exit,state);}
     if next==header{converged=true;break;}
     header=next;
    }
    if !converged{
     self.diagnose("OwnershipLoopAnalysisLimit",
      "for loop move/borrow analysis did not converge within its safety budget");
    }
    // No item binding, nor its moved bit, escapes to the successor.
    self.bindings=exit;
    true
   }
   Statement::Break|Statement::Continue=>{
    let Some(visible)=self.loops.last().map(|frame|frame.visible.clone())
    else{
     self.diagnose("LoopControlOutsideLoop",
      "break/continue outside while or for loop");
     return false;
    };
    let current=self.bindings.clone();
    self.warn_escaping_roots(&current,&visible);
    let frame=self.loops.last_mut().expect("enclosing loop exists");
    if matches!(statement,Statement::Break){
     frame.breaks.push(current);
    }else{
     frame.continues.push(current);
    }
    false
   }
   Statement::Match{scrutinee,arms}=>{
    self.scan_match(scrutinee,arms,None).0
   }
  }
 }
 fn scan_match(&mut self,scrutinee:&Expr,arms:&[MatchArm],consume:Option<bool>)->(bool,Kind){
    let scrutinee_kind=self.expr(scrutinee,true);
    let initial=self.bindings.clone();
    let mut live:Option<HashMap<String,Binding>>=None;
    let mut result=None;
    for arm in arms{
     self.bindings=initial.clone();
     if let celc_parser::Pattern::Variant{name,binding:Some(binding)}=&arm.pattern{
      if binding!="_"{
       self.bindings.insert(binding.clone(),Binding{
        kind:scrutinee_kind.payload(name,&self.types),
        moved:false,moved_fields:HashSet::new(),borrowed_from:Vec::new(),
       });
      }
     }
     let continues=if let (Some(consume),Some((last@Statement::Expr(value),prefix)))=(consume,arm.body.split_last()){
      let continues=self.statements_with_tail(prefix,Some(last));
      if continues{
       let kind=self.expr(value,consume);
       if kind==Kind::Borrow{self.diagnose("EscapingBorrow","case branches cannot yield borrowed references");}
       result=Some(match result{
        Some(previous) if previous!=kind=>Kind::Owned,
        _=>kind,
       });
      }
      continues
     }else{self.block(&arm.body)};
     if continues{
      let visible:HashSet<String>=initial.keys().cloned().collect();
      let after=self.bindings.clone();
      self.warn_escaping_roots(&after,&visible);
      self.bindings.retain(|name,_|initial.contains_key(name));
      let state=self.bindings.clone();
      if let Some(join)=live.as_mut(){
       Self::union(join,&state);
      }else{live=Some(state);}
     }
    }
    // HIR separately verifies exhaustiveness. In the conservative
    // ownership scan, an unmatched scrutinee is treated as one more
    // fallthrough path unless a complete set is visible.
    let wildcard=arms.iter().any(|arm|matches!(
     &arm.pattern,celc_parser::Pattern::Wildcard));
    let exhaustive=wildcard||
     (arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Bool(true)))&&
      arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Bool(false))))||
     (arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Variant{name,..}
        if name=="Some"))&&
      arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Variant{name,..}
        if name=="None")))||
     (arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Variant{name,..}
        if name=="Ok"))&&
      arms.iter().any(|arm|matches!(
       &arm.pattern,celc_parser::Pattern::Variant{name,..}
        if name=="Err")))||self.types.enum_patterns_complete(
       arms.iter().filter_map(|arm|match &arm.pattern{
        celc_parser::Pattern::Variant{name,..}=>Some(name.as_str()),_=>None,
       }));
    if !exhaustive{
     if let Some(join)=live.as_mut(){
      Self::union(join,&initial);
     }else{live=Some(initial.clone());}
    }
    let continues=live.is_some();
    self.bindings=live.unwrap_or(initial);
    (continues,result.unwrap_or(Kind::Copy))
 }

}
fn callee_qualified_name(expr:&Expr)->Option<String>{
 match expr{
  Expr::Variable(name)=>Some(name.clone()),
  Expr::Field{base,name}=>Some(format!("{}::{name}",callee_qualified_name(base)?)),
  Expr::Group(inner)=>callee_qualified_name(inner),
  _=>None,
 }
}

fn is_readonly_builtin(name:&str)->bool{
 if celc_parser::value_builtins::signature(name).is_some(){return true;}
 if matches!(name,
  "print"|"print_i64"|"print_u64"|"print_bool"|"assert"|
  "len"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
  "vec_clone"|"vec_capacity"|"vec_from"|"vec_is_empty"|"vec_len"|"vec_get"|"clone"|
  "map_get"|"map_has"|"map_is_empty"|"map_keys"|"map_values"|"map_entries"|
  "binary_concat"|"binary_slice"|"binary_len"|"binary_is_empty"|"binary_eq"|
  celc_parser::list_patterns::MATCH_INDEXED_ITEM|celc_parser::list_patterns::MATCH_INDEXED_TAIL|
  celc_parser::list_patterns::MATCH_SHAPE|celc_parser::list_patterns::MATCH_EQUAL|
  celc_parser::list_patterns::MATCH_SUBJECT|
  "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty")
 {
  return true;
 }
 // Standard library modules that borrow/copy their inputs without taking ownership.
 const READONLY_STD_PREFIXES:&[&str]=&[
  "std::json::","std::config::","std::table::","std::pdict::",
  "std::crypto::","std::re::","std::zip::","std::term::",
  "std::http::","std::net::","std::uri::","std::calendar::",
  "std::filename::","std::fs::","std::env::","std::os::",
  "std::binary::","std::str::","std::lists::","std::maps::",
  "std::queue::","std::math::","std::time::",
  "__cel_mod_3_std_4_json__","__cel_mod_3_std_6_config__",
  "__cel_mod_3_std_5_table__","__cel_mod_3_std_5_pdict__",
  "__cel_mod_3_std_6_crypto__","__cel_mod_3_std_2_re__",
  "__cel_mod_3_std_3_zip__","__cel_mod_3_std_4_term__",
  "__cel_mod_3_std_4_http__","__cel_mod_3_std_3_net__",
  "__cel_mod_3_std_3_uri__","__cel_mod_3_std_8_calendar__",
  "__cel_mod_3_std_8_filename__","__cel_mod_3_std_2_fs__",
  "__cel_mod_3_std_3_env__","__cel_mod_3_std_2_os__",
  "__cel_mod_3_std_6_binary__","__cel_mod_3_std_3_str__",
  "__cel_mod_3_std_5_lists__","__cel_mod_3_std_4_maps__",
  "__cel_mod_3_std_5_queue__","__cel_mod_3_std_4_math__",
  "__cel_mod_3_std_4_time__",
 ];
 READONLY_STD_PREFIXES.iter().any(|prefix|name.starts_with(prefix))
}

fn param_is_strictly_readonly(param:&str,body:&[Statement])->bool{
 param_is_strictly_readonly_with_tail(param,body,None)
}
fn param_is_strictly_readonly_with_tail(param:&str,body:&[Statement],tail:Option<&Statement>)->bool{
 struct Probe<'a>{param:&'a str,read:bool,consumed:bool}
 impl Probe<'_>{
  fn stmt(&mut self,s:&Statement){
   if self.consumed{return;}
   match s{
    Statement::Let{value,..}=>self.expr(value,true),
    Statement::Return(Some(e))=>self.expr(e,true),
    Statement::Return(None)|Statement::Break|Statement::Continue=>{}
    Statement::Expr(e)=>self.expr(e,true),
    Statement::Block(b)=>for s in b{self.stmt(s);},
    Statement::If{condition,then_body,else_body}=>{
     self.expr(condition,false);
     for s in then_body{self.stmt(s);}
     for s in else_body{self.stmt(s);}
    }
    Statement::While{condition,body}=>{
     self.expr(condition,false);
     for s in body{self.stmt(s);}
    }
    Statement::For{iterable,body,..}=>{
     self.expr(iterable,false);
     for s in body{self.stmt(s);}
    }
    Statement::Match{scrutinee,arms}=>{
     self.expr(scrutinee,true);
     for arm in arms{for s in &arm.body{self.stmt(s);}}
    }
   }
  }
  fn expr(&mut self,e:&Expr,consume:bool){
   if self.consumed{return;}
   match e{
    Expr::Variable(n) if n==self.param=>{
     self.read=true;
     if consume{self.consumed=true;}
    }
    Expr::Group(inner)|Expr::Typed{expression:inner,..}=>self.expr(inner,consume),
    Expr::Unary{operator,operand}=>{
     let c=matches!(operator.as_str(),"await"|"try");
     self.expr(operand,c);
    }
    Expr::Binary{operator,left,right}=>{
     if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%="){
      self.expr(left,true);
      self.expr(right,true);
     }else{
      self.expr(left,false);
      self.expr(right,false);
     }
    }
    Expr::Call{callee,arguments}=>{
     let ro=callee_qualified_name(callee).as_deref().is_some_and(is_readonly_builtin);
     self.expr(callee,false);
     for a in arguments{self.expr(a,!ro);}
    }
    Expr::Field{base,..}=>self.expr(base,consume),
    Expr::Index{base,index}=>{self.expr(base,consume);self.expr(index,false);}
    Expr::Slice{base,start,end}=>{
     self.expr(base,false);
     if let Some(s)=start{self.expr(s,false);}
     if let Some(e)=end{self.expr(e,false);}
    }
    Expr::Record{fields,..}=>for (_,v) in fields{self.expr(v,true);},
    Expr::Array(vs)|Expr::BinaryLiteral(vs)=>for v in vs{self.expr(v,true);},
    Expr::MapLiteral(entries)=>for (k,v) in entries{self.expr(k,false);self.expr(v,true);},
    Expr::Case{scrutinee,arms}=>{
     self.expr(scrutinee,true);
     for arm in arms{for s in &arm.body{self.stmt(s);}}
    }
    Expr::Comprehension{..}=>{self.consumed=true;}
    _=>{}
   }
  }
 }
 let mut probe=Probe{param,read:false,consumed:false};
 for s in body{probe.stmt(s);}
 if let Some(s)=tail{probe.stmt(s);}
 probe.read&&!probe.consumed
}

fn scan_fn(f:&Function,returns:&Arc<HashMap<String,Kind>>,readonly_params:&Arc<HashMap<String,Vec<bool>>>,types:&Arc<AggregateTypes>)->Vec<Diagnostic>{
 let mut scanner=Scanner::with_returns(returns,readonly_params,types);
 scanner.parameters(&f.params);
 scanner.statements(&f.body);
 scanner.errors
}
fn scan_actor(actor:&Actor,global:&Arc<HashMap<String,Kind>>,readonly_params:&Arc<HashMap<String,Vec<bool>>>,types:&Arc<AggregateTypes>)->Vec<Diagnostic>{
 let mut outputs=global.as_ref().clone();
 for handler in &actor.handlers{
  outputs.insert(handler.name.clone(),handler.output.as_ref()
   .map(|ty|Scanner::ty(ty,types)).unwrap_or(Kind::Copy));
 }
 let returns=Arc::new(outputs);
 let mut result=Vec::new();
 for handler in &actor.handlers{result.extend(scan_fn(handler,&returns,readonly_params,types));}
 for upgrade in &actor.upgrades{
  let mut scanner=Scanner::with_returns(&returns,readonly_params,types);
  scanner.bindings.insert(upgrade.old_parameter.clone(),Binding{
   kind:Kind::Owned,moved:false,moved_fields:HashSet::new(),borrowed_from:Vec::new()
  });
  scanner.statements(&upgrade.body);
  result.extend(scanner.errors);
 }
 result
}
pub fn check(program:&Program)->Vec<Diagnostic>{
 let (types,type_errors)=AggregateTypes::build(program);
 let types=Arc::new(types);
 let mut returns=HashMap::new();
 let mut readonly_params=HashMap::new();
 for item in &program.items{
  if let Item::Function(function)=item{
   returns.insert(function.name.clone(),
    function.output.as_ref().map(|ty|Scanner::ty(ty,&types)).unwrap_or(Kind::Copy));
   // Suspending/async functions move owned parameters into their frame;
   // implicit read-only borrowing across a suspension boundary is disallowed.
   if !function.is_async
    && !celc_parser::block_has_expression(&function.body,&|e|matches!(e,Expr::Unary{operator,..} if operator=="await"))
   {
    let flags:Vec<bool>=function.params.iter().map(|p|{
     Scanner::ty(&p.ty,&types).is_owned()&&param_is_strictly_readonly(&p.name,&function.body)
    }).collect();
    if flags.iter().any(|&f|f){
     readonly_params.insert(function.name.clone(),flags);
    }
   }
  }
 }
 let returns=Arc::new(returns);
 let readonly_params=Arc::new(readonly_params);
 let mut result=type_errors.into_iter().map(|error|Diagnostic{
  code:error.code,message:error.message,
 }).collect::<Vec<_>>();
 for item in &program.items{
  match item{
   Item::Function(function)=>result.extend(scan_fn(function,&returns,&readonly_params,&types)),
   Item::Actor(actor)=>result.extend(scan_actor(actor,&returns,&readonly_params,&types)),
  }
 }
 result
}
#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn string_intrinsics_and_comparisons_read_without_moving_the_source(){
  let source=r#"
   fn f()->String{
    text:String="你好";
    print(text);print(text);
    n=len(text);a=n;b=n;
    n2=str_len(text);c=n2;d=n2;
    equal=str_eq(text,text);e=equal;f=equal;
    compare=text==text;compare2=text!=text;
    joined=str_concat(text,text);
    sliced=str_slice(text,0,3);
    ranged=text[..3];
    print(text);print(joined);print(joined);print(sliced);print(ranged);
    return ranged;
   }
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn readonly_string_uses_still_reject_previously_moved_values(){
  for use_site in ["print(text);","len(text);","str_len(text);","str_eq(text,\"x\");",
   "str_concat(text,\"x\");","str_slice(text,0,1);","text[..];","text==\"x\";","text!=\"x\";"]{
   let source=format!("fn f(){{text:String=\"x\";moved=text;{use_site}}}");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{source}: {errors:?}");
  }
 }
 #[test]
 fn string_concat_and_slice_results_are_owned_and_normal_calls_consume_them(){
  for expression in ["str_concat(text,\"x\")","str_slice(text,0,1)","text[..1]"]{
   let source=format!("fn f(){{text:String=\"x\";value={expression};first=value;second=value;}}");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"),"{source}");
  }
  let program=parse(r#"fn consume(value:String){} fn f(){text:String="x";consume(text);print(text);}"#).unwrap();
  assert!(check(&program).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn arrays_and_snapshot_slices_are_copy_and_indexed_updates_scan_all_children(){
  let source=r#"
   struct P{x:i64}
   fn f(){
    values=[P{x:1},P{x:2}];
    first=values;second=values;
    snapshot=values[..];
    a=snapshot;b=snapshot;
    snapshot[0].x+=1;values[1].x=3;
    item=snapshot[0];c=item;d=item;
    count=len(snapshot);e=count;f=count;
   }
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
  for use_site in ["invalid=[text];","invalid=values[consume(text)];",
   "invalid=values[consume(text)..];","values[consume(text)]=1;"]{
   let source=format!("fn consume(value:String)->i64{{return 0;}}fn f(){{values=[1,2];text:String=\"x\";{use_site}print(text);}}");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn new_expression_children_keep_borrow_and_actor_state_provenance(){
  for operand in ["write([&text])","write(values[read(&text)])", "write(values[read(&text)..])"]{
   let source=format!("async fn f(){{values=[1,2];text:String=\"x\";await {operand};}}");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="BorrowIntoAwait"),"{source}");
  }
  let actor=parse("async fn f(){await write([state.count]);}").unwrap();
  assert!(check(&actor).iter().any(|e|e.code=="ActorStateAcrossSuspend"));
  let borrowed=parse("fn f(){values=[1,2];reference=&values[0];values[0]=3;}").unwrap();
  assert!(check(&borrowed).iter().any(|e|e.code=="AssignWhileBorrowed"));
 }
 #[test]
 fn validated_inline_aggregates_copy_through_fields_calls_sums_and_patterns(){
  let source=r#"
   struct Point{x:i64,enabled:bool}
   struct Packet{point:Point,value:Option<Result<u64,bool>>}
   enum Choice{Empty,Value(Packet)}
   fn identity(value:Choice)->Choice{return value;}
   fn run(){
    point=Point{x:1,enabled:true};
    other=point;
    again=point;
    n=point.x;
    n2=n;
    n3=n;
    packet=Packet{point:point,value:Some(Ok(7))};
    copy=packet;
    again_packet=packet;
    selected=identity(Choice::Value(packet));
    selected_copy=selected;
    selected_again=selected;
    case selected of
     Choice::Empty -> begin end;
     Choice::Value(value) -> begin
      local=value;
      first=local;
      second=local;
     end
    end
   }
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn owned_aggregate_definitions_never_grant_copy_to_owned_values(){
  let program=parse(r#"
   struct Bad{text:String}
   fn f(value:Bad){first=value;second=value;}
  "#).unwrap();
  let errors=check(&program);
  assert!(celc_hir::check(&program).is_empty());
  assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{errors:?}");
  for declaration in ["struct Bad{x:Missing}","struct Bad{x:Bad}",
    "enum Bad{Owned(Option<String>)}"]{
   let source=format!("{declaration} fn f(value:Bad){{first=value;second=value;}}");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"));
  }
 }
 #[test]
 fn record_scanning_consumes_all_owned_initializers_and_keeps_string_move_rules(){
  for source in [
   r#"struct Bad{first:String,second:String} fn f(){text:String="x";bad=Bad{first:text,second:text};}"#,
   r#"struct Good{value:i64} fn f(){text:String="x";bad=Good{unknown:text};again=text;}"#,
   r#"struct Good{value:i64} fn f(){good=Good{value:1};text:String="x";first=text;second=text;}"#,
  ]{
   let errors=check(&parse(source).unwrap());
   assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{source}: {errors:?}");
  }
 }
 #[test]
 fn enum_pattern_copy_bindings_do_not_escape_their_arm(){
  let program=parse(r#"
   enum Choice{Empty,Value(i64)}
   fn f(c:Choice){
    case c of Choice::Value(n) -> begin a=n;b=a;d=a; end; Choice::Empty -> begin end end
    text:String="x";
    n=text;
    moved=n;
    again=n;
   }
  "#).unwrap();
  let errors=check(&program);
  assert!(!errors.iter().any(|e|e.code=="DuplicateBinding"),"{errors:?}");
  assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{errors:?}");
 }
 #[test]
 fn nested_ownership_analysis_budget_fails_closed(){
  let ast=parse(r#"
   fn main(){
    value:String="hello";
    n:i64=0;
    while n<2{
     while n<3{
      consume(value),
      n+=1
     },
     n+=1
    }
   }
  "#).unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("fn")};
  let mut scanner=Scanner::new();
  scanner.fuel=3;
  scanner.statements(&function.body);
  assert!(scanner.errors.iter().any(|d|
   d.code=="OwnershipAnalysisLimit"));
 }
 #[test]
 fn borrowing_temporaries_and_unmanaged_state_is_rejected(){
  for source in [
   r#"fn main(){r=&("temporary");}"#,
   r#"fn main(){r=&(1+2);}"#,
   r#"fn main(){r=&create();}"#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="BorrowTemporary"),
    "borrow of temporary needs a stable owned root: {diagnostics:?}");
  }
  let ast=parse(r#"fn main(){r=&state.value;}"#).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="BorrowActorState"));
 }
 #[test]
 fn borrowing_a_live_local_is_allowed_before_it_expires(){
  let ast=parse(r#"fn main(){s:String="abc";r=&s;consume(r);}"#)
   .unwrap();
  assert!(!check(&ast).iter().any(|d|
   matches!(d.code,"BorrowTemporary"|"BorrowUnknownRoot"|"BorrowActorState")));
 }
 #[test]
 fn known_scalar_and_copy_sum_function_results_remain_copy(){
  let ast=parse(r#"
   fn scalar()->i64{return 7;}
   fn flag()->bool{return true;}
   fn opt()->Option<i64>{return Some(7);}
   fn main(){
    n=scalar();
    a=n;
    b=n;
    ok=flag();
    first=ok;
    second=ok;
    result=opt();
    copy=result;
    again=result;
   }
  "#).unwrap();
  assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn known_owned_function_results_remain_move_only(){
  let ast=parse(r#"
   fn text()->String{return "owned";}
   fn possible()->Option<String>{return Some("owned");}
   fn main(){
    a=text();
    taken=a;
    again=a;
    b=possible();
    first=b;
    second=b;
   }
  "#).unwrap();
  assert!(check(&ast).iter().filter(|d|d.code=="UseAfterMove").count()>=2);
 }
 #[test]
 fn shallow_option_and_result_are_copy_only_for_copy_payloads(){
  let copy=parse(r#"
   fn main(a:Option<i64>,b:Result<bool,i64>){
    one=a;
    two=a;
    yes=b;
    no=b;
   }
  "#).unwrap();
  assert!(!check(&copy).iter().any(|d|d.code=="UseAfterMove"));
  let owned=parse(r#"
   fn main(a:Option<String>,b:Result<i64,String>){
    one=a;
    two=a;
    yes=b;
    no=b;
   }
  "#).unwrap();
  assert!(check(&owned).iter().filter(|d|d.code=="UseAfterMove").count()>=2);
 }
 #[test]
 fn borrower_cannot_escape_a_shorter_lexical_owner_scope(){
  for source in [
   r#"fn main(){source:String="outer";r=&source;
      {temporary:String="short";r=&temporary;}
      consume(r);}"#,
   r#"fn main(){source:String="outer";r=&source;
      while true{temporary:String="short",r=&temporary,break}
      consume(r);}"#,
   r#"fn main(){source:String="outer";r=&source;i:i64=0;
      while i<3{temporary:String="short",r=&temporary,i+=1,continue}
      consume(r);}"#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="EscapingLocalBorrow"),
    "dangling local reference must be rejected: {diagnostics:?}");
  }
 }
 #[test]
 fn reference_to_a_long_lived_owner_can_cross_an_inner_scope(){
  let src=r#"
   fn main(){
    source:String="stable";
    r=&source;
    {
     temporary:String="short";
     r=&source;
    }
    consume(r);
   }
  "#;
  assert!(!check(&parse(src).unwrap()).iter().any(|d|
   d.code=="EscapingLocalBorrow"));
 }
 #[test]
 fn a_value_consumed_in_one_iteration_is_unavailable_in_the_next(){
  for source in [
   r#"fn main(){value:String="hello";i:i64=0;
      while i<4{consume(value),i+=1}}"#,
   r#"fn main(){value:String="hello";i:i64=0;
      while i<4{consume(value),i+=1,continue}}"#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "loop backedge must carry the moved state: {diagnostics:?}");
  }
 }
 #[test]
 fn reinitialization_before_each_iteration_use_is_not_a_move_error(){
  let source=r#"
   fn main(){
    value:String="start";
    i:i64=0;
    while i<4{
     value="new",
     consume(value),
     i+=1
    }
   }
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"));
 }
 #[test]
 fn branches_that_all_reinitialize_allow_a_new_owned_value(){
  for source in [
   r#"fn main(flag:bool){value:String="old";consume(value);
      if flag -> begin value="yes"; end; _ -> begin value="no"; end end
      consume(value);}"#,
   r#"fn main(flag:bool){value:String="old";consume(value);
      case flag of true -> begin value="yes"; end; false -> begin value="no"; end end
      consume(value);}"#,
   r#"fn main(){value:String="old";consume(value);
      {value="new";}consume(value);}"#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(!diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "all live paths reinitialize their owned value: {diagnostics:?}");
  }
 }
 #[test]
 fn loop_borrow_sources_remain_visible_after_break(){
  let source=r#"
   fn main(flag:bool){
    one:String="first";
    two:String="second";
    r=&one;
    while flag{
     r=&two,
     break
    }
    moved=two;
   }
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn constant_short_circuit_does_not_move_unreachable_rhs_inputs(){
  for literal in ["false andalso consume(value)","true orelse consume(value)"]{
   let src=format!(
    "fn main(){{value:String=\"hello\";ready:bool={literal};consume(value);}}");
   let ast=parse(&src).unwrap();
   assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"),
    "RHS is unreachable: {literal}");
  }
  for literal in ["true andalso consume(value)","false orelse consume(value)"]{
   let src=format!(
    "fn main(){{value:String=\"hello\";ready:bool={literal};consume(value);}}");
   let ast=parse(&src).unwrap();
   assert!(check(&ast).iter().any(|d|d.code=="UseAfterMove"),
    "RHS is reachable: {literal}");
  }
 }
 #[test]
 fn optional_short_circuit_reinitialization_does_not_clear_a_move(){
  for expression in [
   "flag andalso ((value=\"new\")==\"new\")",
   "flag orelse ((value=\"new\")==\"new\")",
   "flag andalso (true andalso ((value=\"new\")==\"new\"))",
  ]{
   let source=format!("fn main(flag:bool){{value:String=\"old\";
    consume(value);ready={expression};consume(value);}}");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "skipped RHS cannot reinitialize value: {expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn optional_short_circuit_borrow_rebinding_preserves_both_roots(){
  for operator in ["andalso","orelse"]{
   for root in ["left","right"]{
    let source=format!("fn main(flag:bool){{
     left:String=\"left\";right:String=\"right\";r=&left;
     ready=flag {operator} ((r=&right)==r);consume({root});}}");
    let diagnostics=check(&parse(&source).unwrap());
    assert!(diagnostics.iter().any(|d|d.code=="MoveWhileBorrowed"),
     "either RHS path may retain {root}: {diagnostics:?}");
   }
  }
 }
 #[test]
 fn mandatory_short_circuit_rhs_can_reinitialize_moved_values(){
  for expression in [
   "true andalso ((value=\"new\")==\"new\")",
   "false orelse ((value=\"new\")==\"new\")",
  ]{
   let source=format!("fn main(){{value:String=\"old\";
    consume(value);ready={expression};consume(value);}}");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.is_empty(),"{expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn short_circuit_join_starts_after_unconditional_lhs_effects(){
  let source=r#"fn main(flag:bool){value:String="old";consume(value);
   ready=((value="new")=="new") andalso flag;consume(value);}"#;
  let diagnostics=check(&parse(source).unwrap());
  assert!(diagnostics.is_empty(),"{diagnostics:?}");
 }
 #[test]
 fn optional_short_circuit_rhs_moves_still_reach_following_statements(){
  for operator in ["andalso","orelse"]{
   let source=format!("fn main(flag:bool){{value:String=\"old\";
    ready=flag {operator} consume(value);consume(value);}}");
   assert!(check(&parse(&source).unwrap()).iter().any(|d|d.code=="UseAfterMove"));
  }
 }
 #[test]
 fn mandatory_short_circuit_borrow_rebinding_releases_previous_root(){
  for expression in ["true andalso ((r=&right)==r)","false orelse ((r=&right)==r)"]{
   let source=format!("fn main(){{left:String=\"left\";
    right:String=\"right\";r=&left;ready={expression};consume(left);}}");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.is_empty(),"{expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn scalar_binary_expressions_remain_copy_values(){
  let ast=parse(r#"fn main(){total=1+2;consume(total);consume(total);}"#)
   .unwrap();
  assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn cannot_move_or_replace_local_while_a_live_reference_borrows_it(){
  for source in [
   r#"fn main(){value:String="hello";r=&value;taken=value;}"#,
   r#"fn main(){value:String="hello";r=&value;value="other";}"#,
   r#"fn main(){value:String="hello";r=&value;value+="other";}"#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|matches!(d.code,
    "MoveWhileBorrowed"|"AssignWhileBorrowed")),
    "{diagnostics:?}");
  }
 }
 #[test]
 fn transitive_borrow_aliases_keep_the_original_root_live(){
  let source=r#"
   fn main(){
    value:String="hello";
    first=&value;
    second=first;
    taken=value;
   }
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn finished_inner_borrow_scope_no_longer_blocks_owner_move(){
  let source=r#"
   fn main(){
    value:String="hello";
    {r=&value;}
    taken=value;
   }
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn conditional_borrow_sources_are_conservatively_unioned(){
  let source=r#"
   fn main(flag:bool){
    left:String="left";
    right:String="right";
    borrowed=&left;
    if flag -> begin borrowed=&right; end end
    taken=right;
   }
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"),
   "a possible borrowed root must not disappear at an if-join");
 }
 #[test]
 fn returning_arm_cannot_poison_live_branch_ownership(){
  let source=r#"
   fn main(flag:bool){
    value:String="hello";
    if flag -> begin
     print(value);
     return;
     end end
    print(value);
   }
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"),
   "an early-return branch must not poison its live sibling");
 }
 #[test]
 fn unreachable_statements_after_return_break_continue_are_not_scanned(){
  for source in [
   r#"fn main(){value:String="hello";return;print(value);print(value);}"#,
   r#"fn main(){value:String="hello";while true{break,print(value),print(value)}}"#,
   r#"fn main(){value:String="hello";while true{continue,print(value),print(value)}}"#,
  ]{
   assert!(!check(&parse(source).unwrap()).iter().any(|d|
    d.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn break_and_continue_moves_propagate_to_loop_successor(){
  // print is read-only; an ordinary call still consumes a String.
  for source in [
   r#"fn main(){value:String="hello";while true{consume(value),break}print(value);}"#,
   r#"fn main(){value:String="hello";while true{consume(value),continue}print(value);}"#,
   r#"fn main(flag:bool){value:String="hello";while true{
       if flag -> begin consume(value);break; end; _ -> begin continue; end end
      }print(value);}"#,
   r#"fn main(){value:String="hello";while true{
       while true{consume(value),break},break
      }print(value);}"#,
  ]{
   let source=format!("fn consume(value:String){{}}{source}");
   assert!(check(&parse(&source).unwrap()).iter().any(|d|
    d.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn returning_exhaustive_match_arm_does_not_poison_following_path(){
  let source=r#"
   fn main(flag:bool){
    value:String="hello";
    case flag of
     true -> begin print(value);return; end;
     false -> begin end
    end
    print(value);
   }
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"));
 }
 #[test]
 fn match_branches_propagate_ownership_moves(){
  let ast=parse("fn main(flag:bool) { value:String = \"hello\"; case flag of true -> begin print(value); end; false -> begin taken = value; end end print(value); }").unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn use_after_move(){
  let ast=parse("fn main() { a:String = \"abc\"; b = a; print(a); }").unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="UseAfterMove"));
 }
 #[test]
 fn rejects_temporaries_and_actor_state_captured_during_await(){
  let borrowed=parse("async fn main() { a:String=\"abc\"; await write(&a); }").unwrap();
  assert!(check(&borrowed).iter().any(|e|e.code=="BorrowIntoAwait"));
  let state=parse("async fn main() { await update(state.count); }").unwrap();
  assert!(check(&state).iter().any(|e|e.code=="ActorStateAcrossSuspend"));
 }
 #[test]
 fn borrow_across_await(){
  let ast=parse("async fn main() { a:String = \"abc\"; r = &a; await other(); }").unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="BorrowAcrossSuspend"));
 }
 #[test]
 fn awaited_copy_results_can_be_reused_without_annotations(){
  let ast=parse(r#"
   struct Point { value:u64 }
   async fn get()->Point{return Point{value:1};}
   async fn option()->Option<u64>{return Some(1);}
   async fn main(){
    point=await get();copy=point;print_u64(point.value);
    result=await option();second=result;third=result;
   }
  "#).unwrap();
  assert!(check(&ast).is_empty());
 }
 #[test]
 fn awaited_owned_results_and_arguments_still_move(){
  for source in [
   "async fn get()->String{\"x\"} async fn main(){text=await get();moved=text;print(text);}",
   "async fn get()->Result<u64,String>{Ok(1)} async fn main(){result=await get();moved=result;again=result;}",
   "async fn take(text:String)->u64{1} async fn main(){text=\"x\";result=await take(text);print(text);}",
   "async fn main(){value=await unknown();moved=value;again=value;}",
  ]{
   assert!(check(&parse(source).unwrap()).iter().any(|error|error.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn awaited_containers_keep_owned_element_kinds_in_loop_analysis(){
  let ast=parse(r#"
   async fn get()->Vec<String>{return vec_new();}
   async fn main(flag:bool){
    values=await get();
    while flag{item=vec_remove(values,0),moved=item,print(item)}
   }
  "#).unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="UseAfterMove"));
 }
 #[test]
 fn auto_readonly_borrows_for_std_and_user_helpers(){
  let ast=parse(r#"
   fn inspect(s:String)->u64{return len(s);}
   fn check_prefix(s:String,p:String)->bool{return str_starts_with(s,p) andalso len(s)>0;}
   fn main()->u64{
    doc:String="hello";
    a=std::json::get(doc,"a");
    b=std::json::get(doc,"b");
    p:String="he";
    ok=check_prefix(doc,p);
    n=inspect(doc)+inspect(doc)+inspect(p);
    if ok -> begin return n; end end
    return 0;
   }
  "#).unwrap();
  let errors=check(&ast);
  assert!(errors.is_empty(),"{errors:?}");

  // Consuming helpers that return or store an owned parameter still move it.
  let consuming=parse(r#"
   fn take(s:String)->String{return s;}
   fn main()->String{
    s:String="hi";
    a=take(s);
    b=take(s);
    return a;
   }
  "#).unwrap();
  assert!(check(&consuming).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn field_level_partial_moves_allow_disjoint_fields_and_reinit(){
  let disjoint=parse(r#"
   struct Pair{left:String,right:String}
   fn take(s:String)->String{return s;}
   fn main()->String{
    p=Pair{left:"a",right:"b"};
    a=take(p.left);
    b=take(p.right);
    return str_concat(a,b);
   }
  "#).unwrap();
  assert!(check(&disjoint).is_empty(),"{:?}",check(&disjoint));

  let reinit=parse(r#"
   struct Pair{left:String,right:String}
   fn take(s:String)->String{return s;}
   fn take_pair(p:Pair)->String{return p.left;}
   fn main()->String{
    p=Pair{left:"a",right:"b"};
    _a=take(p.left);
    p.left="fresh";
    return take_pair(p);
   }
  "#).unwrap();
  assert!(check(&reinit).is_empty(),"{:?}",check(&reinit));

  let same_field=parse(r#"
   struct Pair{left:String,right:String}
   fn take(s:String)->String{return s;}
   fn main()->String{
    p=Pair{left:"a",right:"b"};
    _a=take(p.left);
    return take(p.left);
   }
  "#).unwrap();
  assert!(check(&same_field).iter().any(|e|e.code=="UseAfterMove"));

  let whole_after_partial=parse(r#"
   struct Pair{left:String,right:String}
   fn take(s:String)->String{return s;}
   fn take_pair(p:Pair)->String{return p.right;}
   fn main()->String{
    p=Pair{left:"a",right:"b"};
    _a=take(p.left);
    return take_pair(p);
   }
  "#).unwrap();
  assert!(check(&whole_after_partial).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn map_pattern_in_loop_does_not_move_map(){
  let ast=parse(r#"
   fn main()->i64{
    m:Map<String,i64>=#{"k1"=>10,"k2"=>20};
    k="k2";
    acc=0;
    i=0;
    while i<10{
     acc=acc+case m of #{k:=v}->v;_->0 end,
     i=i+1
    }
    return acc;
   }
  "#).unwrap();
  let errors=check(&ast);
  assert!(errors.is_empty(),"{errors:?}");
 }
}
