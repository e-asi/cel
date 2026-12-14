//! Typed versioned Actor message envelopes with canonical payloads and
//! explicit additive wire adapters. SHA256 detects accidental corruption;
//! it is NOT a signature, MAC, authentication or replay protection.
use sha2::{Digest,Sha256};
use std::collections::{BTreeMap,HashMap};
use std::sync::{Arc,RwLock,RwLockReadGuard,RwLockWriteGuard};
use cel_schema::{decode as decode_value,encode as encode_value,Schema,Value};

const MAGIC:&[u8;8]=b"CELWIRE1";
const WIRE_MAJOR:u16=1;
const HEADER_WITHOUT_DIGEST:usize=8+2+2+16+4+4+16+4;
const HEADER:usize=HEADER_WITHOUT_DIGEST+32;
pub const MAX_FRAME:usize=(u32::MAX as usize)-4;

pub mod response;
pub use response::{WireResponse,ResponseStatus,ResponseError};
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct WireEnvelope{
 pub actor_type_id:u128,
 pub schema_version:u32,
 pub handler_id:u32,
 pub request_id:u128,
 pub arguments:Value,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Error{
 TooLarge,Truncated,Version,Flags,Checksum,NonCanonical,
 WrongActor,UnknownSchema,RetiredSchema,DuplicateSchema,DuplicateHandler,
 UnsupportedChange,InvalidArguments,Schema(cel_schema::Error),
}
impl From<cel_schema::Error> for Error{
 fn from(value:cel_schema::Error)->Self{Self::Schema(value)}
}
fn hash(parts:&[&[u8]])->[u8;32]{
 let mut h=Sha256::new();
 for part in parts{h.update(part);}
 h.finalize().into()
}
/// O(top-level fields) guaranteed lower bound on canonical payload length.
/// Exact for flat records containing scalars/text/bytes so large payloads
/// avoid repeated `Vec` reallocations without a full recursive sizing pass.
pub(crate) fn shallow_encoded_lower_bound(value:&Value)->usize{
 match value{
  Value::Null=>1,
  Value::Bool(_)=>2,
  Value::I64(_)|Value::U64(_)=>9,
  Value::Text(s)=>5usize.saturating_add(s.len()),
  Value::Bytes(b)=>5usize.saturating_add(b.len()),
  Value::Array(items)=>5usize.saturating_add(items.len()),
  Value::Record(fields)=>{
   let mut total:usize=5;
   for v in fields.values(){
    total=total.saturating_add(4);
    let item=match v{
     Value::Null=>1,
     Value::Bool(_)=>2,
     Value::I64(_)|Value::U64(_)=>9,
     Value::Text(s)=>5usize.saturating_add(s.len()),
     Value::Bytes(b)=>5usize.saturating_add(b.len()),
     Value::Array(items)=>5usize.saturating_add(items.len()),
     Value::Record(sub)=>5usize.saturating_add(sub.len().saturating_mul(5)),
    };
    total=total.saturating_add(item);
   }
   total
  }
 }
}
pub fn encode(envelope:&WireEnvelope)->Result<Vec<u8>,Error>{
 if envelope.schema_version==0||envelope.handler_id==0{
  return Err(Error::Version);
 }
 if !matches!(envelope.arguments,Value::Record(_)){
  return Err(Error::InvalidArguments);
 }
 let est_payload=shallow_encoded_lower_bound(&envelope.arguments);
 if est_payload>MAX_FRAME.saturating_sub(HEADER){
  return Err(Error::TooLarge);
 }
 let mut out=Vec::with_capacity(HEADER.saturating_add(est_payload));
 let mut hdr=[0u8;HEADER];
 hdr[0..8].copy_from_slice(MAGIC);
 hdr[8..10].copy_from_slice(&WIRE_MAJOR.to_le_bytes());
 hdr[12..28].copy_from_slice(&envelope.actor_type_id.to_le_bytes());
 hdr[28..32].copy_from_slice(&envelope.schema_version.to_le_bytes());
 hdr[32..36].copy_from_slice(&envelope.handler_id.to_le_bytes());
 hdr[36..52].copy_from_slice(&envelope.request_id.to_le_bytes());
 out.extend_from_slice(&hdr);
 cel_schema::append_encoded_bounded(&envelope.arguments,&mut out,MAX_FRAME)?;
 let size=out.len()-HEADER;
 if size>MAX_FRAME.saturating_sub(HEADER){return Err(Error::TooLarge);}
 out[52..56].copy_from_slice(&(size as u32).to_le_bytes());
 let checksum=hash(&[&out[..HEADER_WITHOUT_DIGEST],&out[HEADER..]]);
 out[HEADER_WITHOUT_DIGEST..HEADER].copy_from_slice(&checksum);
 Ok(out)
}
pub fn decode(bytes:&[u8])->Result<WireEnvelope,Error>{
 if bytes.len()<HEADER{return Err(Error::Truncated);}
 if bytes.len()>MAX_FRAME{return Err(Error::TooLarge);}
 if &bytes[0..8]!=MAGIC{return Err(Error::Version);}
 if u16::from_le_bytes(bytes[8..10].try_into().map_err(|_|Error::Truncated)?)!=WIRE_MAJOR{
  return Err(Error::Version);
 }
 if u16::from_le_bytes(bytes[10..12].try_into().map_err(|_|Error::Truncated)?)!=0{
  return Err(Error::Flags);
 }
 let actor_type_id=u128::from_le_bytes(bytes[12..28].try_into().map_err(|_|Error::Truncated)?);
 let schema_version=u32::from_le_bytes(bytes[28..32].try_into().map_err(|_|Error::Truncated)?);
 let handler_id=u32::from_le_bytes(bytes[32..36].try_into().map_err(|_|Error::Truncated)?);
 let request_id=u128::from_le_bytes(bytes[36..52].try_into().map_err(|_|Error::Truncated)?);
 let size=u32::from_le_bytes(bytes[52..56].try_into().map_err(|_|Error::Truncated)?) as usize;
 if schema_version==0||handler_id==0{return Err(Error::Version);}
 if size.checked_add(HEADER)!=Some(bytes.len()){return Err(Error::Truncated);}
 if hash(&[&bytes[..HEADER_WITHOUT_DIGEST],&bytes[HEADER..]])!=bytes[HEADER_WITHOUT_DIGEST..HEADER]{
  return Err(Error::Checksum);
 }
 let arguments=decode_value(&bytes[HEADER..])?;
 if !matches!(arguments,Value::Record(_)){return Err(Error::InvalidArguments);}
 let decoded=WireEnvelope{
  actor_type_id,schema_version,handler_id,request_id,arguments
 };
 // The schema reader enforces canonical bytes recursively. All header fields
 // above have one fixed-width representation, with exact length/flags/version
 // and checksum checks. Re-encoding would only allocate and hash them again.
 Ok(decoded)
}
fn read<T>(lock:&RwLock<T>)->RwLockReadGuard<'_,T>{
 lock.read().unwrap_or_else(|p|p.into_inner())
}
fn write<T>(lock:&RwLock<T>)->RwLockWriteGuard<'_,T>{
 lock.write().unwrap_or_else(|p|p.into_inner())
}
/// Each message ID has a separately versioned argument schema. Handler IDs
/// must not be recycled to change meaning within the same Actor type.
/// An additive adapter preserves all old fields and fills only new defaults.
struct RegistryState{
 entries:HashMap<(u128,u32,u32),Arc<Schema>>,
 retired_before:HashMap<(u128,u32),u32>,
}
impl RegistryState{
 #[inline]
 fn is_retired(&self,actor_type_id:u128,handler_id:u32,version:u32)->bool{
  !self.retired_before.is_empty()
   && self.retired_before.get(&(actor_type_id,handler_id)).is_some_and(|&min_v|version<min_v)
 }
}
pub struct WireRegistry{
 state:RwLock<RegistryState>,
}
impl WireRegistry{
 pub fn new()->Self{
  Self{state:RwLock::new(RegistryState{entries:HashMap::new(),retired_before:HashMap::new()})}
 }
 /// Monotonically retire all schema versions `< min_version` for `(actor_type_id, handler_id)`.
 /// Requires at least one active version `>= min_version` already registered so a handler
 /// cannot be accidentally bricked. Returns the number of retired schema entries removed.
 pub fn retire_versions_below(
  &self,actor_type_id:u128,handler_id:u32,min_version:u32
 )->Result<usize,Error>{
  if actor_type_id==0||handler_id==0||min_version==0{
   return Err(Error::Version);
  }
  let mut state=write(&self.state);
  let has_active=state.entries.keys().any(|&(a,v,h)|a==actor_type_id&&h==handler_id&&v>=min_version);
  if !has_active{return Err(Error::UnknownSchema);}
  let floor=state.retired_before.entry((actor_type_id,handler_id)).or_insert(1);
  if min_version>*floor{*floor=min_version;}
  let effective=*floor;
  let before=state.entries.len();
  state.entries.retain(|&(a,v,h),_|!(a==actor_type_id&&h==handler_id&&v<effective));
  Ok(before-state.entries.len())
 }
 pub fn min_active_version(&self,actor_type_id:u128,handler_id:u32)->Option<u32>{
  read(&self.state).retired_before.get(&(actor_type_id,handler_id)).copied()
 }
 pub fn register(&self,actor_type_id:u128,handler_id:u32,schema:Schema)->Result<(),Error>{
  if actor_type_id==0||handler_id==0||schema.version==0||schema.type_id!=actor_type_id{
   return Err(Error::WrongActor);
  }
  // Definition validation must NOT demand concrete values for required
  // arguments. Those are validated for every prepared/received message.
  schema.validate_definition()?;
  let mut state=write(&self.state);
  if state.is_retired(actor_type_id,handler_id,schema.version){
   return Err(Error::RetiredSchema);
  }
  let key=(actor_type_id,schema.version,handler_id);
  if state.entries.contains_key(&key){return Err(Error::DuplicateSchema);}
  // Enforce pairwise additive compatibility for registered versions: there
  // cannot be an old known ID that changes type or disappears in a newer one.
  for ((identity,version,id),registered) in state.entries.iter(){
   if *identity!=actor_type_id||*id!=handler_id{continue;}
   let (older,newer)=if *version<schema.version{
    (&**registered,&schema)
   }else{(&schema,&**registered)};
   for field in &older.fields{
    let Some(next)=newer.fields.iter().find(|f|f.id==field.id) else{
     return Err(Error::UnsupportedChange);
    };
    if field.name!=next.name||field.kind!=next.kind{
     return Err(Error::UnsupportedChange);
    }
   }
   for next in &newer.fields{
    if !older.fields.iter().any(|field|field.id==next.id)&&next.default.is_none(){
     return Err(Error::UnsupportedChange);
    }
   }
  }
  state.entries.insert(key,Arc::new(schema));Ok(())
 }
 pub fn adapt_to_guest(
  &self,wire:&WireEnvelope,target_version:u32,target_type_id:u128
 )->Result<Value,Error>{
  if wire.actor_type_id!=target_type_id{return Err(Error::WrongActor);}
  let state=read(&self.state);
  if state.is_retired(wire.actor_type_id,wire.handler_id,wire.schema_version){
   return Err(Error::RetiredSchema);
  }
  let previous=state.entries.get(&(wire.actor_type_id,wire.schema_version,wire.handler_id))
   .ok_or(Error::UnknownSchema)?;
  if wire.schema_version==target_version{
   // Steady-state same-version fast path: 1 HashMap lookup, 1 prechecked validation, 1 clone.
   previous.validate_values_unchecked_def(&wire.arguments).map_err(Error::Schema)?;
   let Value::Record(record)=&wire.arguments else{return Err(Error::InvalidArguments);};
   let mut args=record.clone();
   if args.len()<previous.fields.len(){
    fill_missing_defaults(previous,&mut args)?;
   }
   args.insert(0,Value::U64(wire.handler_id as u64));
   return Ok(Value::Record(args));
  }
  let target=state.entries.get(&(wire.actor_type_id,target_version,wire.handler_id))
   .ok_or(Error::UnknownSchema)?;
  previous.validate_values_unchecked_def(&wire.arguments).map_err(Error::Schema)?;
  // Normalization fills missing fields from defaults, and target migration
  // only occurs in the additive direction.
  if target_version<wire.schema_version{return Err(Error::UnsupportedChange);}
  let Value::Record(record)=&wire.arguments else{return Err(Error::InvalidArguments);};
  let mut args=record.clone();
  // `register()` already verified pairwise additive compatibility between
  // `previous` and `target` (same field IDs/kinds in `target`, valid defaults
  // on all added fields). Fill omitted `previous` defaults first to preserve
  // exact v1-default precedence, then fill new `target` defaults in one pass.
  if args.len()<previous.fields.len(){
   fill_missing_defaults(previous,&mut args)?;
  }
  if args.len()<target.fields.len(){
   fill_missing_defaults(target,&mut args)?;
  }
  args.insert(0,Value::U64(wire.handler_id as u64));
  Ok(Value::Record(args))
 }
 pub fn prepare(
  &self,actor_type_id:u128,version:u32,handler_id:u32,
  request_id:u128,arguments:Value
 )->Result<WireEnvelope,Error>{
  let state=read(&self.state);
  if state.is_retired(actor_type_id,handler_id,version){
   return Err(Error::RetiredSchema);
  }
  let schema=state.entries.get(&(actor_type_id,version,handler_id))
   .ok_or(Error::UnknownSchema)?;
  schema.validate_values_unchecked_def(&arguments)?;
  Ok(WireEnvelope{actor_type_id,schema_version:version,handler_id,request_id,arguments})
 }
 pub fn registered_count(&self)->usize{read(&self.state).entries.len()}
}
impl Default for WireRegistry{fn default()->Self{Self::new()}}
fn fill_missing_defaults(schema:&Schema,completed:&mut BTreeMap<u32,Value>)->Result<(),Error>{
 for field in &schema.fields{
  if let std::collections::btree_map::Entry::Vacant(e) = completed.entry(field.id) {
   let Some(default)=&field.default else{return Err(Error::InvalidArguments);};
   e.insert(default.clone());
  }
 }
 Ok(())
}
#[cfg(test)]
mod tests{
 use super::*;
 use cel_schema::{Field,Kind};
 #[test]
 fn checksummed_noncanonical_nested_request_is_still_rejected(){
  let payload=[7,1,0,0,0,1,0,0,0,6,1,0,0,0,7,2,0,0,0,2,0,0,0,0,1,0,0,0,0];
  let mut data=encode(&WireEnvelope{actor_type_id:42,schema_version:1,handler_id:1,request_id:9,arguments:Value::Record(BTreeMap::new())}).unwrap();
  data.truncate(HEADER);data[52..56].copy_from_slice(&(payload.len()as u32).to_le_bytes());data.extend_from_slice(&payload);
  let digest=hash(&[&data[..HEADER_WITHOUT_DIGEST],&payload]);data[HEADER_WITHOUT_DIGEST..HEADER].copy_from_slice(&digest);
  assert_eq!(decode(&data),Err(Error::Schema(cel_schema::Error::Invalid)));
 }
 fn schema(version:u32)->Schema{
  let mut fields=vec![Field{id:1,name:"amount".into(),kind:Kind::I64,default:None}];
  if version==2{
   fields.push(Field{id:2,name:"notify".into(),kind:Kind::Bool,
    default:Some(Value::Bool(false))});
  }
  Schema{type_id:42,version,fields}
 }
 #[test]
 fn roundtrip_canonical_wire(){
  let registry=WireRegistry::new();
  registry.register(42,7,schema(1)).unwrap();
  let original=registry.prepare(42,1,7,55,
   Value::Record(BTreeMap::from([(1,Value::I64(123))]))).unwrap();
  let packet=encode(&original).unwrap();
  assert_eq!(decode(&packet).unwrap(),original);
  let mut corrupted=packet;*corrupted.last_mut().unwrap()^=1;
  assert_eq!(decode(&corrupted),Err(Error::Checksum));
 }
 #[test]
 fn converts_old_message_at_new_version_boundary(){
  let registry=WireRegistry::new();
  registry.register(42,7,schema(1)).unwrap();
  registry.register(42,7,schema(2)).unwrap();
  let old=registry.prepare(42,1,7,23,
   Value::Record(BTreeMap::from([(1,Value::I64(50))]))).unwrap();
  let new=registry.adapt_to_guest(&old,2,42).unwrap();
  assert_eq!(new,Value::Record(BTreeMap::from([
   (0,Value::U64(7)),(1,Value::I64(50)),(2,Value::Bool(false))
  ])));
 }
 #[test]
 fn refuses_breaking_message_schema(){
  let registry=WireRegistry::new();
  registry.register(42,7,schema(1)).unwrap();
  let broken=Schema{type_id:42,version:2,
   fields:vec![Field{id:1,name:"other".into(),kind:Kind::U64,default:None}]};
  assert_eq!(registry.register(42,7,broken),Err(Error::UnsupportedChange));
 }
 #[test]
 fn shallow_encoded_lower_bound_never_exceeds_exact_encoded_size(){
  let cases=vec![
   Value::Null,
   Value::Bool(false),
   Value::Bool(true),
   Value::I64(i64::MIN),
   Value::U64(u64::MAX),
   Value::Text(String::new()),
   Value::Text("hello 世界".into()),
   Value::Bytes(vec![]),
   Value::Bytes(vec![0xAB;4096]),
   Value::Array(vec![]),
   Value::Array(vec![Value::Null;10]),
   Value::Array(vec![Value::Text("x".into()),Value::Array(vec![Value::U64(1)])]),
   Value::Record(BTreeMap::new()),
   Value::Record(BTreeMap::from([
    (1,Value::Null),
    (2,Value::Bool(true)),
    (3,Value::I64(-42)),
    (4,Value::U64(99)),
    (5,Value::Text("payload".into())),
    (6,Value::Bytes(vec![1,2,3,4,5])),
   ])),
   Value::Record(BTreeMap::from([
    (1,Value::Array(vec![])),
    (2,Value::Array(vec![Value::Null,Value::I64(7),Value::Bytes(vec![9;128])])),
    (3,Value::Record(BTreeMap::new())),
    (4,Value::Record(BTreeMap::from([
     (10,Value::Null),
     (20,Value::Text("nested".into())),
     (30,Value::Record(BTreeMap::from([(1,Value::Bool(false))]))),
    ]))),
   ])),
  ];
  for (i,v) in cases.iter().enumerate(){
   let lb=shallow_encoded_lower_bound(v);
   let exact=cel_schema::encoded_size(v).unwrap();
   assert!(lb<=exact,"case {i}: lower bound {lb} exceeded exact encoded_size {exact}");
  }
  // Flat record with scalars/text/bytes should be exact (0 reallocs).
  let flat=&cases[13];
  assert_eq!(shallow_encoded_lower_bound(flat),cel_schema::encoded_size(flat).unwrap());
 }
}


