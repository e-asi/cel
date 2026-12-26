//! Actor recursive type contract: .cer declarations -> exact canonical
//! state and wire argument payloads. This module deliberately does NOT
//! compile nested Actor Handler bodies or change the scalar GuestV1 ABI.
//! WireRegistry still owns the envelope and versioned message routing;
//! tagged Bytes carry their own structural identity and canonical bytes.
//! No raw pointers or cross-CodeImage native aggregate bytes are exposed.
use std::collections::{BTreeMap,HashSet};
use sha2::{Sha256,Digest};
use cel_schema::{Field,Kind,Schema,Value as WireValue};
use cel_wire::{MessageCatalog,MessageDescriptor,WireEnvelope,WireRegistry};
use celc_parser::{Actor,Program,Item,Type,TypeDecl,Expr};
use celc_mir::sum_layout::{ValueShape,Value as InlineValue};
use celc_mir::{owned_boundary,value_wire};
use super::{CodegenError,Result};

const MAGIC:&[u8;8]=b"CELSUM01";
fn error(message:impl Into<String>)->CodegenError{CodegenError(message.into())}
fn type_shape(ty:&Type,definitions:&[TypeDecl])->Result<ValueShape>{
 let shape=ValueShape::parse_with_defs(ty,definitions).map_err(|e|error(format!("Actor recursive field type: {}",e.0)))?;
 require_actor_shape(&shape)?;
 Ok(shape)
}
fn require_actor_shape(shape:&ValueShape)->Result<()>{
 shape.layout().map(|_|()).map_err(|failure|error(failure.0))
}
fn kind(shape:&ValueShape)->Kind{
 match shape{
  ValueShape::I64=>Kind::I64,ValueShape::U64=>Kind::U64,
  ValueShape::Bool=>Kind::Bool,
  ValueShape::Narrow(_)|ValueShape::Wide(_)|ValueShape::Float(_)|ValueShape::Char=>Kind::Bytes,
  ValueShape::Option(_)|ValueShape::Result(_,_)|
  ValueShape::Struct{..}|ValueShape::Enum{..}|
  ValueShape::Text|ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>Kind::Bytes,
 }
}
fn scoped_name(name:&str)->Result<()>{
 if name.is_empty()||
    !name.as_bytes()[0].is_ascii_alphabetic()&&name.as_bytes()[0]!=b'_'||
    !name.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_'){
  return Err(error(format!("invalid Actor contract symbol: {name}")));
 }
 Ok(())
}
fn shape_descriptor(shape:&ValueShape)->Result<String>{
 let descriptor=if shape.contains_heap(){value_wire::descriptor(shape).map_err(|e|error(e.0))?}
 else{shape.descriptor().map_err(|e|error(e.0))?};
 Ok(descriptor)
}
fn admit_metadata(name:&str,shape:Option<&ValueShape>,bytes:&mut usize)->Result<()>{
 let shape_bytes=shape.map(shape_descriptor).transpose()?.map_or(0,|descriptor|descriptor.len());
 *bytes=bytes.checked_add(name.len()).and_then(|size|size.checked_add(shape_bytes))
  .and_then(|size|size.checked_add(64)).ok_or_else(||error("Actor type directory size overflow"))?;
 let _ = bytes; Ok(())
}
/// A carrier that cannot be interpreted as a different shape merely
/// because its native inline bytes have the same length.
/// Precompute the portable wire digest for a validated heap-containing Actor
/// shape without `Owned<T>` carriers. Returns `None` for non-heap or carrier
/// shapes (which use scalar/tagged/freezing paths).
pub fn precompute_portable_digest(shape:&ValueShape)->Option<[u8;16]>{
 require_actor_shape(shape).ok()?;
 if !shape.contains_heap()||owned_boundary::contains_carrier(shape){return None;}
 let desc=value_wire::descriptor(shape).ok()?;
 if owned_boundary::descriptor_has_carrier(&desc){return None;}
 Some(value_wire::descriptor_digest(desc.as_bytes()))
}
/// Fast-path `encode_typed` using a precomputed portable wire digest.
#[inline]
pub fn encode_typed_with_digest(shape:&ValueShape,digest:Option<&[u8;16]>,value:&InlineValue)->Result<WireValue>{
 if let Some(d)=digest{
  return value_wire::encode_digested(shape,d,value).map(WireValue::Bytes)
   .map_err(|e|error(format!("Actor portable encoding: {}",e.0)));
 }
 encode_typed(shape,value)
}
pub fn encode_typed(shape:&ValueShape,value:&InlineValue)->Result<WireValue>{
 require_actor_shape(shape)?;
 // An `Owned<T>` carrier contains no heap value, but its u64 is a
 // process-local handle: it must take the portable path and be frozen.
 if shape.contains_heap()||owned_boundary::contains_carrier(shape){
  return value_wire::encode(shape,value).map(WireValue::Bytes)
   .map_err(|e|error(format!("Actor portable encoding: {}",e.0)));
 }
 if matches!(shape,ValueShape::I64|ValueShape::U64|ValueShape::Bool){
  return match (shape,value){
   (ValueShape::I64,InlineValue::I64(n))=>Ok(WireValue::I64(*n)),
   (ValueShape::U64,InlineValue::U64(n))=>Ok(WireValue::U64(*n)),
   (ValueShape::Bool,InlineValue::Bool(b))=>Ok(WireValue::Bool(*b)),
   _=>Err(error("Actor scalar value has incompatible type")),
  };
 }
 let (descriptor,data)=shape.encode_with_descriptor(value)
  .map_err(|e|error(format!("Actor tagged encoding: {}",e.0)))?;
 let d=descriptor.as_bytes();
 let dlen=u16::try_from(d.len()).map_err(|_|error("Actor type descriptor too long"))?;
 let len=u16::try_from(data.len()).map_err(|_|error("Actor inline value too large"))?;
 let total=MAGIC.len()+2+2+d.len()+data.len();
 let mut out=Vec::with_capacity(total);
 out.extend_from_slice(MAGIC);
 out.extend_from_slice(&dlen.to_le_bytes());
 out.extend_from_slice(&len.to_le_bytes());
 out.extend_from_slice(d);
 out.extend_from_slice(&data);
 Ok(WireValue::Bytes(out))
}
/// Validate the shape independently at each message/state boundary,
/// including all inner discriminants and zeroed inactive payloads.
/// This is structural type checking, not authentication or a MAC.
pub fn decode_typed(shape:&ValueShape,carrier:&WireValue)->Result<InlineValue>{
 require_actor_shape(shape)?;
 if shape.contains_heap()||owned_boundary::contains_carrier(shape){
  let WireValue::Bytes(bytes)=carrier else{return Err(error("Actor Owned carrier must use portable bytes"));};
  // Before boundary freezing the same shape used the tagged inline codec.
  // Its payload is a raw handle, not a frozen value tree.
  if owned_boundary::contains_carrier(shape)&&bytes.starts_with(MAGIC.as_slice()){
   return Err(error(owned_boundary::LEGACY_CARRIER_MESSAGE));
  }
  return value_wire::decode(shape,bytes).map_err(|e|error(format!("Actor portable payload rejected: {}",e.0)));
 }
 match (shape,carrier){
  (ValueShape::I64,WireValue::I64(n))=>Ok(InlineValue::I64(*n)),
  (ValueShape::U64,WireValue::U64(n))=>Ok(InlineValue::U64(*n)),
  (ValueShape::Bool,WireValue::Bool(b))=>Ok(InlineValue::Bool(*b)),
  (ValueShape::I64|ValueShape::U64|ValueShape::Bool,_)=>{
   Err(error("Actor scalar carrier kind mismatch"))
  }
  (_,WireValue::Bytes(bytes))=>{
   if bytes.len()<12||&bytes[..8]!=MAGIC{
    return Err(error("invalid Actor tagged carrier header"));
   }
   let dlen=u16::from_le_bytes([bytes[8],bytes[9]]) as usize;
   let len=u16::from_le_bytes([bytes[10],bytes[11]]) as usize;
   let end=12usize.checked_add(dlen).and_then(|n|n.checked_add(len))
    .ok_or_else(||error("Actor tagged carrier length overflow"))?;
   if end!=bytes.len(){return Err(error("Actor tagged carrier length mismatch"));}
   let descriptor=std::str::from_utf8(&bytes[12..12+dlen])
    .map_err(|_|error("Actor tagged descriptor is not UTF-8"))?;
   shape.decode_with_descriptor(descriptor,&bytes[12+dlen..])
    .map_err(|e|error(format!("Actor typed payload rejected: {}",e.0)))
  }
  _=>Err(error("Actor nested carrier must use canonical bytes")),
 }
}
fn from_expr(shape:&ValueShape,expr:&Expr)->Result<InlineValue>{
 value_wire::constant_value(shape,expr).map_err(|e|error(format!("Actor state initializer: {}",e.0)))
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TypedField{
 pub id:u32,pub name:String,pub shape:ValueShape,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct HandlerContract{
 pub id:u32,pub name:String,
 pub arguments:Vec<TypedField>,
 pub output:Option<ValueShape>,
}
/// Exact per-Actor type table. Keep this artifact with the signed
/// CodeImage and message catalog; Kind::Bytes alone is insufficient
/// for version compatibility or safe dispatch.
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum TypedReply{
 Success(Option<InlineValue>),
 Failure(cel_wire::ResponseStatus),
}
pub struct ActorTypeContract{
 pub actor_type_id:u128,
 pub version:u32,
 pub state_schema:Schema,
 pub state_initial:WireValue,
 pub catalog:MessageCatalog,
 pub state:Vec<TypedField>,
 pub handlers:Vec<HandlerContract>,
 /// Validated once during compilation, aligned with sorted catalog.
 handler_schemas:Vec<Schema>,
 pub directory:Vec<u8>,
 pub directory_hash:[u8;32],
}
fn field_dir(field:&TypedField)->Result<WireValue>{
 Ok(WireValue::Record(BTreeMap::from([
  (1,WireValue::U64(field.id as u64)),
  (2,WireValue::Text(field.name.clone())),
  (3,WireValue::Text(shape_descriptor(&field.shape)?)),
 ])))
}
impl ActorTypeContract{
 /// Compile typed state/message *schemas* from the Actor syntax.
 /// Handler execution for recursive payloads is intentionally not
 /// claimed here: the current scalar/LLVM guest compiler rejects it.
 pub fn compile(program:&Program,name:&str,version:u32)->Result<Self>{
  Self::compile_profile(program,name,version,false)
 }
 /// Metadata for the explicitly managed async Actor driver. No native
 /// execution or automatic effect submission follows from this contract.
 pub fn compile_async_vm(program:&Program,name:&str,version:u32)->Result<Self>{
  Self::compile_profile(program,name,version,true)
 }
 fn compile_profile(program:&Program,name:&str,version:u32,allow_async:bool)->Result<Self>{
  let mut declarations=HashSet::new();
  for definition in &program.types{
   let name=match definition{TypeDecl::Struct(value)=>&value.name,TypeDecl::Enum(value)=>&value.name};
   if !declarations.insert(name){return Err(error("duplicate Actor contract type declaration"));}
   type_shape(&Type{name:name.clone(),arguments:Vec::new()},&program.types)?;
  }
  if version==0{return Err(error("Actor contract version must be nonzero"));}
  if !program.imports.is_empty(){
   return Err(error("Actor contract requires a fully linked program"));
  }
  let actor=program.items.iter().find_map(|item|match item{
   Item::Actor(a) if a.name==name=>Some(a),_=>None,
  }).ok_or_else(||error(format!("Actor {name} does not exist")))?;
  Self::from_actor(program,actor,version,allow_async)
 }
 fn from_actor(program:&Program,actor:&Actor,version:u32,allow_async:bool)->Result<Self>{
  scoped_name(&actor.name)?;
  if !actor.params.is_empty()||!actor.upgrades.is_empty(){
   return Err(error("recursive Actor contract requires no constructor or upgrade block yet"));
  }
  let mut hasher=Sha256::new();
  hasher.update(b"cel.Actor.type_id.v1\0");
  hasher.update(program.module.as_deref().unwrap_or("").as_bytes());
  hasher.update(b"\0");hasher.update(actor.name.as_bytes());
  let digest:[u8;32]=hasher.finalize().into();
  let actor_type_id=u128::from_le_bytes(digest[..16].try_into()
   .expect("sha256 has sufficient bytes"));
  let mut state=Vec::new();
  let mut fields=Vec::new();
  let mut defaults=BTreeMap::new();
  let mut state_ids=HashSet::new();
  let mut state_names=HashSet::new();
  let mut metadata_bytes=0usize;admit_metadata(&actor.name,None,&mut metadata_bytes)?;
  let mut initial_bytes=5usize;
  for field in &actor.state{
   scoped_name(&field.name)?;
   if !state_names.insert(field.name.clone()){
    return Err(error("duplicate Actor state field name"));
   }
   let id=field.id.ok_or_else(||error("Actor state requires stable @id"))?;
   if id==0||!state_ids.insert(id){
    return Err(error("Actor state IDs must be unique and nonzero"));
   }
   let shape=type_shape(&field.ty,&program.types)?;
   admit_metadata(&field.name,Some(&shape),&mut metadata_bytes)?;
   let value=from_expr(&shape,&field.initial)?;
   let default=encode_typed(&shape,&value)?;
   let size=cel_schema::encode(&default).map_err(|e|error(format!("Actor default encoding: {e:?}")))?.len();
   initial_bytes=initial_bytes.checked_add(4).and_then(|bytes|bytes.checked_add(size))
    .ok_or_else(||error("Actor state default size overflow"))?;
   let _ = initial_bytes;
   defaults.insert(id,default.clone());
   fields.push(Field{
    id,name:field.name.clone(),kind:kind(&shape),
    default:Some(default),
   });
   state.push(TypedField{id,name:field.name.clone(),shape});
  }
  state.sort_by_key(|field|field.id);
  fields.sort_by_key(|field|field.id);
  let state_schema=Schema{type_id:actor_type_id,version,fields};
  state_schema.validate_definition()
   .map_err(|e|error(format!("Actor state schema: {e:?}")))?;
  let state_initial=WireValue::Record(defaults);
  let mut handlers=Vec::new();
  let mut messages=Vec::new();
  let mut names=HashSet::new();
  let mut ids=HashSet::new();
  for handler in &actor.handlers{
   scoped_name(&handler.name)?;
   admit_metadata(&handler.name,None,&mut metadata_bytes)?;
   if handler.is_async&&!allow_async||!handler.type_params.is_empty(){
    return Err(error("recursive Actor contract currently requires concrete sync Handlers"));
   }
   let id=handler.message_id.ok_or_else(||
    error("Actor Handler requires stable on @id")
   )?;
   if id==0||!ids.insert(id)||!names.insert(handler.name.clone()){
    return Err(error("duplicate or invalid Actor Handler ID/name"));
   }
   let mut params=Vec::new();
   let mut wire_args=Vec::new();
   let mut param_names=HashSet::new();
   for (i,param) in handler.params.iter().enumerate(){
    scoped_name(&param.name)?;
    if param.name=="state"||!param_names.insert(param.name.clone()){
     return Err(error("invalid or duplicate Handler parameter"));
    }
    let shape=type_shape(&param.ty,&program.types)?;
    admit_metadata(&param.name,Some(&shape),&mut metadata_bytes)?;
    let id=u32::try_from(i+1).map_err(|_|error("too many Handler arguments"))?;
    wire_args.push(Field{
     id,name:param.name.clone(),kind:kind(&shape),default:None
    });
    params.push(TypedField{id,name:param.name.clone(),shape});
   }
   let output=handler.output.as_ref().map(|ty|type_shape(ty,&program.types)).transpose()?;
   if let Some(shape)=&output{admit_metadata("",Some(shape),&mut metadata_bytes)?;}
   messages.push(MessageDescriptor{
    id,name:handler.name.clone(),arguments:wire_args,
    output:output.as_ref().map(kind),
   });
   handlers.push(HandlerContract{
    id,name:handler.name.clone(),arguments:params,output
   });
  }
  handlers.sort_by_key(|h|h.id);
  messages.sort_by_key(|m|m.id);
  let catalog=MessageCatalog{actor_type_id,version,messages};
  let handler_schemas=catalog.messages.iter().map(|m|Schema{
   type_id:actor_type_id,version,fields:m.arguments.clone()
  }).collect::<Vec<_>>();
  catalog.validate()
   .map_err(|e|error(format!("Actor message catalog: {e:?}")))?;
  let state_directory=state.iter().map(field_dir).collect::<Result<Vec<_>>>()?;
  let mut handler_directory=Vec::new();
  for handler in &handlers{
   let arguments=handler.arguments.iter().map(field_dir)
    .collect::<Result<Vec<_>>>()?;
   handler_directory.push(WireValue::Record(BTreeMap::from([
    (1,WireValue::U64(handler.id as u64)),
    (2,WireValue::Text(handler.name.clone())),
    (3,WireValue::Array(arguments)),
    (4,handler.output.as_ref().map(shape_descriptor).transpose()?
     .map(WireValue::Text).unwrap_or(WireValue::Null)),
   ])));
  }
  let directory=cel_schema::encode(&WireValue::Record(BTreeMap::from([
   (1,WireValue::Bytes(actor_type_id.to_le_bytes().to_vec())),
   (2,WireValue::U64(version as u64)),
   (3,WireValue::Array(state_directory)),
   (4,WireValue::Array(handler_directory)),
  ]))).map_err(|e|error(format!("Actor type directory: {e:?}")))?;
  let directory_hash:[u8;32]=Sha256::digest(&directory).into();
  let result=Self{
   actor_type_id,version,state_schema,state_initial,catalog,
   state,handlers,handler_schemas,directory,directory_hash,
  };
  result.validate_state(&result.state_initial)?;
  Ok(result)
 }
 fn handler_schema(&self,id:u32)->Result<&Schema>{
  let index=self.catalog.messages.binary_search_by_key(&id,|m|m.id)
   .map_err(|_|error("missing registered Handler schema"))?;
  self.handler_schemas.get(index)
   .ok_or_else(||error("unindexed registered Handler schema"))
 }
 fn handler(&self,id:u32)->Result<&HandlerContract>{
  self.handlers.binary_search_by_key(&id,|h|h.id)
   .ok().map(|index|&self.handlers[index])
   .ok_or_else(||error("unknown typed Actor Handler ID"))
 }
 /// Validate full nested type identity after schema materialization,
 /// not merely Kind::Bytes.
 pub fn validate_state(&self,input:&WireValue)->Result<WireValue>{
  let completed=self.state_schema.materialize(input)
   .map_err(|e|error(format!("Actor state schema invalid: {e:?}")))?;
  self.validate_materialized_state(completed)
 }
 fn validate_materialized_state(&self,completed:WireValue)->Result<WireValue>{
  let WireValue::Record(values)=&completed else{unreachable!()};
  for field in &self.state{
   decode_typed(&field.shape,values.get(&field.id)
    .ok_or_else(||error("Actor state field missing"))?)?;
  }
  Ok(completed)
 }
 /// Strict field lookup and canonical decode. The caller must pass
 /// a state matching this exact Actor type/version, not raw inline bytes.
 pub fn read_state_field(
  &self,input:&WireValue,id:u32
 )->Result<InlineValue>{
  let completed=self.validate_state(input)?;
  let field=self.state.binary_search_by_key(&id,|f|f.id)
   .ok().and_then(|i|self.state.get(i))
   .ok_or_else(||error("unknown typed Actor state field ID"))?;
  let WireValue::Record(values)=completed else{unreachable!()};
  decode_typed(&field.shape,values.get(&id)
   .ok_or_else(||error("typed Actor state field absent"))?)
 }
 /// Produce a new validated state only after ALL typed updates have
 /// passed; no caller-owned state or guest memory is modified on error.
 /// This is a local value transaction, NOT a distributed commit.
 pub fn apply_state_patch(
  &self,current:&WireValue,changes:&[(u32,InlineValue)]
 )->Result<WireValue>{
  let source=self.validate_state(current)?;
  let WireValue::Record(mut values)=source else{unreachable!()};
  let mut seen=HashSet::new();
  for (index,(id,typed)) in changes.iter().enumerate(){
   let duplicate=if changes.len()<=16{changes[..index].iter().any(|(previous,_)|previous==id)}else{!seen.insert(*id)};
   if duplicate{
    return Err(error("duplicate Actor state field in one patch"));
   }
   let field=self.state.binary_search_by_key(id,|f|f.id)
    .ok().and_then(|i|self.state.get(i))
    .ok_or_else(||error("unknown Actor state patch field ID"))?;
   let value=encode_typed(&field.shape,typed)?;
   values.insert(*id,value);
  }
  let completed=self.state_schema.materialize_owned(WireValue::Record(values))
   .map_err(|e|error(format!("Actor state schema invalid: {e:?}")))?;
  self.validate_materialized_state(completed)
 }
 /// Refuse shape changes even when both native layouts have identical
 /// sizes; changing the meaning of a state/argument field requires an
 /// explicit new ID or migration, not silent reinterpretation as Bytes.
 pub fn require_additive(&self,newer:&Self)->Result<()>{
  self.require_upgrade_handlers(newer)?;
  for field in &self.state{
   if newer.state.binary_search_by_key(&field.id,|v|v.id).ok()
    .and_then(|index|newer.state.get(index))!=Some(field){
    return Err(error(format!("Actor state field {} changed shape",field.id)));
   }
  }
  Ok(())
 }
 pub fn require_upgrade_handlers(&self,newer:&Self)->Result<()>{
  if self.actor_type_id!=newer.actor_type_id||newer.version<=self.version{
   return Err(error("Actor contract version or identity mismatch"));
  }
  // These tables are public contract data. Verify their ordering and
  // identity uniqueness before relying on binary search/high-water logic.
  fn validate_ids<'a>(kind:&str,members:impl Iterator<Item=(u32,&'a str)>)->Result<()>{
   let mut previous=0;
   let mut names=std::collections::HashSet::new();
   for (id,name) in members{
    if id<=previous||name.is_empty()||!names.insert(name){
     return Err(error(format!("invalid {kind} stable ID table: {name} ({id})")));
    }
    previous=id;
   }
   Ok(())
  }
  for contract in [self,newer]{
   validate_ids("Actor state",contract.state.iter().map(|f|(f.id,f.name.as_str())))?;
   validate_ids("Actor Handler",contract.handlers.iter().map(|h|(h.id,h.name.as_str())))?;
  }
  // A source rename is a removal plus a new field, not permission
  // to reinterpret an existing field ID as a different logical member.
  // Preserve names' IDs even during explicit state migration. New
  // members must allocate above the immediately preceding high water.
  let old_names:std::collections::HashMap<_,_>=self.state.iter().map(|field|(field.name.as_str(),field.id)).collect();
  let high_water=self.state.last().map_or(0,|field|field.id);
  for field in &newer.state{
   match old_names.get(field.name.as_str()){
    Some(id) if *id!=field.id=>return Err(error(format!("Actor state field {} changed stable ID",field.name))),
    None if field.id<=high_water=>return Err(error(format!("Actor state field {} reuses an existing or retired ID {}",field.name,field.id))),
    _=>{}
   }
  }
  let handler_high_water=self.handlers.last().map_or(0,|handler|handler.id);
  for next in &newer.handlers{
   if next.id<=handler_high_water&&self.handlers.binary_search_by_key(&next.id,|h|h.id).is_err(){
    return Err(error(format!("Actor Handler {} reuses a retired message ID {}",next.name,next.id)));
   }
  }
  for previous in &self.handlers{
   let next=newer.handler(previous.id)?;
   if next.name!=previous.name||next.output!=previous.output||
      next.arguments!=previous.arguments{
    return Err(error(format!("Actor message {} changed type",previous.id)));
   }
  }
  Ok(())
 }
 /// State migration remains additive. The target schema fills new
 /// fields from its own canonical defaults, then every nested payload
 /// is revalidated against the target exact types.
 pub fn migrate_state(&self,newer:&Self,old:&WireValue)->Result<WireValue>{
  self.require_additive(newer)?;
  let current=self.validate_state(old)?;
  let migrated=self.state_schema.adapt(&newer.state_schema,&current)
   .map_err(|e|error(format!("Actor state additive migration: {e:?}")))?;
  newer.validate_state(&migrated)
 }
 /// Check an externally loaded directory against the compiler's
 /// canonical byte identity and a digest obtained from trusted release
 /// metadata. This does NOT authenticate the digest itself: the
 /// CodeImage signature/Host policy must establish its provenance.
 pub fn verify_directory(
  &self,serialized:&[u8],trusted_digest:[u8;32]
 )->Result<()>{
  let actual:[u8;32]=Sha256::digest(serialized).into();
  if actual!=trusted_digest||
    actual!=self.directory_hash||serialized!=self.directory{
   return Err(error("Actor type directory does not match the published CodeImage metadata"));
  }
  Ok(())
 }
 /// Canonical state bytes for offline Actor creation/reload.
 pub fn initial_state_bytes(&self)->Result<Vec<u8>>{
  let value=self.validate_state(&self.state_initial)?;
  cel_schema::encode(&value)
   .map_err(|e|error(format!("Actor initial state encoding: {e:?}")))
 }
 /// Canonical versioned Handler catalog. The separate type directory
 /// MUST accompany this catalog before interpreting Kind::Bytes.
 pub fn catalog_bytes(&self)->Result<Vec<u8>>{
  self.catalog.encode()
   .map_err(|e|error(format!("Actor catalog encoding: {e:?}")))
 }
 /// Register all Handler schemas once and share the returned registry
 /// with the Actor dispatcher. Type validation remains mandatory
 /// after ordinary WireRegistry::adapt_to_guest() normalization.
 pub fn wire_registry(&self)->Result<WireRegistry>{
  WireRegistry::from_catalogs(std::slice::from_ref(&self.catalog))
   .map_err(|e|error(format!("Actor wire registry: {e:?}")))
 }
 /// Return a verified canonical CELWIRE1 envelope. The regular wire
 /// codec remains unchanged; exact nested descriptor travels INSIDE
 /// each Bytes argument, with the full type directory in CodeImage.
 pub fn encode_message(
  &self,handler_id:u32,request_id:u128,args:&[InlineValue]
 )->Result<Vec<u8>>{
  let handler=self.handler(handler_id)?;
  if args.len()!=handler.arguments.len(){
   return Err(error("typed Actor argument count mismatch"));
  }
  let mut fields=BTreeMap::new();
  for (arg,field) in args.iter().zip(&handler.arguments){
   fields.insert(field.id,encode_typed(&field.shape,arg)?);
  }
  // Validate directly against the already compiled immutable
  // Schema. Rebuilding a WireRegistry for every message would
  // allocate and hash the entire handler catalog on the hot path.
  let arguments=WireValue::Record(fields);
  self.handler_schema(handler_id)?.validate(&arguments)
   .map_err(|e|error(format!("typed Actor message schema: {e:?}")))?;
  let envelope=WireEnvelope{
   actor_type_id:self.actor_type_id,
   schema_version:self.version,
   handler_id,request_id,arguments,
  };
  cel_wire::encode(&envelope)
   .map_err(|e|error(format!("Actor wire encode: {e:?}")))
 }
 /// Decode the complete registered envelope BEFORE interpreting any
 /// recursive inline bytes. Unknown or stale schema versions fail
 /// closed unless the caller explicitly runs additive adaptation.
 pub fn decode_message(&self,bytes:&[u8])
  ->Result<(u32,u128,Vec<InlineValue>)>{
  let envelope=cel_wire::decode(bytes)
   .map_err(|e|error(format!("Actor wire decode: {e:?}")))?;
  self.decode_envelope(&envelope)
 }
 fn decode_envelope(&self,envelope:&WireEnvelope)
  ->Result<(u32,u128,Vec<InlineValue>)>{
  if envelope.actor_type_id!=self.actor_type_id||
     envelope.schema_version!=self.version{
   return Err(error("Actor wire identity/version mismatch"));
  }
  let handler=self.handler(envelope.handler_id)?;
  self.handler_schema(envelope.handler_id)?.validate(&envelope.arguments)
   .map_err(|e|error(format!("typed Actor message validation: {e:?}")))?;
  let WireValue::Record(values)=&envelope.arguments else{
   return Err(error("typed Actor envelope is not a record"));
  };

  if values.len()!=handler.arguments.len(){
   return Err(error("Actor wire contained unexpected fields"));
  }
  let mut args=Vec::new();
  for field in &handler.arguments{
   let carrier=values.get(&field.id)
    .ok_or_else(||error("missing Actor message argument"))?;
   args.push(decode_typed(&field.shape,carrier)?);
  }
  Ok((envelope.handler_id,envelope.request_id,args))
 }
 /// Exact upper bound for successful fixed-width replies and status errors.
 pub fn fixed_reply_limit(&self,handler_id:u32)->Option<usize>{
  let value=match &self.handler(handler_id).ok()?.output{
   None=>WireValue::Null,
   Some(ValueShape::Bool)=>WireValue::Bool(false),
   Some(ValueShape::I64)=>WireValue::I64(0),
   Some(ValueShape::U64)=>WireValue::U64(0),
   _=>return None,
  };
  cel_wire::response::fixed_reply_size(&value)
 }
 /// Serialize a response using the SAME recursive type contract as
 /// the request, preserving the 128-bit correlation ID. Non-success
 /// frames carry no payload; the wire response codec enforces this.
 pub fn encode_reply(
  &self,handler_id:u32,request_id:u128,reply:&TypedReply
 )->Result<Vec<u8>>{
  use cel_wire::{WireResponse,ResponseStatus};
  let handler=self.handler(handler_id)?;
  let (status,value)=match reply{
   TypedReply::Success(payload)=>match (&handler.output,payload){
    (Some(shape),Some(value))=>(
     ResponseStatus::Ok,encode_typed(shape,value)?
    ),
    (None,None)=>(ResponseStatus::Ok,WireValue::Null),
    _=>return Err(error("typed Actor reply value does not match Handler output")),
   },
   TypedReply::Failure(status)=>{
    if *status==ResponseStatus::Ok{
     return Err(error("failure response cannot use successful status"));
    }
    (*status,WireValue::Null)
   }
  };
  cel_wire::response::encode(&WireResponse{
   actor_type_id:self.actor_type_id,
   client_schema_version:self.version,
   handler_id,request_id,status,value,
  }).map_err(|e|error(format!("typed Actor response serialization: {e:?}")))
 }
 /// Verify the full response metadata and success payload type. A
 /// generic CELRESP1 checksum proves integrity only, not type/ABI
 /// identity or authentication; decode_typed checks the exact shape.
 pub fn decode_reply(
  &self,packet:&[u8],handler_id:u32,request_id:u128
 )->Result<TypedReply>{
  use cel_wire::ResponseStatus;
  let handler=self.handler(handler_id)?;
  let response=cel_wire::response::decode(packet)
   .map_err(|e|error(format!("typed Actor response decode: {e:?}")))?;
  if response.actor_type_id!=self.actor_type_id||
     response.client_schema_version!=self.version||
     response.handler_id!=handler_id||
     response.request_id!=request_id{
   return Err(error("typed Actor response identity/correlation mismatch"));
  }
  if response.status!=ResponseStatus::Ok{
   return Ok(TypedReply::Failure(response.status));
  }
  match &handler.output{
   Some(shape)=>Ok(TypedReply::Success(Some(
    decode_typed(shape,&response.value)?
   ))),
   None if response.value==WireValue::Null=>Ok(TypedReply::Success(None)),
   None=>Err(error("void Actor reply must be null")),
  }
 }
 /// Strict additive version adaptation, checked against BOTH
 /// type directories before allowing wire-schema normalization.
 pub fn decode_previous(
  &self,previous:&Self,bytes:&[u8]
 )->Result<(u32,u128,Vec<InlineValue>)>{
  previous.require_additive(self)?;
  let wire=cel_wire::decode(bytes)
   .map_err(|e|error(format!("Actor previous wire decode: {e:?}")))?;
  if wire.actor_type_id!=self.actor_type_id||
     wire.schema_version!=previous.version{
   return Err(error("Actor old wire identity/version mismatch"));
  }
  let registry=WireRegistry::from_catalogs(&[
   previous.catalog.clone(),self.catalog.clone()
  ]).map_err(|e|error(format!("Actor wire migration catalog: {e:?}")))?;
  let materialized=registry.adapt_to_guest(&wire,self.version,self.actor_type_id)
   .map_err(|e|error(format!("Actor old wire adaptation: {e:?}")))?;
  let WireValue::Record(values)=materialized else{unreachable!()};
  let handler=self.handler(wire.handler_id)?;
  let mut args=Vec::new();
  for field in &handler.arguments{
   args.push(decode_typed(&field.shape,
    values.get(&field.id).ok_or_else(||error("missing migrated Actor argument"))?
   )?);
  }
  Ok((wire.handler_id,wire.request_id,args))
 }
}

