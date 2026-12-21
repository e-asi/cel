//! Checked nominal layouts and a separate transitive Copy classification.
use std::collections::{HashMap,HashSet};
use celc_parser::{EnumVariant,Item,Parameter,Program,Type,TypeDecl,VOID_TYPE};
use crate::{Diagnostic,Ty,err};
use celc_parser::narrow::NarrowInt;
use celc_parser::value_limits;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct InlineLayout{pub size:usize,pub align:usize,pub depth:usize}
#[derive(Clone,Debug,Default)]
pub struct AggregateTypes{
 definitions:HashMap<String,TypeDecl>,
 layouts:HashMap<String,InlineLayout>,
 copy_names:HashSet<String>,
}
#[derive(Clone,Copy)]
struct TypeInfo{layout:InlineLayout,copy:bool}
pub struct EnumConstructor<'a>{pub enum_name:&'a str,pub payload:Option<&'a Type>}
fn name(decl:&TypeDecl)->&str{
 match decl{TypeDecl::Struct(s)=>&s.name,TypeDecl::Enum(e)=>&e.name}
}
fn align_up(size:usize,align:usize)->Result<usize,Diagnostic>{
 size.checked_add(align-1).map(|n|n&!(align-1))
  .ok_or_else(||err("AggregateLayout","inline layout overflow"))
}
fn max_type_depth()->Result<usize,Diagnostic>{
 value_limits::max_type_depth().map_err(|e|err("AggregateDepth",e))
}
fn bounded(layout:InlineLayout)->Result<InlineLayout,Diagnostic>{
 let max_depth=max_type_depth()?;
 if layout.depth>max_depth{return Err(err("AggregateDepth",format!("inline type nesting exceeds configured depth budget ({max_depth})")));}
 let limit=value_limits::max_inline_bytes().map_err(|e|err("AggregateSize",e))?;
 if layout.size>limit{return Err(err("AggregateSize",format!("inline value exceeds configured {limit}-byte layout budget")));}
 Ok(layout)
}
fn tagged(tag_bytes:usize,payloads:&[InlineLayout])->Result<InlineLayout,Diagnostic>{
 let align=payloads.iter().map(|p|p.align).max().unwrap_or(1).max(tag_bytes);
 let size=payloads.iter().map(|p|p.size).max().unwrap_or(0);
 let depth=payloads.iter().map(|p|p.depth).max().unwrap_or(0)+1;
 let end=align_up(tag_bytes,align)?.checked_add(size)
  .ok_or_else(||err("AggregateLayout","inline enum size overflow"))?;
 bounded(InlineLayout{size:align_up(end,align)?,align,depth})
}
fn sequence(element:InlineLayout,count:Option<usize>)->Result<InlineLayout,Diagnostic>{
 if element.size==0{return Err(err("SequenceElementLayout","array/slice elements require nonzero value storage"));}
 let (size,align)=if let Some(count)=count{
  let size=element.size.checked_mul(count).ok_or_else(||err("ArrayLayout","array layout overflow"))?;
  (size,element.align)
 }else{
  // Slice<T> uses a dynamic heap-backed storage reference, not a fixed inline snapshot.
  (8,8)
 };
 bounded(InlineLayout{size,align,depth:element.depth+1})
}
fn array_count(ty:&Type)->Option<usize>{
 if !ty.arguments.is_empty(){return None;}
 ty.name.parse::<usize>().ok().filter(|n|*n<=isize::MAX as usize)
}
fn tuple_layout(children:impl IntoIterator<Item=InlineLayout>)->Result<InlineLayout,Diagnostic>{
 let(mut size,mut align,mut depth)=(0usize,1usize,0usize);
 for child in children{
  size=align_up(size,child.align)?.checked_add(child.size)
   .ok_or_else(||err("AggregateLayout","tuple layout overflow"))?;
  align=align.max(child.align);depth=depth.max(child.depth);
 }
 bounded(InlineLayout{size:align_up(size,align)?,align,depth:depth+1})
}
fn map_key_with_types(types:&AggregateTypes,ty:&Type,depth:usize)->bool{
 if depth>value_limits::max_type_depth().unwrap_or(value_limits::DEFAULT_MAX_TYPE_DEPTH){return false;}
 match (ty.name.as_str(),ty.arguments.as_slice()){
  ("i64"|"u64"|"bool"|"atom"|"String"|"string"|"Text",[])=>true,
  (celc_parser::TUPLE_TYPE,args)=>!args.is_empty()&&args.iter().all(|a|map_key_with_types(types,a,depth+1)),
  (name,[])=>types.struct_fields(name).is_some_and(|fields|!fields.is_empty()&&fields.iter().all(|f|map_key_with_types(types,&f.ty,depth+1))),
  _=>false,
 }
}
fn map_layout(key:InlineLayout,value:InlineLayout)->Result<InlineLayout,Diagnostic>{
 let align=key.align.max(value.align);
 let end=align_up(key.size,value.align)?.checked_add(value.size)
  .ok_or_else(||err("MapEntryLayout","Map entry layout overflow"))?;
 let size=align_up(end,align)?;
 if size==0{return Err(err("MapEntryLayout","Map entries require nonzero aligned storage"));}
 let depth=key.depth.max(value.depth)+1;
 // Entry storage is dynamic, but its layout must still be representable.
 bounded(InlineLayout{size,align,depth})?;
 bounded(InlineLayout{size:8,align:8,depth})
}
impl AggregateTypes{
 pub fn build(program:&Program)->(Self,Vec<Diagnostic>){
  let mut result=Self::default();
  result.definitions.insert("Json".into(),celc_parser::value_builtins::json_type());
  let mut errors=Vec::new();
  let mut invalid=HashSet::new();
  let item_names=program.items.iter().map(|item|match item{
   Item::Function(f)=>f.name.as_str(),Item::Actor(a)=>a.name.as_str(),
  }).collect::<HashSet<_>>();
  for decl in &program.types{
   let key=name(decl);
   if matches!(key,"i64"|"u64"|"i128"|"u128"|"f32"|"f64"|"bool"|"atom"|"char"|"String"|"string"|"Text"|"unit"|VOID_TYPE|"Option"|"Result"|"Array"|"Slice"|"Vec"|"Map"|"Binary")||
      item_names.contains(key)||result.definitions.contains_key(key){
    errors.push(err("DuplicateType",format!("reserved or duplicate type name {key}")));
    invalid.insert(key.to_owned());
   }
   result.definitions.insert(key.to_owned(),decl.clone());
  }
  let mut cache=HashMap::new();
  let mut keys=result.definitions.keys().cloned().collect::<Vec<_>>();
  keys.sort();
  for key in keys{
   match result.layout_decl(&key,&invalid,&mut HashSet::new(),&mut cache){
    Ok(info)=>{
     if info.copy{result.copy_names.insert(key.clone());}
     result.layouts.insert(key,info.layout);
    }
    Err(error)=>errors.push(error),
   }
  }
  (result,errors)
 }
 fn layout_decl(&self,key:&str,invalid:&HashSet<String>,visiting:&mut HashSet<String>,
  cache:&mut HashMap<String,Result<TypeInfo,Diagnostic>>
 )->Result<TypeInfo,Diagnostic>{
  if invalid.contains(key){return Err(err("InvalidAggregate",format!("invalid type declaration {key}")));}
  if let Some(cached)=cache.get(key){return cached.clone();}
  let max_depth=max_type_depth()?;
  if visiting.len()>max_depth{return Err(err("AggregateDepth",format!("inline type nesting exceeds configured depth budget ({max_depth})")));}
  if !visiting.insert(key.to_owned()){
   return Err(err("RecursiveAggregate",format!("recursive by-value type {key}")));
  }
  let computed=(||{
   let decl=self.definitions.get(key)
    .ok_or_else(||err("UnknownType",format!("unknown type {key}")))?;
   let mut seen=HashSet::new();
   let mut copy=true;
   let layout=match decl{
    TypeDecl::Struct(s)=>{
     if s.fields.is_empty(){
      return Err(err("AggregateFieldCount",format!("struct {key} requires at least one field")));
     }
     let mut size=0usize;let mut align=1usize;let mut depth=0usize;
     for field in &s.fields{
      if !seen.insert(&field.name){return Err(err("DuplicateField",format!("duplicate field {key}.{}",field.name)));}
      let info=self.layout_type(&field.ty,invalid,visiting,cache)?;
      copy&=info.copy;
      let child=info.layout;
      align=align.max(child.align);depth=depth.max(child.depth);
      size=align_up(size,child.align)?.checked_add(child.size)
       .ok_or_else(||err("AggregateLayout","inline struct size overflow"))?;
      bounded(InlineLayout{size,align,depth:depth+1})?;
     }
     InlineLayout{size:align_up(size,align)?,align,depth:depth+1}
    }
    TypeDecl::Enum(e)=>{
     if e.variants.is_empty()||u32::try_from(e.variants.len()).is_err(){
      return Err(err("AggregateVariantCount",format!("enum {key} requires at least one variant")));
     }
     let mut payloads=Vec::new();
     for variant in &e.variants{
      if !seen.insert(&variant.name){return Err(err("DuplicateVariant",format!("duplicate variant {key}::{}",variant.name)));}
      if let Some(payload)=&variant.payload{
       let info=self.layout_type(payload,invalid,visiting,cache)?;
       copy&=info.copy;
       payloads.push(info.layout);
      }
     }
     let tag_bytes=if e.variants.len()>256{4}else{1};
     tagged(tag_bytes,&payloads)?
    }
   };
   let layout=bounded(layout)?;
   Ok(TypeInfo{layout,copy})
  })();
  visiting.remove(key);
  cache.insert(key.to_owned(),computed.clone());
  computed
 }
 fn layout_type(&self,ty:&Type,invalid:&HashSet<String>,visiting:&mut HashSet<String>,
  cache:&mut HashMap<String,Result<TypeInfo,Diagnostic>>
 )->Result<TypeInfo,Diagnostic>{
  let scalar=|size,align,copy|Ok(TypeInfo{layout:InlineLayout{size,align,depth:0},copy});
  match (ty.name.as_str(),ty.arguments.as_slice()){
   ("i64"|"u64"|"f64"|"atom",[])=>scalar(8,8,true),("f32",[])=>scalar(4,4,true),("bool",[])=>scalar(1,1,true),
   ("i128"|"u128",[])=>scalar(16,8,true),("char",[])=>scalar(4,4,true),
   (name,[]) if NarrowInt::from_name(name).is_some()=>{
    let bytes=(NarrowInt::from_name(name).unwrap().bits()/8) as usize;scalar(bytes,bytes,true)
   },
   (celc_parser::TUPLE_TYPE,args) if !args.is_empty()=>{
    let elements=args.iter().map(|element|self.layout_type(element,invalid,visiting,cache)).collect::<Result<Vec<_>,_>>()?;
    Ok(TypeInfo{layout:tuple_layout(elements.iter().map(|element|element.layout))?,copy:elements.iter().all(|element|element.copy)})
   },
   ("String"|"string"|"Text"|"Binary",[])=>scalar(8,8,false),
   ("Owned",[_])=>scalar(8,8,false),
   ("Map",[key,value])=>{
    if !map_key_with_types(self,key,0){return Err(err("MapKeyType","Map keys must be i64, u64, bool, atom, String, or a pure-value tuple/struct of them"));}
    let key=self.layout_type(key,invalid,visiting,cache)?.layout;
    let value=self.layout_type(value,invalid,visiting,cache)?.layout;
    Ok(TypeInfo{layout:map_layout(key,value)?,copy:false})
   }
   ("Vec",[element])=>{
    let child=self.layout_type(element,invalid,visiting,cache)?.layout;
    if child.size==0{return Err(err("VectorElementType","Vec elements require nonzero value storage"));}
    Ok(TypeInfo{layout:bounded(InlineLayout{size:8,align:8,depth:child.depth+1})?,copy:false})
   }
   ("Option",[payload])=>{
    let child=self.layout_type(payload,invalid,visiting,cache)?;
    Ok(TypeInfo{layout:tagged(1,&[child.layout])?,copy:child.copy})
   }
   ("Result",[ok,error])=>{
    let ok=self.layout_type(ok,invalid,visiting,cache)?;
    let error=self.layout_type(error,invalid,visiting,cache)?;
    Ok(TypeInfo{layout:tagged(1,&[ok.layout,error.layout])?,copy:ok.copy&&error.copy})
   }
   ("Array",[element,count])=>{
    let child=self.layout_type(element,invalid,visiting,cache)?;
    if !child.copy{return Err(err("NonCopySequenceElement","Array elements must be transitively Copy"));}
    Ok(TypeInfo{layout:sequence(child.layout,Some(array_count(count)
     .ok_or_else(||err("ArrayLength","array length must be a nonnegative representable integer"))?))?,copy:true})
   }
   ("Slice",[element])=>{
    let child=self.layout_type(element,invalid,visiting,cache)?;
    Ok(TypeInfo{layout:sequence(child.layout,None)?,copy:false})
   }
   (key,[]) if self.definitions.contains_key(key)=>
    self.layout_decl(key,invalid,visiting,cache),
   (key,_) if self.definitions.contains_key(key)=>Err(err("TypeArity",
    format!("aggregate {key} does not accept type arguments"))),
   (VOID_TYPE,_)=>Err(err("UnsupportedAggregateField","void can only be used as a return type")),
   ("i64"|"u64"|"bool"|"atom"|"String"|"string"|"Text"|"Vec"|"Map"|"Binary"|"Option"|"Result"|"Array"|"Slice",_)=>Err(err("TypeArity",format!("invalid type arguments for {}",ty.name))),
   _=>Err(err("UnknownType",format!("unsupported or unknown aggregate field type {}",ty.name))),
  }
 }
 pub fn contains(&self,key:&str)->bool{self.definitions.contains_key(key)}
 pub fn is_valid_nominal(&self,key:&str)->bool{self.layouts.contains_key(key)}
 pub fn is_copy_nominal(&self,key:&str)->bool{self.copy_names.contains(key)}
 pub fn layout(&self,key:&str)->Option<InlineLayout>{self.layouts.get(key).copied()}
 pub fn struct_fields(&self,key:&str)->Option<&[Parameter]>{
  if !self.is_valid_nominal(key){return None;}
  match self.definitions.get(key)?{TypeDecl::Struct(s)=>Some(&s.fields),_=>None}
 }
 pub fn enum_variants(&self,key:&str)->Option<&[EnumVariant]>{
  if !self.is_valid_nominal(key){return None;}
  match self.definitions.get(key)?{TypeDecl::Enum(e)=>Some(&e.variants),_=>None}
 }
 pub fn constructor(&self,qualified:&str)->Option<EnumConstructor<'_>>{
  let (key,variant)=qualified.rsplit_once("::")?;
  if !self.is_valid_nominal(key){return None;}
  let TypeDecl::Enum(decl)=self.definitions.get(key)? else{return None;};
  let selected=decl.variants.iter().find(|v|v.name==variant)?;
  Some(EnumConstructor{enum_name:&decl.name,payload:selected.payload.as_ref()})
 }
 pub fn is_copy_type(&self,ty:&Type)->bool{
  self.copy_layout(ty).is_some()
 }
 pub fn copy_layout(&self,ty:&Type)->Option<InlineLayout>{
  fn inner(types:&AggregateTypes,ty:&Type,depth:usize)->Option<InlineLayout>{
   if depth>value_limits::max_type_depth().unwrap_or(value_limits::DEFAULT_MAX_TYPE_DEPTH){return None;}
   match (ty.name.as_str(),ty.arguments.as_slice()){
    ("i64"|"u64"|"f64"|"atom",[])=>Some(InlineLayout{size:8,align:8,depth:0}),
    ("f32"|"char",[])=>Some(InlineLayout{size:4,align:4,depth:0}),
    ("i128"|"u128",[])=>Some(InlineLayout{size:16,align:8,depth:0}),
    (name,[]) if NarrowInt::from_name(name).is_some()=>{
     let bytes=(NarrowInt::from_name(name)?.bits()/8) as usize;Some(InlineLayout{size:bytes,align:bytes,depth:0})
    },
    (celc_parser::TUPLE_TYPE,args)=>tuple_layout(args.iter().map(|element|inner(types,element,depth+1))
     .collect::<Option<Vec<_>>>()?).ok(),
    ("bool",[])=>Some(InlineLayout{size:1,align:1,depth:0}),
    ("Option",[value])=>tagged(1,&[inner(types,value,depth+1)?]).ok(),
    ("Result",[ok,error])=>tagged(1,&[
     inner(types,ok,depth+1)?,inner(types,error,depth+1)?,
    ]).ok(),
    ("Array",[element,count])=>sequence(inner(types,element,depth+1)?,Some(array_count(count)?)).ok(),
    (key,[]) if types.is_copy_nominal(key)=>types.layout(key),_=>None,
   }
  }
  inner(self,ty,0)
 }
 pub fn contains_aggregate(&self,ty:&Ty)->bool{
  match ty{
   Ty::Other(name)=>self.contains(name),
   Ty::Option(inner)=>self.contains_aggregate(inner),
   Ty::Result(ok,error)=>self.contains_aggregate(ok)||self.contains_aggregate(error),
   Ty::Array(..)|Ty::Slice(_)|Ty::Vec(_)|Ty::Map(_,_)|Ty::Binary|Ty::Tuple(_)=>true,
   _=>false,
  }
 }
 pub fn contains_owned(&self,ty:&Ty)->bool{
  match ty{
   Ty::String|Ty::Vec(_)|Ty::Slice(_)|Ty::Map(_,_)|Ty::Binary=>true,
   Ty::Option(value)|Ty::Array(value,_)=>self.contains_owned(value),
   Ty::Result(ok,error)=>self.contains_owned(ok)||self.contains_owned(error),
   Ty::Tuple(elements)=>elements.iter().any(|element|self.contains_owned(element)),
   Ty::Other(name)=>self.is_valid_nominal(name)&&!self.is_copy_nominal(name),
   _=>false,
  }
 }
 /// Function-local values may contain heap-owned payloads. Their handle
 /// layouts never grant Copy to a field, array element or Vec element.
 pub fn value_layout(&self,ty:&Type)->Option<InlineLayout>{
  fn inner(types:&AggregateTypes,ty:&Type,depth:usize)->Option<InlineLayout>{
   if depth>value_limits::max_type_depth().unwrap_or(value_limits::DEFAULT_MAX_TYPE_DEPTH){return None;}
   match (ty.name.as_str(),ty.arguments.as_slice()){
    (celc_parser::TUPLE_TYPE,args)=>tuple_layout(args.iter().map(|element|inner(types,element,depth+1))
     .collect::<Option<Vec<_>>>()?).ok(),
    ("String"|"string"|"Text"|"Binary"|"atom",[])=>Some(InlineLayout{size:8,align:8,depth:0}),
    ("Map",[key,value])=>{
     if !map_key_with_types(types,key,0){return None;}
     map_layout(inner(types,key,depth+1)?,inner(types,value,depth+1)?).ok()
    }
    ("Vec",[element])|("Slice",[element])=>{
     let child=inner(types,element,depth+1)?;
     if child.size==0{return None;}
     bounded(InlineLayout{size:8,align:8,depth:child.depth+1}).ok()
    }
    ("Option",[value])=>tagged(1,&[inner(types,value,depth+1)?]).ok(),
    ("Result",[ok,error])=>tagged(1,&[
     inner(types,ok,depth+1)?,inner(types,error,depth+1)?,
    ]).ok(),
    (key,[]) if types.is_valid_nominal(key)=>types.layout(key),
    _=>types.copy_layout(ty),
   }
  }
  inner(self,ty,0)
 }
 pub fn field_type(&self,nominal:&str,field:&str)->Option<&Type>{
  self.struct_fields(nominal)?.iter().find(|value|value.name==field).map(|value|&value.ty)
 }
 pub fn variant_payload(&self,nominal:&str,qualified:&str)->Option<Option<&Type>>{
  let variant=self.constructor(qualified)?;
  (variant.enum_name==nominal).then_some(variant.payload)
 }
 pub fn enum_patterns_complete<'a>(&self,names:impl Iterator<Item=&'a str>)->bool{
  let seen=names.collect::<HashSet<_>>();
  seen.iter().any(|qualified|{
   let Some((key,_))=qualified.rsplit_once("::") else{return false;};
   self.enum_variants(key).is_some_and(|variants|variants.iter()
    .all(|variant|seen.contains(format!("{key}::{}",variant.name).as_str())))
  })
 }
}