/// A deterministic, canonical wire contract artifact that can be included
/// as signed content in an ARB. A catalog belongs to ONE Actor/version.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct MessageDescriptor{
 pub id:u32,
 pub name:String,
 pub arguments:Vec<cel_schema::Field>,
 pub output:Option<cel_schema::Kind>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct MessageCatalog{
 pub actor_type_id:u128,
 pub version:u32,
 pub messages:Vec<MessageDescriptor>,
}
fn kind_code(kind:cel_schema::Kind)->u64{
 use cel_schema::Kind;
 match kind{
  Kind::Bool=>1,Kind::I64=>2,Kind::U64=>3,Kind::Text=>4,
  Kind::Bytes=>5,Kind::Array=>6,Kind::Record=>7,
 }
}
fn kind_from_code(code:u64)->Result<cel_schema::Kind,Error>{
 use cel_schema::Kind;
 match code{
  1=>Ok(Kind::Bool),2=>Ok(Kind::I64),3=>Ok(Kind::U64),
  4=>Ok(Kind::Text),5=>Ok(Kind::Bytes),
  6=>Ok(Kind::Array),7=>Ok(Kind::Record),
  _=>Err(Error::NonCanonical),
 }
}
fn rec(items:impl IntoIterator<Item=(u32,Value)>)->Value{
 Value::Record(items.into_iter().collect())
}
fn expect_record(value:&Value)->Result<&BTreeMap<u32,Value>,Error>{
 let Value::Record(fields)=value else{return Err(Error::NonCanonical);};
 Ok(fields)
}
fn expect_u64(value:Option<&Value>)->Result<u64,Error>{
 let Some(Value::U64(value))=value else{return Err(Error::NonCanonical);};
 Ok(*value)
}
fn expect_text(value:Option<&Value>)->Result<&str,Error>{
 let Some(Value::Text(value))=value else{return Err(Error::NonCanonical);};
 Ok(value.as_str())
}
fn expect_array(value:Option<&Value>)->Result<&Vec<Value>,Error>{
 let Some(Value::Array(value))=value else{return Err(Error::NonCanonical);};
 Ok(value)
}
impl MessageCatalog{
 pub fn validate(&self)->Result<(),Error>{
  if self.actor_type_id==0||self.version==0||self.messages.len()>4096{
   return Err(Error::InvalidArguments);
  }
  let mut ids=std::collections::HashSet::new();
  let mut names=std::collections::HashSet::new();
  for message in &self.messages{
   if message.id==0||message.name.is_empty()||
    !ids.insert(message.id)||!names.insert(&message.name){
    return Err(Error::DuplicateHandler);
   }
   Schema{type_id:self.actor_type_id,version:self.version,
    fields:message.arguments.clone()}.validate_definition()?;
  }
  Ok(())
 }
 pub fn encode(&self)->Result<Vec<u8>,Error>{
  self.validate()?;
  let mut sorted=self.messages.clone();
  sorted.sort_by_key(|message|message.id);
  let mut defs=Vec::new();
  for message in sorted{
   let mut args=message.arguments;
   args.sort_by_key(|arg|arg.id);
   let fields=args.into_iter().map(|arg|{
    rec([
     (1,Value::U64(arg.id as u64)),
     (2,Value::Text(arg.name)),
     (3,Value::U64(kind_code(arg.kind))),
     (4,arg.default.unwrap_or(Value::Null))
    ])
   }).collect();
   defs.push(rec([
    (1,Value::U64(message.id as u64)),
    (2,Value::Text(message.name)),
    (3,Value::U64(message.output.map(kind_code).unwrap_or(0))),
    (4,Value::Array(fields))
   ]));
  }
  let data=rec([
   (1,Value::Bytes(self.actor_type_id.to_le_bytes().to_vec())),
   (2,Value::U64(self.version as u64)),
   (3,Value::Array(defs)),
  ]);
  let output=encode_value(&data)?;
  if output.len()>MAX_FRAME{return Err(Error::TooLarge);}
  Ok(output)
 }
 pub fn decode(input:&[u8])->Result<Self,Error>{
  if input.len()>MAX_FRAME{return Err(Error::TooLarge);}
  let data=decode_value(input)?;
  let root=expect_record(&data)?;
  if root.len()!=3{return Err(Error::NonCanonical);}
  let Some(Value::Bytes(id_bytes))=root.get(&1) else{return Err(Error::NonCanonical);};
  let actor_type_id=u128::from_le_bytes(id_bytes.as_slice()
   .try_into().map_err(|_|Error::NonCanonical)?);
  let version=u32::try_from(expect_u64(root.get(&2))?)
   .map_err(|_|Error::Version)?;
  let mut messages=Vec::new();
  for def in expect_array(root.get(&3))?{
   let body=expect_record(def)?;
   if body.len()!=4{return Err(Error::NonCanonical);}
   let id=u32::try_from(expect_u64(body.get(&1))?)
    .map_err(|_|Error::NonCanonical)?;
   let name=expect_text(body.get(&2))?.to_owned();
   let output=match expect_u64(body.get(&3))?{
    0=>None,n=>Some(kind_from_code(n)?),
   };
   let mut arguments=Vec::new();
   for field in expect_array(body.get(&4))?{
    let entries=expect_record(field)?;
    if entries.len()!=4{return Err(Error::NonCanonical);}
    let id=u32::try_from(expect_u64(entries.get(&1))?)
     .map_err(|_|Error::NonCanonical)?;
    let name=expect_text(entries.get(&2))?.to_owned();
    let kind=kind_from_code(expect_u64(entries.get(&3))?)?;
    let default=match entries.get(&4){
     Some(Value::Null)=>None,
     Some(value)=>Some(value.clone()),
     None=>return Err(Error::NonCanonical),
    };
    arguments.push(cel_schema::Field{id,name,kind,default});
   }
   messages.push(MessageDescriptor{id,name,arguments,output});
  }
  let catalog=MessageCatalog{actor_type_id,version,messages};
  catalog.validate()?;
  if catalog.encode()?!=input{return Err(Error::NonCanonical);}
  Ok(catalog)
 }
}
impl WireRegistry{
 /// Build a complete, atomically unpublished registry from verified catalogs.
 /// Any incompatible catalog aborts construction without exposing a partially
 /// registered routing table.
 pub fn from_catalogs(catalogs:&[MessageCatalog])->Result<Self,Error>{
  let registry=Self::new();
  let mut published:HashMap<(u128,u32),(&MessageDescriptor,u32)>=HashMap::new();
  // Validate *all* inputs before creating the externally visible registry.
  // WireRegistry::register separately verifies each additive argument schema.
  for catalog in catalogs{
   catalog.validate()?;
   for message in &catalog.messages{
    let key=(catalog.actor_type_id,message.id);
    if let Some((previous,_version))=published.get(&key){
     if previous.name!=message.name||
      previous.output!=message.output{
      return Err(Error::UnsupportedChange);
     }
    }
    published.insert(key,(message,catalog.version));
   }
  }
  for catalog in catalogs{
   for message in &catalog.messages{
    registry.register(catalog.actor_type_id,message.id,
     Schema{
      type_id:catalog.actor_type_id,version:catalog.version,
      fields:message.arguments.clone(),
     })?;
   }
  }
  Ok(registry)
 }
 /// Replace the entire version directory in one write-lock publication.
 /// Readers see either the previous complete table or the new complete table.
 /// Catalog verification and compatibility validation are performed BEFORE
 /// acquiring the publication lock; no partly installed version is exposed.
 pub fn install_catalogs(&self,catalogs:&[MessageCatalog])->Result<(),Error>{
  let next=Self::from_catalogs(catalogs)?;
  self.try_install_prevalidated(next)
 }
 /// Checked atomic publication of an already validated directory that rejects
 /// any schema version below this registry's monotonic `retired_before` floor.
 pub fn try_install_prevalidated(&self,next:Self)->Result<(),Error>{
  let next_state=next.state.into_inner()
   .unwrap_or_else(|poisoned|poisoned.into_inner());
  let previous={
   let mut current=write(&self.state);
   for &(a,v,h) in next_state.entries.keys(){
    if current.is_retired(a,h,v){
     return Err(Error::RetiredSchema);
    }
   }
   for (key,floor) in next_state.retired_before{
    let entry=current.retired_before.entry(key).or_insert(1);
    if floor>*entry{*entry=floor;}
   }
   let mut complete=next_state.entries;
   if !current.retired_before.is_empty(){
    complete.retain(|&(a,v,h),_|!current.is_retired(a,h,v));
   }
   std::mem::replace(&mut current.entries,complete)
  };
  drop(previous);
  Ok(())
 }
 /// Infallible publication of an ALREADY validated whole directory.
 /// The caller must build next via from_catalogs (or equivalent
 /// schema-checked registration) BEFORE committing a native release.
 /// Preserves monotonic `retired_before` floors and strips retired versions.
 /// Drop old schema entries outside the global RwLock.
 pub fn install_prevalidated(&self,next:Self){
  let next_state=next.state.into_inner()
   .unwrap_or_else(|poisoned|poisoned.into_inner());
  let previous={
   let mut current=write(&self.state);
   for (key,floor) in next_state.retired_before{
    let entry=current.retired_before.entry(key).or_insert(1);
    if floor>*entry{*entry=floor;}
   }
   let mut complete=next_state.entries;
   if !current.retired_before.is_empty(){
    complete.retain(|&(a,v,h),_|!current.is_retired(a,h,v));
   }
   std::mem::replace(&mut current.entries,complete)
  };
  drop(previous);
 }
}
#[cfg(test)]
mod catalog_tests{
 use super::*;
 use cel_schema::{Field,Kind};
 #[test]
 fn replacing_prevalidated_directory_retires_old_catalog_all_at_once(){
  let c1=MessageCatalog{actor_type_id:19,version:1,messages:vec![
   MessageDescriptor{id:2,name:"Hello".into(),arguments:vec![],output:None}
  ]};
  let c2=MessageCatalog{actor_type_id:19,version:2,messages:vec![
   MessageDescriptor{id:2,name:"Hello".into(),arguments:vec![],output:None}
  ]};
  let live=WireRegistry::from_catalogs(std::slice::from_ref(&c1)).unwrap();
  let next=WireRegistry::from_catalogs(&[c1,c2]).unwrap();
  live.install_prevalidated(next);
  assert_eq!(live.registered_count(),2);
 }
 #[test]
 fn canonical_catalog_and_atomic_install(){
  let v1=MessageCatalog{actor_type_id:19,version:1,messages:vec![
   MessageDescriptor{id:2,name:"GetGold".into(),arguments:vec![],output:Some(Kind::I64)},
   MessageDescriptor{id:1,name:"Deposit".into(),arguments:vec![
    Field{id:1,name:"amount".into(),kind:Kind::I64,default:None},
   ],output:Some(Kind::I64)},
  ]};
  let encoded=v1.encode().unwrap();
  let decoded=MessageCatalog::decode(&encoded).unwrap();
  assert_eq!(decoded.encode().unwrap(),encoded);
  assert_eq!(decoded.messages.len(),v1.messages.len());
  let registry=WireRegistry::from_catalogs(&[v1]).unwrap();
  assert_eq!(registry.registered_count(),2);
 }
 #[test]
 fn rejects_reused_handler_id_and_changed_reply(){
  let base=MessageCatalog{actor_type_id:5,version:1,messages:vec![
   MessageDescriptor{id:4,name:"Balance".into(),arguments:vec![],
    output:Some(Kind::I64)}
  ]};
  let bad=MessageCatalog{actor_type_id:5,version:2,messages:vec![
   MessageDescriptor{id:4,name:"Balance".into(),arguments:vec![],
    output:Some(Kind::Bool)}
  ]};
  assert!(matches!(WireRegistry::from_catalogs(&[base,bad]),
   Err(Error::UnsupportedChange)));
 }
 #[test]
 fn duplicate_ids_refused(){
  let m=MessageDescriptor{id:1,name:"A".into(),arguments:vec![],output:None};
  let c=MessageCatalog{actor_type_id:1,version:1,messages:vec![m.clone(),m]};
  assert_eq!(c.validate(),Err(Error::DuplicateHandler));
 }