#[cfg(test)]
 mod tests{
 use super::*;
 use celc_parser::parse;
 /// Before boundary freezing, a carrier went through the ordinary tagged
 /// inline codec (`CELSUM01` + descriptor + raw handle bytes). It must now be
 /// identified as an obsolete, non-portable format.
 #[test]
 fn legacy_actor_carrier_with_a_raw_handle_is_identified_and_refused(){
  let carrier=ValueShape::Struct{
   name:"__cel_owned_legacy".into(),
   fields:vec![("__cel_heap_bytes".into(),ValueShape::U64)],
  };
  let value=InlineValue::Record(vec![InlineValue::U64(0x8000_0000_0000_0001)]);
  let (descriptor,data)=carrier.encode_with_descriptor(&value).unwrap();
  let mut bytes=Vec::new();
  bytes.extend_from_slice(MAGIC);
  bytes.extend_from_slice(&(descriptor.len() as u16).to_le_bytes());
  bytes.extend_from_slice(&(data.len() as u16).to_le_bytes());
  bytes.extend_from_slice(descriptor.as_bytes());
  bytes.extend_from_slice(&data);
  let error=decode_typed(&carrier,&WireValue::Bytes(bytes)).unwrap_err();
  assert!(error.0.contains("legacy Owned"),"{error:?}");
  assert!(error.0.contains("process-local handle"),"{error:?}");
  // A data-only nested value keeps the exact tagged round-trip.
  let ordinary=ValueShape::Option(Box::new(ValueShape::U64));
  let wire=encode_typed(&ordinary,&InlineValue::None).unwrap();
  assert_eq!(decode_typed(&ordinary,&wire).unwrap(),InlineValue::None);
 }
 #[test]
 fn actor_contract_accepts_user_defined_type_declarations(){
  let program=parse("struct Point{x:i64} actor Counter{state{count:i64=0} Get():i64 -> return state.count.}").unwrap();
  assert!(ActorTypeContract::compile(&program,"Counter",1).is_ok());
 }
 #[test]
 fn actor_contract_and_carriers_reject_wrong_sequence_text_values(){
  for ty in ["[u64;2]","[u64]","String","Option<[u64;2]>","Option<String>"]{
   let source=format!("actor Counter{{state{{value:{ty}=0}} Get():u64 -> return 0.}}");
   let program=parse(&source).unwrap();
   let error=ActorTypeContract::compile(&program,"Counter",1).err().expect("unsupported Actor field");
   assert!(error.0.contains("state initializer"),"{error:?}");
  }
  for shape in [ValueShape::Text,ValueShape::Array(Box::new(ValueShape::U64),0),
    ValueShape::Slice(Box::new(ValueShape::Bool)),ValueShape::Option(Box::new(ValueShape::Text))]{
   assert!(encode_typed(&shape,&InlineValue::U64(0)).is_err());
   assert!(decode_typed(&shape,&WireValue::U64(0)).is_err());
  }
 }
 fn source(extra:&str)->String{
   let extra_trimmed = extra.trim().trim_start_matches([',', ';']).trim_end_matches([',', ';']);
   let extra_part = if extra_trimmed.is_empty() { String::new() } else { format!(", {extra_trimmed}") };
   format!(r#"
    module game.nested.
    actor Inbox {{
     state {{
      last:Option<Result<u64,bool>>=Some(Ok(18446744073709551615)){extra_part}
     }}
     Echo(input:Option<Result<u64,bool>>):Option<Result<u64,bool>> -> return input.
     Save(count:u64):bool -> return true.
    }}
   "#)
  }
  fn compile(extra:&str,version:u32)->ActorTypeContract{
  ActorTypeContract::compile(&parse(&source(extra)).unwrap(),"Inbox",version).unwrap()
 }
 fn nested()->InlineValue{
  InlineValue::Some(Box::new(InlineValue::Ok(Box::new(
   InlineValue::U64(u64::MAX)
  ))))
 }
 #[test]
 fn published_actor_type_directory_must_match_exact_compiler_metadata(){
  let contract=compile("",1);
  contract.verify_directory(&contract.directory,contract.directory_hash).unwrap();
  let mut tampered=contract.directory.clone();
  *tampered.last_mut().unwrap()^=1;
  assert!(contract.verify_directory(&tampered,contract.directory_hash).is_err());
  let mut forged=contract.directory_hash;
  forged[0]^=1;
  assert!(contract.verify_directory(&contract.directory,forged).is_err());
  let newer=compile("",2);
  assert!(contract.verify_directory(&newer.directory,newer.directory_hash).is_err());
 }
 #[test]
 fn actor_contract_compiles_exact_recursive_state_message_and_directory(){
  let contract=compile("",1);
  assert_eq!(contract.version,1);
  assert_eq!(contract.state.len(),1);
  assert_eq!(contract.state[0].id,1);
  assert_eq!(contract.handlers.len(),2);
  assert_eq!(contract.handlers[0].id,1);
  assert_eq!(contract.catalog.messages[0].arguments[0].kind,Kind::Bytes);
  assert_eq!(contract.catalog.messages[0].output,Some(Kind::Bytes));
  assert_eq!(contract.catalog.messages[1].arguments[0].kind,Kind::U64);
  assert_eq!(contract.catalog.messages[1].output,Some(Kind::Bool));
  assert_eq!(
   contract.state_schema.fields[0].kind,Kind::Bytes
  );
  let initial=contract.validate_state(&contract.state_initial).unwrap();
  let WireValue::Record(values)=initial else{panic!("record");};
  let restored=decode_typed(&contract.state[0].shape,values.get(&1).unwrap()).unwrap();
  assert_eq!(restored,nested());
  assert!(!contract.directory.is_empty());
  assert_eq!(
   contract.directory_hash,
   <[u8;32]>::from(Sha256::digest(&contract.directory))
  );
  let same=compile("",1);
  assert_eq!(contract.directory,same.directory);
  assert_eq!(contract.directory_hash,same.directory_hash);
  let registry=contract.wire_registry().unwrap();
  assert_eq!(registry.registered_count(),2);
  assert_eq!(
   MessageCatalog::decode(&contract.catalog.encode().unwrap()).unwrap(),
   contract.catalog
  );
 }
 #[test]
 fn nested_actor_argument_roundtrip_uses_existing_celwire_envelope(){
  let contract=compile("",1);
  let original=nested();
  let packet=contract.encode_message(1,123,std::slice::from_ref(&original)).unwrap();
  let raw=cel_wire::decode(&packet).unwrap();
  assert_eq!(raw.actor_type_id,contract.actor_type_id);
  assert_eq!(raw.handler_id,1);
  assert_eq!(raw.schema_version,1);
  assert_eq!(raw.request_id,123);
  let decoded=contract.decode_message(&packet).unwrap();
  assert_eq!(decoded,(1,123,vec![original]));
  let scalar=contract.encode_message(2,567,&[
   InlineValue::U64(u64::MAX)
  ]).unwrap();
  assert_eq!(contract.decode_message(&scalar).unwrap(),
   (2,567,vec![InlineValue::U64(u64::MAX)]));
  assert!(contract.encode_message(1,123,&[
   InlineValue::Some(Box::new(InlineValue::Err(Box::new(InlineValue::U64(7)))))
  ]).is_err());
  assert!(contract.encode_message(1,123,&[]).is_err());
  assert!(contract.encode_message(999,123,&[]).is_err());
 }
 #[test]
 fn carrier_descriptor_prevents_equal_size_shape_confusion(){
  let option=ValueShape::Option(Box::new(ValueShape::U64));
  let result=ValueShape::Result(Box::new(ValueShape::U64),
   Box::new(ValueShape::Bool));
  assert_eq!(option.layout().unwrap().size,result.layout().unwrap().size);
  let wire=encode_typed(&option,&InlineValue::None).unwrap();
  assert_eq!(decode_typed(&option,&wire).unwrap(),InlineValue::None);
  assert!(decode_typed(&result,&wire).is_err());
  let wire2=encode_typed(&result,&InlineValue::Ok(Box::new(
   InlineValue::U64(0)
  ))).unwrap();
  assert!(decode_typed(&option,&wire2).is_err());
 }
 #[test]
 fn malformed_tag_and_padding_are_rejected_even_with_valid_wire_checksum(){
  let contract=compile("",1);
  let original=contract.encode_message(1,321,&[nested()]).unwrap();
  let envelope=cel_wire::decode(&original).unwrap();
  for corruption in [0usize,1usize]{
   let mut copy=envelope.clone();
   let WireValue::Record(args)=&mut copy.arguments else{panic!("args");};
   let WireValue::Bytes(bytes)=args.get_mut(&1).unwrap() else{panic!("bytes");};
   let dlen=u16::from_le_bytes([bytes[8],bytes[9]]) as usize;
   let start=12+dlen;
   if corruption==0{
    bytes[start]=3; // invalid outer Option tag
   }else{
    bytes[start+1]=1; // nonzero alignment padding
   }
   let replay=cel_wire::encode(&copy).unwrap();
   // checksum and generic Kind::Bytes validation both pass; typed
   // validation still must reject malformed nested content.
   assert!(cel_wire::decode(&replay).is_ok());
   assert!(contract.decode_message(&replay).is_err());
  }
  let mut copy=envelope;
  let WireValue::Record(args)=&mut copy.arguments else{panic!("args");};
  let WireValue::Bytes(bytes)=args.get_mut(&1).unwrap() else{panic!("bytes");};
  bytes[12]^=1; // descriptor, NOT payload
  let replay=cel_wire::encode(&copy).unwrap();
  assert!(contract.decode_message(&replay).is_err());
 }
 #[test]
 fn recursive_actor_replies_roundtrip_over_canonical_ucelresp(){
  use cel_wire::{ResponseStatus,WireResponse};
  let contract=compile("",1);
  let original=TypedReply::Success(Some(nested()));
  let bytes=contract.encode_reply(1,999,&original).unwrap();
  assert_eq!(contract.decode_reply(&bytes,1,999).unwrap(),original);
  let scalar=TypedReply::Success(Some(InlineValue::Bool(true)));
  let bytes=contract.encode_reply(2,1000,&scalar).unwrap();
  assert_eq!(contract.decode_reply(&bytes,2,1000).unwrap(),scalar);
  let failed=TypedReply::Failure(ResponseStatus::Overloaded);
  let bytes=contract.encode_reply(1,1001,&failed).unwrap();
  assert_eq!(contract.decode_reply(&bytes,1,1001).unwrap(),failed);
  assert!(contract.decode_reply(&bytes,1,1002).is_err());
  assert!(contract.decode_reply(&bytes,2,1001).is_err());
  assert!(contract.encode_reply(1,5,&TypedReply::Success(None)).is_err());
  assert!(contract.encode_reply(2,5,&TypedReply::Success(Some(nested()))).is_err());
  assert!(contract.encode_reply(1,5,&TypedReply::Failure(ResponseStatus::Ok)).is_err());
  let mut forged=cel_wire::response::decode(
   &contract.encode_reply(1,1002,&original).unwrap()
  ).unwrap();
  forged.value=WireValue::Bool(true);
  let signed=cel_wire::response::encode(&forged).unwrap();
  assert!(contract.decode_reply(&signed,1,1002).is_err());
  let mut forged=WireResponse{
   actor_type_id:contract.actor_type_id,
   client_schema_version:2,
   handler_id:1,
   request_id:1004,
   status:ResponseStatus::Ok,
   value:encode_typed(&contract.handlers[0].output.clone().unwrap(),&nested()).unwrap(),
  };
  let signed=cel_wire::response::encode(&forged).unwrap();
  assert!(contract.decode_reply(&signed,1,1004).is_err());
  forged.client_schema_version=1;
  forged.handler_id=2;
  let signed=cel_wire::response::encode(&forged).unwrap();
  assert!(contract.decode_reply(&signed,2,1004).is_err());
 }
 #[test]
 fn void_actor_response_remains_null_and_carries_no_fake_value(){
  let source=source("").replace(
   "Save(count:u64):bool -> return true.",
   "Save(count:u64) -> return."
  );
  let contract=ActorTypeContract::compile(
   &parse(&source).unwrap(),"Inbox",1
  ).unwrap();
  assert_eq!(contract.handlers[1].output,None);
  let bytes=contract.encode_reply(2,77,&TypedReply::Success(None)).unwrap();
  assert_eq!(contract.decode_reply(&bytes,2,77).unwrap(),
   TypedReply::Success(None));
  assert!(contract.encode_reply(2,77,&TypedReply::Success(Some(
   InlineValue::Bool(false)
  ))).is_err());
 }
 #[test]
 fn typed_actor_state_patch_validates_every_field_before_publishing_new_state(){
  let actor=compile(
   "flags:Result<Option<bool>,u64>=Ok(Some(true))",2
  );
  let old=actor.state_initial.clone();
  let updated=actor.apply_state_patch(&old,&[
   (1,InlineValue::Some(Box::new(InlineValue::Err(Box::new(
    InlineValue::Bool(true)
   ))))),
   (2,InlineValue::Err(Box::new(InlineValue::U64(u64::MAX)))),
  ]).unwrap();
  assert_eq!(actor.read_state_field(&updated,1).unwrap(),
   InlineValue::Some(Box::new(InlineValue::Err(Box::new(
    InlineValue::Bool(true)
   )))));
  assert_eq!(actor.read_state_field(&updated,2).unwrap(),
   InlineValue::Err(Box::new(InlineValue::U64(u64::MAX))));
  assert_eq!(actor.read_state_field(&old,1).unwrap(),nested());
  assert_ne!(updated,old);
  for changes in [
   vec![(1,InlineValue::None),(1,InlineValue::None)],
   vec![(99,InlineValue::None)],
   vec![(1,InlineValue::Some(Box::new(InlineValue::Ok(Box::new(
    InlineValue::Bool(false)
   )))))],
  ]{
   assert!(actor.apply_state_patch(&old,&changes).is_err());
   // No partial update of the caller's original state.
   assert_eq!(actor.read_state_field(&old,1).unwrap(),nested());
  }
  assert!(actor.read_state_field(&old,99).is_err());
  assert_eq!(actor.apply_state_patch(&old,&[]).unwrap(),old);
 }
 #[test]
 fn additive_state_migration_requires_exact_shape_identity(){
  let old=compile("",1);
  let added=compile(
   "flags:Result<Option<bool>,u64>=Ok(Some(true))",
   2
  );
  let migrated=old.migrate_state(&added,&old.state_initial).unwrap();
  let WireValue::Record(values)=&migrated else{panic!("migrated");};
  assert_eq!(values.len(),2);
  assert_eq!(decode_typed(&added.state[1].shape,values.get(&2).unwrap()).unwrap(),
   InlineValue::Ok(Box::new(InlineValue::Some(Box::new(
    InlineValue::Bool(true)
   )))));
  let packet=old.encode_message(1,222,&[nested()]).unwrap();
  assert!(added.decode_message(&packet).is_err());
  assert_eq!(added.decode_previous(&old,&packet).unwrap(),
   (1,222,vec![nested()]));
  let breaking_source=source("").replace(
   "last:Option<Result<u64,bool>>=Some(Ok(18446744073709551615))",
   "last:Result<Option<u64>,bool>=Ok(Some(18446744073709551615))"
  );
  let breaking=ActorTypeContract::compile(
   &parse(&breaking_source).unwrap(),"Inbox",2
  ).unwrap();
  assert!(old.require_additive(&breaking).is_err());
  assert!(old.migrate_state(&breaking,&old.state_initial).is_err());
  assert!(breaking.decode_previous(&old,&packet).is_err());
 }
 #[test]
 fn explicit_migration_cannot_reassign_stable_field_ids(){
  let old=compile("",1);
  let mut newer=compile("flags:bool=true",2);
  newer.state[0].name="replacement".into();
  assert!(old.require_upgrade_handlers(&newer).unwrap_err().0.contains("reuses"));
  let mut newer=compile("flags:bool=true",2);
  newer.state[0].id=3;
  assert!(old.require_upgrade_handlers(&newer).unwrap_err().0.contains("stable ID"));
 }
 #[test]
 fn upgrade_identity_table_rejects_duplicate_names_and_nonmonotonic_ids(){
  let old=compile("",1);
  let mut newer=compile("flags:bool=true",2);
  newer.state.push(newer.state[0].clone());
  assert!(old.require_upgrade_handlers(&newer).unwrap_err().0.contains("stable ID"));
  let mut newer=compile("flags:bool=true",2);
  let mut duplicate=newer.handlers[0].clone();
  duplicate.id=newer.handlers.last().unwrap().id+1;
  newer.handlers.push(duplicate);
  assert!(old.require_upgrade_handlers(&newer).unwrap_err().0.contains("stable ID"));
 }
 #[test]
 fn invalid_actor_field_types_defaults_and_handler_signatures_fail_closed(){
  let base=source("");
  for bad in [
   base.replace("Some(Ok(18446744073709551615))","Some(Ok(false))"),
   base.replace("Option<Result<u64,bool>>","Option<Option<String>>"),
  ]{
   if let Ok(ast)=parse(&bad){
    assert!(ActorTypeContract::compile(&ast,"Inbox",1).is_err(),"{bad}");
   }
  }
  let mut ast=parse(&base).unwrap();
  assert!(ActorTypeContract::compile(&ast,"Inbox",1).is_ok());
  let Item::Actor(actor)=&mut ast.items[0]else{panic!("expected Actor");};
  actor.state[0].id=Some(0);
  assert!(ActorTypeContract::compile(&ast,"Inbox",1).is_err());
  assert!(ActorTypeContract::compile(&parse(&base).unwrap(),"Inbox",0).is_err());
}
}