 #[test]
 fn schema_retirement_window_rejects_old_versions_and_reregistration(){
  let make_schema=|version:u32|{
   let mut fields=vec![cel_schema::Field{id:1,name:"amount".into(),kind:cel_schema::Kind::I64,default:None}];
   if version==2{
    fields.push(cel_schema::Field{id:2,name:"notify".into(),kind:cel_schema::Kind::Bool,default:Some(Value::Bool(false))});
   }
   Schema{type_id:42,version,fields}
  };
  let registry=WireRegistry::new();
  registry.register(42,7,make_schema(1)).unwrap();
  registry.register(42,7,make_schema(2)).unwrap();
  let v1_env=registry.prepare(42,1,7,1,Value::Record(BTreeMap::from([(1,Value::I64(5))]))).unwrap();
  // Retiring below an unregistered version fails closed
  assert_eq!(registry.retire_versions_below(42,7,3),Err(Error::UnknownSchema));
  // Retire v1 while v2 is active
  assert_eq!(registry.retire_versions_below(42,7,2),Ok(1));
  assert_eq!(registry.min_active_version(42,7),Some(2));
  assert_eq!(registry.prepare(42,1,7,2,Value::Record(BTreeMap::from([(1,Value::I64(5))]))),Err(Error::RetiredSchema));
  assert_eq!(registry.adapt_to_guest(&v1_env,2,42),Err(Error::RetiredSchema));
  assert_eq!(registry.register(42,7,make_schema(1)),Err(Error::RetiredSchema));
  // v2 remains active and usable
  let v2_env=registry.prepare(42,2,7,3,Value::Record(BTreeMap::from([(1,Value::I64(9)),(2,Value::Bool(true))]))).unwrap();
  assert!(registry.adapt_to_guest(&v2_env,2,42).is_ok());
 }
 #[test]
 fn adapt_to_guest_same_and_cross_version_preserves_default_precedence_and_errors(){
  let v1=Schema{type_id:42,version:1,fields:vec![
   cel_schema::Field{id:1,name:"amount".into(),kind:cel_schema::Kind::I64,default:None},
   cel_schema::Field{id:2,name:"tag".into(),kind:cel_schema::Kind::Text,default:Some(Value::Text("v1-default".into()))},
  ]};
  let v2=Schema{type_id:42,version:2,fields:vec![
   cel_schema::Field{id:1,name:"amount".into(),kind:cel_schema::Kind::I64,default:None},
   cel_schema::Field{id:2,name:"tag".into(),kind:cel_schema::Kind::Text,default:Some(Value::Text("v2-default".into()))},
   cel_schema::Field{id:3,name:"flag".into(),kind:cel_schema::Kind::Bool,default:Some(Value::Bool(true))},
  ]};
  let registry=WireRegistry::new();
  registry.register(42,7,v1).unwrap();
  registry.register(42,7,v2).unwrap();
  // Cross-version: omitted field 2 in v1 envelope must get v1-default, field 3 gets v2 default
  let env_v1=registry.prepare(42,1,7,10,Value::Record(BTreeMap::from([(1,Value::I64(5))]))).unwrap();
  let adapted=registry.adapt_to_guest(&env_v1,2,42).unwrap();
  assert_eq!(adapted,Value::Record(BTreeMap::from([
   (0,Value::U64(7)),(1,Value::I64(5)),(2,Value::Text("v1-default".into())),(3,Value::Bool(true)),
  ])));
  // Same-version with omitted defaults
  let env_v2_partial=registry.prepare(42,2,7,11,Value::Record(BTreeMap::from([(1,Value::I64(8))]))).unwrap();
  let adapted_same=registry.adapt_to_guest(&env_v2_partial,2,42).unwrap();
  assert_eq!(adapted_same,Value::Record(BTreeMap::from([
   (0,Value::U64(7)),(1,Value::I64(8)),(2,Value::Text("v2-default".into())),(3,Value::Bool(true)),
  ])));
  // Downgrade rejected
  assert_eq!(registry.adapt_to_guest(&env_v2_partial,1,42),Err(Error::UnsupportedChange));
  // Wrong type / unknown field rejected
  let bad_env=WireEnvelope{
   actor_type_id:42,schema_version:2,handler_id:7,request_id:12,
   arguments:Value::Record(BTreeMap::from([(1,Value::I64(8)),(99,Value::Bool(false))])),
  };
  assert_eq!(registry.adapt_to_guest(&bad_env,2,42),Err(Error::Schema(cel_schema::Error::Incompatible(99))));
 }

 #[test]
 fn install_prevalidated_preserves_retired_floor_and_strips_retired_versions(){
  let c1=MessageCatalog{actor_type_id:77,version:1,messages:vec![
   MessageDescriptor{id:1,name:"Ping".into(),arguments:vec![],output:None}
  ]};
  let c2=MessageCatalog{actor_type_id:77,version:2,messages:vec![
   MessageDescriptor{id:1,name:"Ping".into(),arguments:vec![],output:None}
  ]};
  let live=WireRegistry::from_catalogs(&[c1.clone(),c2.clone()]).unwrap();
  assert_eq!(live.retire_versions_below(77,1,2),Ok(1));
  // Checked install_catalogs must reject catalogs that include retired v1.
  assert_eq!(live.install_catalogs(&[c1.clone(),c2.clone()]),Err(Error::RetiredSchema));
  // Infallible install_prevalidated preserves floor and strips retired v1.
  let next=WireRegistry::from_catalogs(&[c1,c2]).unwrap();
  live.install_prevalidated(next);
  assert_eq!(live.min_active_version(77,1),Some(2));
  assert_eq!(live.registered_count(),1);
  assert_eq!(live.prepare(77,1,1,9,Value::Record(BTreeMap::new())),Err(Error::RetiredSchema));
  assert!(live.prepare(77,2,1,10,Value::Record(BTreeMap::new())).is_ok());
 }
}
