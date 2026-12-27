//! Bounded logical values for message/state/checkpoint boundaries.
//!
//! No native pointers, offsets, padding, capacity storage or LLVM aggregate
//! bytes enter this format. The expected full logical descriptor is checked
//! before decoding. The existing inline codec remains a separate format.
use std::collections::{HashMap,HashSet};
use crate::sum_layout::{ValueShape,Value,AtomId,FloatValue,WideInt,WideValue,narrow_value,max_heap_bytes,max_container_items,MAX_TEXT_BYTES,MAX_ATOM_BYTES};
use celc_parser::float::FloatKind;
use crate::owned_boundary;
use celc_parser::Expr;

pub const MAX_BYTES:usize=celc_parser::value_limits::DEFAULT_MAX_WIRE_BYTES;
pub const MAX_DESCRIPTOR_BYTES:usize=celc_parser::value_limits::DEFAULT_MAX_WIRE_DESCRIPTOR_BYTES;
pub const MAX_NODES:usize=celc_parser::value_limits::DEFAULT_MAX_WIRE_NODES;
pub const MAX_DEPTH:usize=celc_parser::value_limits::DEFAULT_MAX_TYPE_DEPTH;
#[inline]
pub fn max_wire_bytes()->usize{celc_parser::value_limits::max_wire_bytes().unwrap_or(MAX_BYTES)}
#[inline]
pub fn max_descriptor_bytes()->usize{celc_parser::value_limits::max_wire_descriptor_bytes().unwrap_or(MAX_DESCRIPTOR_BYTES)}
#[inline]
pub fn max_wire_nodes()->usize{celc_parser::value_limits::max_wire_nodes().unwrap_or(MAX_NODES)}
#[inline]
pub fn max_wire_depth()->usize{crate::sum_layout::max_type_depth()}
// Type descriptors share the compiler's graph resource budget. The wire
// descriptor byte budget is checked separately as bytes are emitted.
const MAX_SHAPE_NODES:usize=celc_parser::ast_budget::MAX_AST_NODES;
const MAGIC:&[u8;8]=b"CELVAL01";
/// Header 2 replaces the inline descriptor with its 128-bit digest:
/// magic(8) + payload length(4) + digest(16).
const MAGIC2:&[u8;8]=b"CELVAL02";
const HEADER:usize=16;
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct Error(pub String);
impl std::fmt::Display for Error{
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str(&self.0)}
}
impl std::error::Error for Error{}
type Result<T>=std::result::Result<T,Error>;
fn fail<T>(message:&str)->Result<T>{Err(Error(message.into()))}

struct Budget{remaining:usize,literal_bytes:usize}
impl Budget{
 fn new(remaining:usize)->Self{Self{remaining,literal_bytes:max_wire_bytes()}}
 fn visit(&mut self,depth:usize)->Result<()>{
  if depth>max_wire_depth()||self.remaining==0{return fail("portable value depth/node limit exceeded");}
  self.remaining-=1;Ok(())
 }
 fn count(&self,count:usize)->Result<()>{
  if count>self.remaining{return fail("portable collection exceeds remaining node budget");}Ok(())
 }
 fn literal(&mut self,count:usize)->Result<()>{
  self.literal_bytes=self.literal_bytes.checked_sub(count).ok_or_else(||Error("portable constant literal byte limit exceeded".into()))?;Ok(())
 }
}
fn validate_shape(shape:&ValueShape)->Result<()>{
 fn visit(shape:&ValueShape,budget:&mut Budget,depth:usize)->Result<()>{
  budget.visit(depth)?;
  match shape{
   ValueShape::Option(child)|ValueShape::Vector(child)|ValueShape::Array(child,_)|
   ValueShape::Slice(child)|ValueShape::Map(child)=>visit(child,budget,depth+1)?,
   ValueShape::Result(ok,error)=>{visit(ok,budget,depth+1)?;visit(error,budget,depth+1)?;}
   ValueShape::Struct{fields,..}=>for (_,child) in fields{visit(child,budget,depth+1)?;},
   ValueShape::Enum{variants,..}=>for (_,child) in variants{if let Some(child)=child{visit(child,budget,depth+1)?;}},
   _=>{},
  }
  Ok(())
 }
 visit(shape,&mut Budget::new(MAX_SHAPE_NODES),0)?;
 // Admission follows the language's existing shape/element quotas. Layout
 // validates that profile; it is never used to lay out portable bytes.
 shape.layout().map_err(|error|Error(error.0))?;Ok(())
}
struct Output{bytes:Vec<u8>,limit:usize}
impl Output{
 fn new(limit:usize)->Self{Self{bytes:Vec::new(),limit}}
 fn put(&mut self,bytes:&[u8])->Result<()>{
  if self.bytes.len().checked_add(bytes.len()).is_none_or(|length|length>self.limit){return fail("portable encoded byte limit exceeded");}
  self.bytes.try_reserve(bytes.len()).map_err(|_|Error("portable allocation failed".into()))?;
  self.bytes.extend_from_slice(bytes);Ok(())
 }
 fn number(&mut self,value:usize)->Result<()>{
  self.put(&u32::try_from(value).map_err(|_|Error("portable length overflow".into()))?.to_le_bytes())
 }
 fn text(&mut self,value:&str)->Result<()>{self.put(value.as_bytes())}
 fn name(&mut self,value:&str)->Result<()>{self.text(&format!("{}:",value.len()))?;self.text(value)}
}
/// Exact logical identity, including nominal names and field/variant order.
/// No target size, alignment, pointer width or native ABI version is included.
pub fn descriptor(shape:&ValueShape)->Result<String>{
 fn write(shape:&ValueShape,out:&mut Output)->Result<()>{
  match shape{
   ValueShape::I64=>out.text("i64"),ValueShape::U64=>out.text("u64"),ValueShape::Bool=>out.text("bool"),
   ValueShape::Narrow(kind)=>out.text(kind.name()),
   ValueShape::Float(kind)=>out.text(kind.name()),
   ValueShape::Wide(kind)=>out.text(kind.name()),
   ValueShape::Char=>out.text("char"),
   ValueShape::Text=>out.text("InlineString240"),ValueShape::HeapText=>out.text("String"),ValueShape::Binary=>out.text("Binary"),
   ValueShape::Atom=>out.text("atom"),
   ValueShape::Vector(child)|ValueShape::Slice(child)|ValueShape::Option(child)|ValueShape::Array(child,_)=>{
    out.text(match shape{ValueShape::Vector(_)=>"Vec<",ValueShape::Slice(_)=>"Slice<",ValueShape::Option(_)=>"Option<",_=>"Array<"})?;
    write(child,out)?;if let ValueShape::Array(_,length)=shape{out.text(&format!(";{length}"))?;}out.text(">")
   }
   ValueShape::Result(ok,error)=>{out.text("Result<")?;write(ok,out)?;out.text(",")?;write(error,out)?;out.text(">")}
   ValueShape::Map(_)=>{
    let (key,value)=shape.map_parts().map_err(|error|Error(error.0))?;
    out.text("Map<")?;write(key,out)?;out.text(",")?;write(value,out)?;out.text(">")
   }
   ValueShape::Struct{name,fields}=>{
    out.text("Struct<")?;out.name(name)?;
    for (name,child) in fields{out.text(";")?;out.name(name)?;out.text("=")?;write(child,out)?;}
    out.text(">")
   }
   ValueShape::Enum{name,variants}=>{
    out.text("Enum<")?;out.name(name)?;
    for (name,child) in variants{
     out.text(";")?;out.name(name)?;out.text("=")?;
     if let Some(child)=child{write(child,out)?;}else{out.text("unit")?;}
    }
    out.text(">")
   }
  }
 }
 validate_shape(shape)?;
 let mut out=Output::new(max_descriptor_bytes());out.text("CEL-VALUE-TYPE-v1:")?;write(shape,&mut out)?;
 String::from_utf8(out.bytes).map_err(|_|Error("invalid portable descriptor UTF-8".into()))
}
#[derive(PartialEq,Eq,Hash)]
enum Key{I64(i64),U64(u64),Bool(bool),Atom(AtomId),Text(String)}
fn key(value:&Value)->Result<Key>{
 match value{
  Value::I64(value)=>Ok(Key::I64(*value)),Value::U64(value)=>Ok(Key::U64(*value)),
  Value::Bool(value)=>Ok(Key::Bool(*value)),Value::Text(value)=>Ok(Key::Text(value.clone())),
  Value::Atom(value)=>Ok(Key::Atom(*value)),
  _=>fail("portable Map has an invalid key"),
 }
}
trait ValueOutput{
 fn put(&mut self,bytes:&[u8])->Result<()>;
 fn put_zero_counted(&mut self,byte_len:usize)->Result<()>{
  let _=byte_len;
  fail("put_zero_counted only supported in deferred sizing")
 }
 fn reserve_blit(&mut self,byte_len:usize)->Result<Option<&mut [u8]>>{
  let _=byte_len;
  Ok(None)
 }
 fn number(&mut self,value:usize)->Result<()>{
  self.put(&u32::try_from(value).map_err(|_|Error("portable length overflow".into()))?.to_le_bytes())
 }
 fn deferred(&self)->bool{false}
}
impl ValueOutput for Output{
 fn put(&mut self,bytes:&[u8])->Result<()>{Output::put(self,bytes)}
 fn reserve_blit(&mut self,byte_len:usize)->Result<Option<&mut [u8]>>{
  let old_len=self.bytes.len();
  let new_len=old_len.checked_add(byte_len).ok_or_else(||Error("portable encoded byte limit exceeded".into()))?;
  if new_len>self.limit{return fail("portable encoded byte limit exceeded");}
  self.bytes.try_reserve(byte_len).map_err(|_|Error("portable allocation failed".into()))?;
  self.bytes.resize(new_len,0);
  Ok(Some(&mut self.bytes[old_len..new_len]))
 }
}
struct EncodedSize{remaining:usize}
impl ValueOutput for EncodedSize{
 fn put(&mut self,bytes:&[u8])->Result<()>{
  self.remaining=self.remaining.checked_sub(bytes.len()).ok_or_else(||Error("portable encoded byte limit exceeded".into()))?;
  Ok(())
 }
 fn put_zero_counted(&mut self,byte_len:usize)->Result<()>{
  self.remaining=self.remaining.checked_sub(byte_len).ok_or_else(||Error("portable encoded byte limit exceeded".into()))?;
  Ok(())
 }
 fn deferred(&self)->bool{true}
}
/// Check the bytes, nodes and tags of an already validated, carrier-free
/// descriptor without copying its payload. Values whose storage changes at a
/// portable boundary still take the eager path to preserve resource accounting.
pub fn validate_deferred_value(shape:&ValueShape,value:&Value)->Result<()>{
 crate::perf_telemetry::record_validate_deferred_value("value_wire::validate_deferred_value");
 let mut out=EncodedSize{remaining:max_wire_bytes()};
 out.put(&[0;28])?;
 write_value(shape,value,&mut out,&mut Budget::new(max_wire_nodes()),0)
}

#[inline]
fn primitive_blit_width(shape:&ValueShape)->Option<usize>{
 match shape{
  ValueShape::Bool=>Some(1),
  ValueShape::Narrow(kind)=>Some((kind.bits()/8) as usize),
  ValueShape::Float(kind)=>Some((kind.bits()/8) as usize),
  ValueShape::Char=>Some(4),
  ValueShape::I64|ValueShape::U64=>Some(8),
  ValueShape::Wide(_)=>Some(16),
  _=>None,
 }
}

#[inline]
fn encode_primitive_elem(shape:&ValueShape,value:&Value,dst:&mut [u8])->Result<()>{
 match (shape,value){
  (ValueShape::I64,Value::I64(v))=>dst.copy_from_slice(&v.to_le_bytes()),
  (ValueShape::U64,Value::U64(v))=>dst.copy_from_slice(&v.to_le_bytes()),
  (ValueShape::Narrow(kind),v) if narrow_value(*kind,v)=>{
   let n=match v{Value::I64(x)=>*x as u64,Value::U64(x)=>*x,_=>return fail("value does not match its portable shape")};
   dst.copy_from_slice(&n.to_le_bytes()[..dst.len()]);
  }
  (ValueShape::Float(FloatKind::F32),Value::Float(FloatValue::F32(bits)))=>dst.copy_from_slice(&bits.to_le_bytes()),
  (ValueShape::Float(FloatKind::F64),Value::Float(FloatValue::F64(bits)))=>dst.copy_from_slice(&bits.to_le_bytes()),
  (ValueShape::Wide(WideInt::I128),Value::Wide(WideValue::I128(v)))=>dst.copy_from_slice(&v.to_le_bytes()),
  (ValueShape::Wide(WideInt::U128),Value::Wide(WideValue::U128(v)))=>dst.copy_from_slice(&v.to_le_bytes()),
  (ValueShape::Char,Value::Char(c))=>dst.copy_from_slice(&u32::from(*c).to_le_bytes()),
  (ValueShape::Bool,Value::Bool(b))=>dst[0]=u8::from(*b),
  _=>return fail("value does not match its portable shape"),
 }
 Ok(())
}

fn write_value(shape:&ValueShape,value:&Value,out:&mut impl ValueOutput,budget:&mut Budget,depth:usize)->Result<()>{
 budget.visit(depth)?;
 match (shape,value){
  (ValueShape::I64,Value::I64(value))=>out.put(&value.to_le_bytes()),
  (ValueShape::U64,Value::U64(value))=>out.put(&value.to_le_bytes()),
  (shape@(ValueShape::Narrow(_)|ValueShape::Float(_)|ValueShape::Wide(_)|ValueShape::Char),value)=>out.put(&shape.encode(value).map_err(|error|Error(error.0))?),
  (ValueShape::Bool,Value::Bool(value))=>out.put(&[u8::from(*value)]),
  (ValueShape::Atom,Value::Atom(name))=>{
   if name.len()>MAX_ATOM_BYTES{return fail("portable atom exceeds quota");}
   out.number(name.len())?;out.put(name.as_bytes())
  }
  (ValueShape::Text|ValueShape::HeapText,Value::Text(value))=>{
   if value.len()>if *shape==ValueShape::Text{MAX_TEXT_BYTES}else{max_heap_bytes()}{return fail("portable String exceeds its quota");}
   out.number(value.len())?;out.put(value.as_bytes())
  }
  (ValueShape::Binary,Value::Bytes(value))=>{
   if out.deferred()&&(!value.is_unique_vec()||value.capacity()!=value.len()){return fail("portable Binary requires eager normalization");}
   if value.len()>max_heap_bytes(){return fail("portable Binary exceeds its quota");}
   out.number(value.len())?;out.put(value)
  }
  (ValueShape::Binary,Value::Owned(handle)) if !out.deferred()=>{
   let bytes=crate::heap_codec::materialize_heap_bytes(handle.raw()).map_err(Error)?;
   if bytes.len()>max_heap_bytes(){return fail("portable Binary exceeds its quota");}
   out.number(bytes.len())?;out.put(&bytes)
  }
  (ValueShape::Array(child,count),Value::Array(values))=>{
   if values.len()!=*count{return fail("portable array length mismatch");}
   write_sequence(child,values,out,budget,depth)
  }
  (ValueShape::Slice(child),Value::Slice(values))=>{
   if values.len()>shape.sequence_capacity().map_err(|error|Error(error.0))?{return fail("portable slice exceeds capacity");}
   write_sequence(child,values,out,budget,depth)
  }
  (ValueShape::Vector(child),Value::Vector{elements,capacity})=>{
   if out.deferred()&&(*capacity!=elements.len()||elements.capacity()!=elements.len()){return fail("portable Vec requires eager normalization");}
   let stride=child.layout().map_err(|error|Error(error.0))?.size;
   if elements.len()>*capacity||*capacity>max_container_items()||capacity.checked_mul(stride).is_none_or(|bytes|bytes>max_heap_bytes()){
    return fail("portable Vec violates its length/capacity quota");
   }
   write_sequence(child,elements,out,budget,depth)
  }
  (ValueShape::Map(_),Value::Map(entries))=>{
   if out.deferred(){return fail("portable Map requires eager normalization");}
   let (key_shape,value_shape)=shape.map_parts().map_err(|error|Error(error.0))?;
   if entries.len()>shape.sequence_capacity().map_err(|error|Error(error.0))?{return fail("portable Map exceeds capacity");}
   budget.count(entries.len().checked_mul(2).ok_or_else(||Error("portable Map length overflow".into()))?)?;
   out.number(entries.len())?;let mut seen=HashSet::new();
   for (entry_key,value) in entries{
    write_value(key_shape,entry_key,out,budget,depth+1)?;
    if !seen.insert(key(entry_key)?){return fail("duplicate portable Map key");}
    write_value(value_shape,value,out,budget,depth+1)?;
   }
   Ok(())
  }
  (ValueShape::Struct{fields,..},Value::Record(values))=>{
   if fields.len()!=values.len(){return fail("portable struct field count mismatch");}
   out.number(values.len())?;
   for ((_,child),value) in fields.iter().zip(values){write_value(child,value,out,budget,depth+1)?;}Ok(())
  }
  (ValueShape::Option(_),Value::None)=>out.put(&[0]),
  (ValueShape::Option(child),Value::Some(value))=>{out.put(&[1])?;write_value(child,value,out,budget,depth+1)}
  (ValueShape::Result(ok,_),Value::Ok(value))=>{out.put(&[0])?;write_value(ok,value,out,budget,depth+1)}
  (ValueShape::Result(_,error),Value::Err(value))=>{out.put(&[1])?;write_value(error,value,out,budget,depth+1)}
  (ValueShape::Enum{variants,..},Value::Variant{tag,payload})=>{
   let (_,child)=variants.get(*tag as usize).ok_or_else(||Error("invalid portable enum tag".into()))?;
   if variants.len()>256{out.number(*tag as usize)?;}else{out.put(&[*tag as u8])?;}
   match (child,payload){
    (None,None)=>Ok(()),(Some(child),Some(value))=>write_value(child,value,out,budget,depth+1),
    _=>fail("portable enum payload does not match active variant"),
   }
  }
  _=>fail("value does not match its portable shape"),
 }
}
/// BulkBlit (#24): fixed-width primitive numeric/boolean/char sequences serialize as a single
/// contiguous little-endian block charging 1 node budget (plus byte quota) instead of `2 * N`
/// recursive node visits and `N` per-element `Vec<u8>` allocations, while remaining 100%
/// wire-identical to `CELVAL02`.
fn write_sequence(child:&ValueShape,values:&[Value],out:&mut impl ValueOutput,budget:&mut Budget,depth:usize)->Result<()>{
 if let Some(width)=primitive_blit_width(child){
  if !values.is_empty(){budget.visit(depth+1)?;}
  out.number(values.len())?;
  let total_bytes=values.len().checked_mul(width).ok_or_else(||Error("portable encoded byte limit exceeded".into()))?;
  if out.deferred(){
   out.put_zero_counted(total_bytes)?;
   let mut scratch=[0u8;16];
   for v in values{encode_primitive_elem(child,v,&mut scratch[..width])?;}
   return Ok(());
  }
  if let Some(dst)=out.reserve_blit(total_bytes)?{
   if width>0{
    for (v,slot) in values.iter().zip(dst.chunks_exact_mut(width)){
     encode_primitive_elem(child,v,slot)?;
    }
   }
   return Ok(());
  }
 }
 budget.count(values.len())?;out.number(values.len())?;
 for value in values{write_value(child,value,out,budget,depth+1)?;}Ok(())
}
/// Encode semantic values. Vec capacity is checked but deliberately omitted.
///
/// An `Owned<T>` handle is process-local, so a carrier in the descriptor
/// triggers boundary freezing: the wire shape replaces it with a `Binary`
/// holding a self-describing portable value tree. Ordinary values take the
/// unchanged path and pay only one substring check on a string we already
/// had to build.
const fn const_descriptor_digest(descriptor:&[u8])->[u8;16]{
 let mut a=0xcbf29ce484222325u64;let mut b=0x84222325cbf29ce4u64;
 let mut i=0;
 while i<descriptor.len(){
  let byte=descriptor[i] as u64;
  a=(a^byte).wrapping_mul(0x100000001b3);
  b=(b^byte).wrapping_mul(0x100000001b3);
  i+=1;
 }
 let ab=a.to_le_bytes();let bb=b.to_le_bytes();
 [ab[0],ab[1],ab[2],ab[3],ab[4],ab[5],ab[6],ab[7],bb[0],bb[1],bb[2],bb[3],bb[4],bb[5],bb[6],bb[7]]
}
#[inline]
fn fast_static_digest(shape:&ValueShape)->Option<[u8;16]>{
 if max_descriptor_bytes()<64{return None;}
 const D_BIN:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Binary");
 const D_STR:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:String");
 const D_TXT:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:InlineString240");
 const D_RES_U64_STR:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Result<u64,String>");
 const D_RES_I64_STR:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Result<i64,String>");
 const D_RES_BOOL_STR:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Result<bool,String>");
 const D_RES_U64_TXT:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Result<u64,InlineString240>");
 const D_RES_I64_TXT:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Result<i64,InlineString240>");
 const D_OPT_U64:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Option<u64>");
 const D_OPT_I64:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Option<i64>");
 const D_OPT_BOOL:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Option<bool>");
 const D_OPT_BIN:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Option<Binary>");
 const D_OPT_STR:[u8;16]=const_descriptor_digest(b"CEL-VALUE-TYPE-v1:Option<String>");
 match shape{
  ValueShape::Binary=>Some(D_BIN),
  ValueShape::HeapText=>Some(D_STR),
  ValueShape::Text=>Some(D_TXT),
  ValueShape::Result(ok,err)=>match (ok.as_ref(),err.as_ref()){
   (ValueShape::U64,ValueShape::HeapText)=>Some(D_RES_U64_STR),
   (ValueShape::I64,ValueShape::HeapText)=>Some(D_RES_I64_STR),
   (ValueShape::Bool,ValueShape::HeapText)=>Some(D_RES_BOOL_STR),
   (ValueShape::U64,ValueShape::Text)=>Some(D_RES_U64_TXT),
   (ValueShape::I64,ValueShape::Text)=>Some(D_RES_I64_TXT),
   _=>None,
  },
  ValueShape::Option(inner)=>match inner.as_ref(){
   ValueShape::U64=>Some(D_OPT_U64),
   ValueShape::I64=>Some(D_OPT_I64),
   ValueShape::Bool=>Some(D_OPT_BOOL),
   ValueShape::Binary=>Some(D_OPT_BIN),
   ValueShape::HeapText=>Some(D_OPT_STR),
   _=>None,
  },
  _=>None,
 }
}
pub fn encode(shape:&ValueShape,value:&Value)->Result<Vec<u8>>{
 if let Some(digest)=fast_static_digest(shape){
  return encode_digested(shape,&digest,value);
 }
 let descriptor=descriptor(shape)?;
 if owned_boundary::descriptor_has_carrier(&descriptor){
  let (wire_shape,wire_value)=owned_boundary::freeze(shape,value).map_err(Error)?;
  let wire_descriptor=crate::value_wire::descriptor(&wire_shape)?;
  return encode_described(&wire_shape,&wire_descriptor,&wire_value);
 }
 encode_described(shape,&descriptor,value)
}
pub(crate) fn encode_described(shape:&ValueShape,descriptor:&str,value:&Value)->Result<Vec<u8>>{
 encode_digested(shape,&descriptor_digest(descriptor.as_bytes()),value)
}
/// Identity of the exact descriptor, in the header instead of the descriptor
/// itself. A nested Heap node otherwise repeats a full schema at every level,
/// which makes a 64-node chain 13.5 KiB of descriptors alone.
pub fn descriptor_digest(descriptor:&[u8])->[u8;16]{
 let mut a=0xcbf29ce484222325u64;let mut b=0x84222325cbf29ce4u64;
 for byte in descriptor{
  a=(a^u64::from(*byte)).wrapping_mul(0x100000001b3);
  b=(b^u64::from(*byte)).wrapping_mul(0x100000001b3);
 }
 let mut digest=[0u8;16];
 digest[..8].copy_from_slice(&a.to_le_bytes());
 digest[8..].copy_from_slice(&b.to_le_bytes());
 digest
}
pub fn encode_digested(shape:&ValueShape,digest:&[u8;16],value:&Value)->Result<Vec<u8>>{
 // Fast-path common portable shapes with exact single-allocation encoding.
 match (shape,value){
  (ValueShape::Result(ok,_),Value::Ok(inner))=>{
   match (ok.as_ref(),inner.as_ref()){
    (ValueShape::U64,Value::U64(n))=>{
     let mut out=Vec::with_capacity(37);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&9u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(0);
     out.extend_from_slice(&n.to_le_bytes());
     return Ok(out);
    }
    (ValueShape::I64,Value::I64(n))=>{
     let mut out=Vec::with_capacity(37);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&9u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(0);
     out.extend_from_slice(&n.to_le_bytes());
     return Ok(out);
    }
    (ValueShape::Bool,Value::Bool(b))=>{
     let mut out=Vec::with_capacity(30);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&2u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(0);
     out.push(u8::from(*b));
     return Ok(out);
    }
    _=>{}
   }
  }
  (ValueShape::Option(_),Value::None)=>{
   let mut out=Vec::with_capacity(29);
   out.extend_from_slice(MAGIC2);
   out.extend_from_slice(&1u32.to_le_bytes());
   out.extend_from_slice(digest);
   out.push(0);
   return Ok(out);
  }
  (ValueShape::Option(inner_shape),Value::Some(inner))=>{
   match (inner_shape.as_ref(),inner.as_ref()){
    (ValueShape::U64,Value::U64(n))=>{
     let mut out=Vec::with_capacity(37);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&9u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(1);
     out.extend_from_slice(&n.to_le_bytes());
     return Ok(out);
    }
    (ValueShape::I64,Value::I64(n))=>{
     let mut out=Vec::with_capacity(37);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&9u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(1);
     out.extend_from_slice(&n.to_le_bytes());
     return Ok(out);
    }
    (ValueShape::Bool,Value::Bool(b))=>{
     let mut out=Vec::with_capacity(30);
     out.extend_from_slice(MAGIC2);
     out.extend_from_slice(&2u32.to_le_bytes());
     out.extend_from_slice(digest);
     out.push(1);
     out.push(u8::from(*b));
     return Ok(out);
    }
    _=>{}
   }
  }
  (ValueShape::Binary,Value::Bytes(bytes))=>{
   if bytes.len()<=max_heap_bytes(){
    if let Some(total)=bytes.len().checked_add(32){
     if total<=max_wire_bytes(){
      if let (Ok(payload_len),Ok(blen))=(u32::try_from(bytes.len()+4),u32::try_from(bytes.len())){
       let mut out=Vec::with_capacity(total);
       out.extend_from_slice(MAGIC2);
       out.extend_from_slice(&payload_len.to_le_bytes());
       out.extend_from_slice(digest);
       out.extend_from_slice(&blen.to_le_bytes());
       out.extend_from_slice(bytes);
       return Ok(out);
      }
     }
    }
   }
  }
  (ValueShape::Text|ValueShape::HeapText,Value::Text(text))=>{
   let limit=if *shape==ValueShape::Text{MAX_TEXT_BYTES}else{max_heap_bytes()};
   if text.len()<=limit{
    if let Some(total)=text.len().checked_add(32){
     if total<=max_wire_bytes(){
      if let (Ok(payload_len),Ok(tlen))=(u32::try_from(text.len()+4),u32::try_from(text.len())){
       let mut out=Vec::with_capacity(total);
       out.extend_from_slice(MAGIC2);
       out.extend_from_slice(&payload_len.to_le_bytes());
       out.extend_from_slice(digest);
       out.extend_from_slice(&tlen.to_le_bytes());
       out.extend_from_slice(text.as_bytes());
       return Ok(out);
      }
     }
    }
   }
  }
  _=>{}
 }
 crate::perf_telemetry::record_value_wire_encode("value_wire::encode_digested");
 let mut out=Output::new(max_wire_bytes());
 out.put(MAGIC2)?;out.number(0)?;out.put(digest)?;
 let payload=out.bytes.len();
 write_value(shape,value,&mut out,&mut Budget::new(max_wire_nodes()),0)?;
 let length=u32::try_from(out.bytes.len()-payload).map_err(|_|Error("portable length overflow".into()))?;
 out.bytes[8..12].copy_from_slice(&length.to_le_bytes());
 Ok(out.bytes)
}
struct Input<'a>{bytes:&'a [u8],position:usize}
impl<'a> Input<'a>{
 fn remaining(&self)->usize{self.bytes.len().saturating_sub(self.position)}
 fn take(&mut self,length:usize)->Result<&'a [u8]>{
  let end=self.position.checked_add(length).ok_or_else(||Error("portable length overflow".into()))?;
  let bytes=self.bytes.get(self.position..end).ok_or_else(||Error("truncated portable value".into()))?;
  self.position=end;Ok(bytes)
 }
 fn array<const N:usize>(&mut self)->Result<[u8;N]>{self.take(N)?.try_into().map_err(|_|Error("truncated portable number".into()))}
 fn number(&mut self)->Result<usize>{Ok(u32::from_le_bytes(self.array()?) as usize)}
 fn byte(&mut self)->Result<u8>{Ok(self.take(1)?[0])}
 fn end(&self)->Result<()>{if self.position!=self.bytes.len(){return fail("trailing portable value bytes");}Ok(())}
}
#[derive(Clone,Copy,PartialEq,Eq)]
enum AtomPolicy{ExistingOnly,Intern}
#[derive(PartialEq,Eq,Hash)]
enum DryKey<'a>{I64(i64),U64(u64),Bool(bool),Text(&'a str),Atom(&'a str)}
fn validate_wire_value<'a>(shape:&ValueShape,input:&mut Input<'a>,budget:&mut Budget,depth:usize)->Result<Option<DryKey<'a>>>{
 budget.visit(depth)?;
 match shape{
  ValueShape::I64=>Ok(Some(DryKey::I64(i64::from_le_bytes(input.array()?)))),
  ValueShape::U64=>Ok(Some(DryKey::U64(u64::from_le_bytes(input.array()?)))),
  ValueShape::Narrow(kind)=>{shape.decode(input.take((kind.bits()/8) as usize)?).map_err(|e|Error(e.0))?;Ok(None)}
  ValueShape::Float(kind)=>{shape.decode(input.take((kind.bits()/8) as usize)?).map_err(|e|Error(e.0))?;Ok(None)}
  ValueShape::Wide(_)=>{shape.decode(input.take(16)?).map_err(|e|Error(e.0))?;Ok(None)}
  ValueShape::Char=>{shape.decode(input.take(4)?).map_err(|e|Error(e.0))?;Ok(None)}
  ValueShape::Bool=>Ok(Some(DryKey::Bool(match input.byte()?{0=>false,1=>true,_=>return fail("invalid portable bool")}))),
  ValueShape::Atom=>{
   let count=input.number()?;
   if count>MAX_ATOM_BYTES{return fail("portable atom exceeds quota");}
   let name=std::str::from_utf8(input.take(count)?).map_err(|_|Error("portable atom is not UTF-8".into()))?;
   Ok(Some(DryKey::Atom(name)))
  }
  ValueShape::Text|ValueShape::HeapText=>{
   let count=input.number()?;
   if count>if *shape==ValueShape::Text{MAX_TEXT_BYTES}else{max_heap_bytes()}{return fail("portable String exceeds quota");}
   let text=std::str::from_utf8(input.take(count)?).map_err(|_|Error("portable String is not UTF-8".into()))?;
   Ok(Some(DryKey::Text(text)))
  }
  ValueShape::Binary=>{
   let count=input.number()?;
   if count>max_heap_bytes(){return fail("portable Binary exceeds quota");}
   input.take(count)?;Ok(None)
  }
  ValueShape::Array(child,length)=>{
   let count=input.number()?;if count!=*length{return fail("portable array length mismatch");}
   validate_wire_sequence(child,count,input,budget,depth)?;
   Ok(None)
  }
  ValueShape::Slice(child)|ValueShape::Vector(child)=>{
   let count=input.number()?;
   if count>shape.sequence_capacity().map_err(|e|Error(e.0))?{return fail("portable collection exceeds capacity");}
   validate_wire_sequence(child,count,input,budget,depth)?;
   Ok(None)
  }
  ValueShape::Map(_)=>{
   let (key_shape,value_shape)=shape.map_parts().map_err(|e|Error(e.0))?;
   let count=input.number()?;
   if count>shape.sequence_capacity().map_err(|e|Error(e.0))?{return fail("portable Map exceeds capacity");}
   if count>input.remaining(){return fail("truncated portable Map");}
   budget.count(count.checked_mul(2).ok_or_else(||Error("portable Map length overflow".into()))?)?;
   let mut seen=HashSet::new();
   for _ in 0..count{
    let k=validate_wire_value(key_shape,input,budget,depth+1)?.ok_or_else(||Error("invalid portable Map key".into()))?;
    if !seen.insert(k){return fail("duplicate portable Map key");}
    validate_wire_value(value_shape,input,budget,depth+1)?;
   }
   Ok(None)
  }
  ValueShape::Struct{fields,..}=>{
   if input.number()?!=fields.len(){return fail("portable struct field count mismatch");}
   for (_,child) in fields{validate_wire_value(child,input,budget,depth+1)?;}
   Ok(None)
  }
  ValueShape::Option(child)=>match input.byte()?{0=>Ok(None),1=>{validate_wire_value(child,input,budget,depth+1)?;Ok(None)},_=>fail("invalid portable Option tag")},
  ValueShape::Result(ok,error)=>match input.byte()?{0=>{validate_wire_value(ok,input,budget,depth+1)?;Ok(None)},1=>{validate_wire_value(error,input,budget,depth+1)?;Ok(None)},_=>fail("invalid portable Result tag")},
  ValueShape::Enum{variants,..}=>{
   let tag=if variants.len()>256{u32::try_from(input.number()?).map_err(|_|Error("invalid portable enum tag".into()))?}else{u32::from(input.byte()?)};
   let (_,child)=variants.get(tag as usize).ok_or_else(||Error("invalid portable enum tag".into()))?;
   if let Some(child)=child{validate_wire_value(child,input,budget,depth+1)?;}
   Ok(None)
  }
 }
}
fn validate_wire_sequence<'a>(child:&ValueShape,count:usize,input:&mut Input<'a>,budget:&mut Budget,depth:usize)->Result<()>{
 if let Some(width)=primitive_blit_width(child){
  if count>0{budget.visit(depth+1)?;}
  let total_bytes=count.checked_mul(width).ok_or_else(||Error("portable length overflow".into()))?;
  let raw=input.take(total_bytes)?;
  match child{
   ValueShape::Bool=>{
    if raw.iter().any(|&b|b>1){return fail("invalid portable bool");}
   }
   ValueShape::Char=>{
    for chunk in raw.chunks_exact(4){
     if char::from_u32(u32::from_le_bytes(chunk.try_into().unwrap())).is_none(){
      return fail("invalid Unicode scalar value");
     }
    }
   }
   _=>{}
  }
  return Ok(());
 }
 if count>input.remaining(){return fail("truncated portable collection");}
 budget.count(count)?;
 for _ in 0..count{validate_wire_value(child,input,budget,depth+1)?;}
 Ok(())
}
const NEEDS_ATOM_INTERN:&str="__cel_needs_atom_intern";
fn values(child:&ValueShape,input:&mut Input<'_>,count:usize,budget:&mut Budget,depth:usize,atoms:AtomPolicy)->Result<Vec<Value>>{
 if let Some(width)=primitive_blit_width(child){
  if count>0{budget.visit(depth+1)?;}
  let total_bytes=count.checked_mul(width).ok_or_else(||Error("portable length overflow".into()))?;
  let raw=input.take(total_bytes)?;
  let mut out=Vec::new();
  out.try_reserve_exact(count).map_err(|_|Error("portable collection allocation failed".into()))?;
  match child{
   ValueShape::I64=>{
    for c in raw.chunks_exact(8){out.push(Value::I64(i64::from_le_bytes(c.try_into().unwrap())));}
   }
   ValueShape::U64=>{
    for c in raw.chunks_exact(8){out.push(Value::U64(u64::from_le_bytes(c.try_into().unwrap())));}
   }
   ValueShape::Bool=>{
    for &b in raw{
     out.push(Value::Bool(match b{0=>false,1=>true,_=>return fail("invalid portable bool")}));
    }
   }
   ValueShape::Narrow(kind)=>{
    let signed=kind.signed();
    for c in raw.chunks_exact(width){
     let mut buf=[0u8;8];
     buf[..width].copy_from_slice(c);
     if signed{
      if c[width-1]&0x80!=0{buf[width..].fill(0xff);}
      out.push(Value::I64(i64::from_le_bytes(buf)));
     }else{
      out.push(Value::U64(u64::from_le_bytes(buf)));
     }
    }
   }
   ValueShape::Float(FloatKind::F32)=>{
    for c in raw.chunks_exact(4){out.push(Value::Float(FloatValue::F32(u32::from_le_bytes(c.try_into().unwrap()))));}
   }
   ValueShape::Float(FloatKind::F64)=>{
    for c in raw.chunks_exact(8){out.push(Value::Float(FloatValue::F64(u64::from_le_bytes(c.try_into().unwrap()))));}
   }
   ValueShape::Wide(WideInt::I128)=>{
    for c in raw.chunks_exact(16){out.push(Value::Wide(WideValue::I128(i128::from_le_bytes(c.try_into().unwrap()))));}
   }
   ValueShape::Wide(WideInt::U128)=>{
    for c in raw.chunks_exact(16){out.push(Value::Wide(WideValue::U128(u128::from_le_bytes(c.try_into().unwrap()))));}
   }
   ValueShape::Char=>{
    for c in raw.chunks_exact(4){
     let ch=char::from_u32(u32::from_le_bytes(c.try_into().unwrap())).ok_or_else(||Error("invalid Unicode scalar value".into()))?;
     out.push(Value::Char(ch));
    }
   }
   _=>unreachable!(),
  }
  return Ok(out);
 }
 if count>input.remaining(){return fail("truncated portable collection");}
 budget.count(count)?;let mut values=Vec::new();values.try_reserve_exact(count).map_err(|_|Error("portable collection allocation failed".into()))?;
 for _ in 0..count{values.push(read_value_with(child,input,budget,depth+1,atoms)?);}Ok(values)
}
fn read_value(shape:&ValueShape,input:&mut Input<'_>,budget:&mut Budget,depth:usize)->Result<Value>{
 read_value_with(shape,input,budget,depth,AtomPolicy::Intern)
}
fn read_value_with(shape:&ValueShape,input:&mut Input<'_>,budget:&mut Budget,depth:usize,atoms:AtomPolicy)->Result<Value>{
 budget.visit(depth)?;
 Ok(match shape{
  ValueShape::I64=>Value::I64(i64::from_le_bytes(input.array()?)),
  ValueShape::U64=>Value::U64(u64::from_le_bytes(input.array()?)),
  ValueShape::Narrow(kind)=>shape.decode(input.take((kind.bits()/8) as usize)?).map_err(|error|Error(error.0))?,
  ValueShape::Float(kind)=>shape.decode(input.take((kind.bits()/8) as usize)?).map_err(|error|Error(error.0))?,
  ValueShape::Wide(_)=>shape.decode(input.take(16)?).map_err(|error|Error(error.0))?,
  ValueShape::Char=>shape.decode(input.take(4)?).map_err(|error|Error(error.0))?,
  ValueShape::Bool=>Value::Bool(match input.byte()?{0=>false,1=>true,_=>return fail("invalid portable bool")}),
  ValueShape::Atom=>{
   let count=input.number()?;
   if count>MAX_ATOM_BYTES{return fail("portable atom exceeds quota");}
   let name=std::str::from_utf8(input.take(count)?).map_err(|_|Error("portable atom is not UTF-8".into()))?;
   if let Some(id)=AtomId::existing(name){Value::Atom(id)}
   else if atoms==AtomPolicy::ExistingOnly{return fail(NEEDS_ATOM_INTERN);}
   else{Value::atom(name).map_err(|e|Error(e.to_string()))?}
  }
  ValueShape::Text|ValueShape::HeapText=>{
   let count=input.number()?;
   if count>if *shape==ValueShape::Text{MAX_TEXT_BYTES}else{max_heap_bytes()}{return fail("portable String exceeds quota");}
   let text=std::str::from_utf8(input.take(count)?).map_err(|_|Error("portable String is not UTF-8".into()))?;
   Value::Text(text.to_owned())
  }
  ValueShape::Binary=>{
   let count=input.number()?;
   if count>max_heap_bytes(){return fail("portable Binary exceeds quota");}
   Value::Bytes(input.take(count)?.to_vec().into())
  }
  ValueShape::Array(child,length)=>{
   let count=input.number()?;if count!=*length{return fail("portable array length mismatch");}
   Value::Array(values(child,input,count,budget,depth,atoms)?)
  }
  ValueShape::Slice(child)|ValueShape::Vector(child)=>{
   let count=input.number()?;
   if count>shape.sequence_capacity().map_err(|error|Error(error.0))?{return fail("portable collection exceeds capacity");}
   let elements=values(child,input,count,budget,depth,atoms)?;
   if matches!(shape,ValueShape::Vector(_)){Value::Vector{elements:elements.into(),capacity:count}}else{Value::Slice(elements)}
  }
  ValueShape::Map(_)=>{
   let (key_shape,value_shape)=shape.map_parts().map_err(|error|Error(error.0))?;
   let count=input.number()?;
   if count>shape.sequence_capacity().map_err(|error|Error(error.0))?{return fail("portable Map exceeds capacity");}
   if count>input.remaining(){return fail("truncated portable Map");}
   budget.count(count.checked_mul(2).ok_or_else(||Error("portable Map length overflow".into()))?)?;
   let mut entries=Vec::new();entries.try_reserve_exact(count).map_err(|_|Error("portable Map allocation failed".into()))?;
   let mut seen=HashSet::new();
   for _ in 0..count{
    let entry_key=read_value_with(key_shape,input,budget,depth+1,atoms)?;
    if !seen.insert(key(&entry_key)?){return fail("duplicate portable Map key");}
    entries.push((entry_key,read_value_with(value_shape,input,budget,depth+1,atoms)?));
   }
   Value::Map(entries.into())
  }
  ValueShape::Struct{fields,..}=>{
   if input.number()?!=fields.len(){return fail("portable struct field count mismatch");}
   let mut result=Vec::new();
   for (_,child) in fields{result.push(read_value_with(child,input,budget,depth+1,atoms)?);}Value::Record(result)
  }
  ValueShape::Option(child)=>match input.byte()?{0=>Value::None,1=>Value::Some(Box::new(read_value_with(child,input,budget,depth+1,atoms)?)),_=>return fail("invalid portable Option tag")},
  ValueShape::Result(ok,error)=>match input.byte()?{0=>Value::Ok(Box::new(read_value_with(ok,input,budget,depth+1,atoms)?)),1=>Value::Err(Box::new(read_value_with(error,input,budget,depth+1,atoms)?)),_=>return fail("invalid portable Result tag")},
  ValueShape::Enum{variants,..}=>{
   let tag=if variants.len()>256{u32::try_from(input.number()?).map_err(|_|Error("invalid portable enum tag".into()))?}else{u32::from(input.byte()?)};
   let (_,child)=variants.get(tag as usize).ok_or_else(||Error("invalid portable enum tag".into()))?;
   Value::Variant{tag,payload:child.as_ref().map(|child|read_value_with(child,input,budget,depth+1,atoms).map(Box::new)).transpose()?}
  }
 })
}
/// Recognise the pre-freeze carrier encoding: a `CELVAL01/2` header keyed by
/// the *logical* shape's descriptor digest. Modern frozen carriers are keyed
/// by the wire shape instead (a carrier becomes `Binary`), so the two formats
/// cannot share a digest. These bytes carry plain process-local handles and
/// cannot be recovered; report them as an obsolete format, not as corruption.
/// Only call this for shapes that actually contain a carrier: for an ordinary
/// shape the logical digest is exactly the modern one.
pub(crate) fn legacy_encoding(descriptor: &str, bytes: &[u8]) -> bool {
    let expected = descriptor_digest(descriptor.as_bytes());
    if bytes.len() < HEADER { return false; }
    let mut input = Input { bytes, position: 0 };
    let Ok(magic) = input.array::<8>() else { return false; };
    if &magic == MAGIC2 {
        let Ok(length) = input.number() else { return false; };
        let Ok(digest) = input.array::<16>() else { return false; };
        return digest == expected && input.take(length).is_ok() && input.end().is_ok();
    }
    if &magic == MAGIC {
        let Ok(descriptor_length) = input.number() else { return false; };
        let Ok(length) = input.number() else { return false; };
        if descriptor_length > max_descriptor_bytes() { return false; }
        let Ok(inlined) = input.take(descriptor_length) else { return false; };
        return descriptor_digest(inlined) == expected
            && input.take(length).is_ok()
            && input.end().is_ok();
    }
    false
}
fn payload_input<'a>(expected:&[u8;16],bytes:&'a [u8])->Result<Input<'a>>{
 if bytes.len()<HEADER||bytes.len()>max_wire_bytes(){return fail("portable carrier byte limit/header mismatch");}
 let mut input=Input{bytes,position:0};
 let magic=input.array::<8>()?;
 if &magic==MAGIC2{
  let payload_length=input.number()?;
  if input.take(16)?!=expected{return fail("portable descriptor identity mismatch");}
  let payload=input.take(payload_length)?;input.end()?;
  return Ok(Input{bytes:payload,position:0});
 }
 if &magic!=MAGIC{return fail("unsupported portable carrier version");}
 // Version 1 carriers inline the descriptor; accept them by digest.
 let descriptor_length=input.number()?;let payload_length=input.number()?;
 if descriptor_length>max_descriptor_bytes(){return fail("portable descriptor identity mismatch");}
 if descriptor_digest(input.take(descriptor_length)?)!=*expected{return fail("portable descriptor identity mismatch");}
 let payload=input.take(payload_length)?;input.end()?;
 Ok(Input{bytes:payload,position:0})
}
/// Strictly decode one complete, exact-shape carrier. No capacity or native
/// memory is restored: a decoded Vec starts with capacity equal to its length.
/// Frozen carriers are thawed into fresh local handles on this side.
pub fn decode(shape:&ValueShape,bytes:&[u8])->Result<Value>{
 if let Some(digest)=fast_static_digest(shape){
  return decode_digested(shape,&digest,bytes);
 }
 let descriptor=descriptor(shape)?;
 if owned_boundary::descriptor_has_carrier(&descriptor){
  if legacy_encoding(&descriptor,bytes){
   return fail(owned_boundary::LEGACY_CARRIER_MESSAGE);
  }
  let wire_shape=owned_boundary::wire_shape(shape);
  let wire_descriptor=crate::value_wire::descriptor(&wire_shape)?;
  let wire_value=decode_described(&wire_shape,&wire_descriptor,bytes)?;
  return owned_boundary::thaw(shape,&wire_value).map_err(Error);
 }
 decode_described(shape,&descriptor,bytes)
}
pub(crate) fn decode_described(shape:&ValueShape,descriptor:&str,bytes:&[u8])->Result<Value>{
 decode_digested(shape,&descriptor_digest(descriptor.as_bytes()),bytes)
}
pub(crate) fn decode_digested(shape:&ValueShape,digest:&[u8;16],bytes:&[u8])->Result<Value>{
 let payload=payload_input(digest,bytes)?;
 // Fast path: try decoding with existing atoms only so malformed payloads
 // never leak newly interned atoms into the process-global atom table (D-01).
 let mut fast_input=Input{bytes:payload.bytes,position:payload.position};
 match read_value_with(shape,&mut fast_input,&mut Budget::new(max_wire_nodes()),0,AtomPolicy::ExistingOnly){
  Ok(value)=>{fast_input.end()?;Ok(value)}
  Err(err) if err.0==NEEDS_ATOM_INTERN=>{
   let mut check_input=Input{bytes:payload.bytes,position:payload.position};
   validate_wire_value(shape,&mut check_input,&mut Budget::new(max_wire_nodes()),0)?;
   check_input.end()?;
   let mut full_input=Input{bytes:payload.bytes,position:payload.position};
   let value=read_value_with(shape,&mut full_input,&mut Budget::new(max_wire_nodes()),0,AtomPolicy::Intern)?;
   full_input.end()?;
   Ok(value)
  }
  Err(err)=>Err(err),
 }
}
/// Decode a portable value without interning any new atoms (for untrusted inputs).
pub fn decode_existing_atoms(shape:&ValueShape,bytes:&[u8])->Result<Value>{
 let descriptor=descriptor(shape)?;
 let digest=descriptor_digest(descriptor.as_bytes());
 let mut input=payload_input(&digest,bytes)?;
 let value=read_value_with(shape,&mut input,&mut Budget::new(max_wire_nodes()),0,AtomPolicy::ExistingOnly)
  .map_err(|e|if e.0==NEEDS_ATOM_INTERN{Error("unknown atom in untrusted portable value".into())}else{e})?;
 input.end()?;
 Ok(value)
}

/// Read a heap-backed list one link at a time, keeping the encoded tail in
/// the original byte slice. The caller supplies the concrete list shape.
pub struct ListReader<'shape> {
    pub head_shape: &'shape ValueShape,
    digest: [u8; 16],
}

impl<'shape> ListReader<'shape> {
    pub fn new(shape: &'shape ValueShape) -> Result<Self> {
        let ValueShape::Enum { variants, .. } = shape else {
            return fail("expected a heap-backed list enum");
        };
        let [(empty, None), (cons, Some(ValueShape::Struct { fields, .. }))] = variants.as_slice() else {
            return fail("expected empty and cons list variants");
        };
        let [(head_name, head), (tail_name, ValueShape::Struct { fields: carrier, .. })] = fields.as_slice() else {
            return fail("expected list head and tail fields");
        };
        if empty != "Empty" || cons != "Cons" || head_name != "head" || tail_name != "tail"
            || !matches!(carrier.as_slice(), [(field, ValueShape::Binary)] if field == crate::monomorphize::heap::FIELD)
        {
            return fail("invalid heap-backed list layout");
        }
        Ok(Self { head_shape: head, digest: descriptor_digest(descriptor(shape)?.as_bytes()) })
    }

    pub fn read<'bytes>(&self, bytes: &'bytes [u8]) -> Result<Option<(Value, &'bytes [u8])>> {
        let mut input = payload_input(&self.digest, bytes)?;
        let node = match input.byte()? {
            0 => None,
            1 => {
                if input.number()? != 2 { return fail("portable list link field count mismatch"); }
                // Account for the enum, link struct, tail carrier and Binary.
                let head = read_value(self.head_shape, &mut input, &mut Budget::new(max_wire_nodes().saturating_sub(4)), 2)?;
                if input.number()? != 1 { return fail("portable list tail field count mismatch"); }
                let length = input.number()?;
                Some((head, input.take(length)?))
            }
            _ => return fail("invalid portable list tag"),
        };
        input.end()?;
        Ok(node)
    }
}

/// Cursor retaining the current list tail in its original representation.
pub struct ListTail(ListStorage);
enum ListStorage {
    Wire(crate::sum_layout::SharedBytes, std::ops::Range<usize>),
    Local(crate::heap_codec::OwnedHandle),
}
impl ListTail {
    pub fn first(value: &Value) -> Result<Option<(&Value, Self)>> {
        if matches!(value, Value::Variant { tag: 0, payload: None }) { return Ok(None); }
        if let Value::Variant { tag: 1, payload: Some(link) } = value {
            if let Value::Record(fields) = link.as_ref() {
                if let [head, Value::Record(carrier)] = fields.as_slice() {
                    let tail = match carrier.as_slice() {
                        [Value::Bytes(bytes)] => ListStorage::Wire(bytes.clone(), 0..bytes.len()),
                        [Value::Owned(handle)] => ListStorage::Local(handle.clone()),
                        _ => return fail("invalid list tail carrier"),
                    };
                    return Ok(Some((head, Self(tail))));
                }
            }
        }
        fail("invalid list value")
    }

    pub fn next(self, reader: &ListReader<'_>) -> Result<Option<(Value, Self)>> {
        match self.0 {
            ListStorage::Wire(bytes, range) => {
                let Some((head, rest)) = reader.read(&bytes[range])? else { return Ok(None); };
                let offset = rest.as_ptr() as usize - bytes.as_ptr() as usize;
                let range = offset..offset + rest.len();
                Ok(Some((head, Self(ListStorage::Wire(bytes, range)))))
            }
            ListStorage::Local(handle) => {
                let (_, digest, value) = crate::heap_codec::lazy_heap_cell(handle.raw()).map_err(Error)?;
                if digest != reader.digest { return fail("portable list digest mismatch"); }
                Ok(Self::first(&value)?.map(|(head, tail)| (head.clone(), tail)))
            }
        }
    }

    fn same_local_node(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (ListStorage::Local(a), ListStorage::Local(b)) if a.raw() == b.raw())
    }
}

/// Logical equality dereferences `Owned<T>` carriers into another value tree,
/// so recursion depth and total visited nodes are both bounded: a hostile or
/// deeply linked chain must not turn a comparison into unbounded recursion.
const MAX_EQUAL_DEPTH: usize = 4096;

pub(crate) fn pattern_equal(shape: &ValueShape, left: &Value, right: &Value, lists: &[String]) -> Result<bool> {
    let mut nodes = max_wire_nodes();
    equal(shape, left, right, lists, 0, &mut nodes)
}

fn equal(
    shape: &ValueShape, left: &Value, right: &Value, lists: &[String],
    depth: usize, nodes: &mut usize,
) -> Result<bool> {
    use Value as V;
    use ValueShape as S;
    if depth > MAX_EQUAL_DEPTH || *nodes == 0 {
        return fail("logical equality depth/node limit exceeded");
    }
    *nodes -= 1;
    // A carrier is a process-local handle, not a logical value. Dereference
    // both cells and compare their payload trees. Identical handles short
    // circuit (clones share one cell) and also stop self-referential chains.
    if owned_boundary::is_carrier(shape) {
        let left_handle = owned_boundary::carrier_handle(left).map_err(Error)?;
        let right_handle = owned_boundary::carrier_handle(right).map_err(Error)?;
        if left_handle == right_handle { return Ok(true); }
        let (payload, left_digest, left_value) = crate::heap_codec::owned_cell(left_handle).map_err(Error)?;
        let (_, right_digest, right_value) = crate::heap_codec::owned_cell(right_handle).map_err(Error)?;
        if left_digest != right_digest { return Ok(false); }
        return equal(payload.as_ref(), &left_value, &right_value, lists, depth + 1, nodes);
    }
    let pair = match (shape, left, right) {
        (S::Enum { name, .. }, _, _) if lists.contains(name) => {
            let (left, right) = match (ListTail::first(left)?, ListTail::first(right)?) {
                (Some(left), Some(right)) => (left, right),
                (None, None) => return Ok(true),
                _ => return Ok(false),
            };
            let reader = ListReader::new(shape)?;
            if !equal(reader.head_shape, left.0, right.0, lists, depth + 1, nodes)? { return Ok(false); }
            let (mut left, mut right) = (left.1, right.1);
            loop {
                if left.same_local_node(&right) { return Ok(true); }
                match (left.next(&reader)?, right.next(&reader)?) {
                    (None, None) => return Ok(true),
                    (Some((left_head, left_tail)), Some((right_head, right_tail))) => {
                        if !equal(reader.head_shape, &left_head, &right_head, lists, depth + 1, nodes)? { return Ok(false); }
                        (left, right) = (left_tail, right_tail);
                    }
                    _ => return Ok(false),
                }
            }
        }
        (S::Vector(child), V::Vector { elements: left, .. }, V::Vector { elements: right, .. }) => {
            if left == right { return Ok(true); }
            if left.len() != right.len() { return Ok(false); }
            for (left, right) in left.iter().zip(right.iter()) {
                if !equal(child, left, right, lists, depth + 1, nodes)? { return Ok(false); }
            }
            return Ok(true);
        }
        (S::Array(child, _) | S::Slice(child) | S::Vector(child),
            V::Array(left) | V::Slice(left),
            V::Array(right) | V::Slice(right)) => {
            if left.len() != right.len() { return Ok(false); }
            for (left, right) in left.iter().zip(right) {
                if !equal(child, left, right, lists, depth + 1, nodes)? { return Ok(false); }
            }
            return Ok(true);
        }
        (S::Map(_), V::Map(left), V::Map(right)) => {
            if left.len() != right.len() { return Ok(false); }
            let (_, value_shape) = shape.map_parts().map_err(|error| Error(error.0))?;
            let right = right.iter().map(|(k, v)| Ok((key(k)?, v))).collect::<Result<HashMap<_, _>>>()?;
            for (k, value) in left {
                let Some(other) = right.get(&key(k)?) else { return Ok(false); };
                if !equal(value_shape, value, other, lists, depth + 1, nodes)? { return Ok(false); }
            }
            return Ok(true);
        }
        (S::Struct { fields, .. }, V::Record(left), V::Record(right)) => {
            if fields.len() != left.len() || left.len() != right.len() { return Ok(false); }
            for ((_, shape), (left, right)) in fields.iter().zip(left.iter().zip(right)) {
                if !equal(shape, left, right, lists, depth + 1, nodes)? { return Ok(false); }
            }
            return Ok(true);
        }
        (S::Enum { variants, .. }, V::Variant { tag, payload: left }, V::Variant { tag: right_tag, payload: right }) if tag == right_tag => {
            match (variants.get(*tag as usize), left, right) {
                (Some((_, Some(child))), Some(left), Some(right)) => (child, left, right),
                (Some((_, None)), None, None) => return Ok(true),
                _ => return fail("invalid variant in pattern comparison"),
            }
        }
        (S::Option(child) | S::Result(child, _), V::Some(left) | V::Ok(left), V::Some(right) | V::Ok(right)) =>
            (child.as_ref(), left, right),
        (S::Result(_, child), V::Err(left), V::Err(right)) => (child.as_ref(), left, right),
        (S::Float(_), V::Float(left), V::Float(right)) => return Ok(left.equal(*right)),
        (S::Binary, V::Owned(left), V::Owned(right)) => {
            if left == right { return Ok(true); }
            let (left_shape, left_digest, left_value) = crate::heap_codec::lazy_heap_cell(left.raw()).map_err(Error)?;
            let (_, right_digest, right_value) = crate::heap_codec::lazy_heap_cell(right.raw()).map_err(Error)?;
            if left_digest != right_digest { return Ok(false); }
            return equal(left_shape.as_ref(), &left_value, &right_value, lists, depth + 1, nodes);
        }
        (S::Binary, V::Owned(handle), V::Bytes(bytes)) | (S::Binary, V::Bytes(bytes), V::Owned(handle)) => {
            let materialized = crate::heap_codec::materialize_heap_bytes(handle.raw()).map_err(Error)?;
            return Ok(materialized.as_slice() == bytes.as_slice());
        }
        _ => return Ok(left == right),
    };
    equal(pair.0, pair.1, pair.2, lists, depth + 1, nodes)
}

/// Evaluate only literals, nominal/sum constructors and the bounded empty /
/// literal container constructors below. No Handler or arbitrary call runs.
pub fn constant_value(shape:&ValueShape,expr:&Expr)->Result<Value>{
 validate_shape(shape)?;
 let value=constant(shape,expr,&mut Budget::new(max_wire_nodes()),0)?;
 // Also bound encoded bytes before a contract retains this default value.
 encode(shape,&value)?;Ok(value)
}
fn unsigned(expr:&Expr,budget:&mut Budget,mut depth:usize)->Result<usize>{
 let mut expr=expr;
 loop{budget.visit(depth)?;if let Expr::Group(inner)=expr{expr=inner;depth+=1;}else{break;}}
 match expr{
  Expr::Integer(value) if *value>=0=>usize::try_from(*value).map_err(|_|Error("constant integer overflow".into())),
  Expr::UnsignedInteger(value)=>usize::try_from(*value).map_err(|_|Error("constant integer overflow".into())),
  _=>fail("constant bound requires a nonnegative integer literal"),
 }
}
fn call(expr:&Expr)->Option<(&str,&[Expr])>{
 let Expr::Call{callee,arguments}=expr else{return None;};
 let Expr::Variable(name)=callee.as_ref()else{return None;};Some((name,arguments))
}
fn constant(shape:&ValueShape,expr:&Expr,budget:&mut Budget,depth:usize)->Result<Value>{
 budget.visit(depth)?;
 if let Expr::Group(inner)=expr{return constant(shape,inner,budget,depth+1);}
 Ok(match (shape,expr){
  (ValueShape::I64,Expr::Integer(value))=>Value::I64(*value),
  (ValueShape::I64,Expr::Unary{operator,operand}) if operator=="-"=>{
   let Value::I64(value)=constant(shape,operand,budget,depth+1)?else{return fail("invalid signed constant");};
   Value::I64(value.checked_neg().ok_or_else(||Error("signed constant overflow".into()))?)
  }
  (ValueShape::U64,Expr::Integer(value)) if *value>=0=>Value::U64(*value as u64),
  (ValueShape::U64,Expr::UnsignedInteger(value))=>Value::U64(*value),
  (ValueShape::Narrow(kind),expr)=>celc_parser::narrow::integer_literal(expr)
   .and_then(|value|crate::sum_layout::narrow_literal(*kind,value))
   .ok_or_else(||Error(format!("constant does not fit {}",kind.name())))?,
  (ValueShape::Float(kind),expr)=>celc_parser::float::literal_value(*kind,expr).map(Value::Float)
   .ok_or_else(||Error(format!("constant does not fit {}",kind.name())))?,
  (ValueShape::Wide(kind),expr)=>celc_parser::wide::literal(*kind,expr).map(Value::Wide)
   .ok_or_else(||Error(format!("constant does not fit {}",kind.name())))?,
  (ValueShape::Char,Expr::Char(value))=>Value::Char(*value),
  (ValueShape::Bool,Expr::Boolean(value))=>Value::Bool(*value),
  (ValueShape::Text|ValueShape::HeapText,Expr::String(value))=>{
   budget.literal(value.len())?;Value::Text(value.clone())
  }
  (ValueShape::Atom,Expr::Atom(name))=>{
   if name.len()>MAX_ATOM_BYTES{return fail("atom constant exceeds quota");}
   budget.literal(name.len())?;Value::atom(name).map_err(|e|Error(e.to_string()))?
  }
  (ValueShape::Array(child,length),Expr::Array(values)) if values.len()==*length=>Value::Array(values.iter()
   .map(|value|constant(child,value,budget,depth+1)).collect::<Result<Vec<_>>>()?),
  (ValueShape::Slice(child),Expr::Slice{base,start,end})=>{
   let mut source=base.as_ref();let mut source_depth=depth+1;
   loop{budget.visit(source_depth)?;if let Expr::Group(inner)=source{source=inner;source_depth+=1;}else{break;}}
   let Expr::Array(elements)=source else{return fail("constant slice requires a literal array");};
   validate_shape(&ValueShape::Array(child.clone(),elements.len()))?;
   let first=start.as_deref().map(|value|unsigned(value,budget,depth+1)).transpose()?.unwrap_or(0);
   let last=end.as_deref().map(|value|unsigned(value,budget,depth+1)).transpose()?.unwrap_or(elements.len());
   if first>last||last>elements.len(){return fail("constant slice bounds are invalid");}
   let elements=elements.iter().map(|value|constant(child,value,budget,source_depth+1)).collect::<Result<Vec<_>>>()?;
   Value::Slice(elements.into_iter().skip(first).take(last-first).collect())
  }
  (ValueShape::Struct{name,fields},Expr::Record{name:actual,fields:values})=>{
   if name!=actual||fields.len()!=values.len(){return fail("constant record nominal identity/field count mismatch");}
   let mut seen=HashSet::new();
   for (name,_) in values{if !seen.insert(name)||!fields.iter().any(|(field,_)|field==name){return fail("duplicate/unknown constant record field");}}
   Value::Record(fields.iter().map(|(name,child)|{
    let (_,value)=values.iter().find(|(field,_)|field==name).ok_or_else(||Error("missing constant record field".into()))?;
    constant(child,value,budget,depth+1)
   }).collect::<Result<Vec<_>>>()?)
  }
  (ValueShape::Option(_),Expr::Variable(name)) if name=="None"=>Value::None,
  (ValueShape::Option(child),_)=>match call(expr){
   Some(("None",[]))=>Value::None,Some(("Some",[value]))=>Value::Some(Box::new(constant(child,value,budget,depth+1)?)),
   _=>return fail("invalid constant Option constructor"),
  }
  (ValueShape::Result(ok,error),_)=>match call(expr){
   Some(("Ok",[value]))=>Value::Ok(Box::new(constant(ok,value,budget,depth+1)?)),
   Some(("Err",[value]))=>Value::Err(Box::new(constant(error,value,budget,depth+1)?)),
   _=>return fail("invalid constant Result constructor"),
  }
  (ValueShape::Enum{name,variants},_)=>{
   let (qualified,args)=match expr{Expr::Variable(name)=>(name.as_str(),&[][..]),_=>call(expr).ok_or_else(||Error("invalid constant enum constructor".into()))?};
   let (owner,member)=qualified.rsplit_once("::").ok_or_else(||Error("constant enum constructor must be qualified".into()))?;
   if owner!=name{return fail("constant enum nominal identity mismatch");}
   let (tag,(_,child))=variants.iter().enumerate().find(|(_, (name,_))|name==member).ok_or_else(||Error("unknown constant enum variant".into()))?;
   let payload=match (child,args){(None,[])=>None,(Some(child),[value])=>Some(Box::new(constant(child,value,budget,depth+1)?)),_=>return fail("constant enum payload arity mismatch")};
   Value::Variant{tag:tag as u32,payload}
  }
  (ValueShape::Vector(child),_)=>match call(expr){
   Some(("vec_new",[]))=>Value::Vector{elements:Default::default(),capacity:0},
   Some(("vec_with_capacity",[capacity]))=>Value::Vector{elements:Default::default(),capacity:unsigned(capacity,budget,depth+1)?},
   Some(("vec_from",[source]))=>{
    let mut source=source;let mut source_depth=depth+1;
    loop{budget.visit(source_depth)?;if let Expr::Group(inner)=source{source=inner;source_depth+=1;}else{break;}}
    let Expr::Array(values)=source else{return fail("constant vec_from requires a literal array");};
    validate_shape(&ValueShape::Vector(child.clone()))?;
    let elements=values.iter().map(|value|constant(child,value,budget,depth+1)).collect::<Result<Vec<_>>>()?;
    Value::Vector{capacity:elements.len(),elements:elements.into()}
   }
   _=>return fail("constant Vec requires vec_new/vec_with_capacity/vec_from literal"),
  }
  (ValueShape::Map(_),Expr::MapLiteral(values))=>{
   let (key_shape,value_shape)=shape.map_parts().map_err(|error|Error(error.0))?;
   let mut entries:Vec<(Value,Value)>=Vec::new();let mut positions:HashMap<Key,usize>=HashMap::new();
   for (k,v) in values{
    let k=constant(key_shape,k,budget,depth+1)?;let v=constant(value_shape,v,budget,depth+1)?;let id=key(&k)?;
    if let Some(&index)=positions.get(&id){entries[index].1=v;}else{
     positions.insert(id,entries.len());entries.push((k,v));
    }
   }
   Value::Map(entries.into())
  }
  (ValueShape::Map(_),_) if matches!(call(expr),Some(("map_new",[])))=>Value::Map(Default::default()),
  (ValueShape::Binary,Expr::BinaryLiteral(values))=>{
   let mut bytes=Vec::new();
   for value in values{budget.literal(1)?;bytes.push(u8::try_from(unsigned(value,budget,depth+1)?).map_err(|_|Error("constant binary byte exceeds 255".into()))?);}
   Value::Bytes(bytes.into())
  }
  (ValueShape::Binary,_) if matches!(call(expr),Some(("binary_new",[])))=>Value::Bytes(Vec::new().into()),
  _=>return fail("expression is not a portable constant of the declared shape"),
 })
}

#[cfg(test)]
mod list_reader_tests {
    use super::*;

    #[test]
    fn list_reader_validates_wire_identity_and_borrows_the_tail() {
        let carrier = ValueShape::Struct {
            name: "HeapCarrier".into(),
            fields: vec![(crate::monomorphize::heap::FIELD.into(), ValueShape::Binary)],
        };
        let shape = ValueShape::Enum {
            name: "List".into(),
            variants: vec![
                ("Empty".into(), None),
                ("Cons".into(), Some(ValueShape::Struct {
                    name: "Link".into(),
                    fields: vec![("head".into(), ValueShape::I64), ("tail".into(), carrier)],
                })),
            ],
        };
        let empty = encode(&shape, &Value::Variant { tag: 0, payload: None }).unwrap();
        let link = Value::Variant {
            tag: 1,
            payload: Some(Box::new(Value::Record(vec![
                Value::I64(42), Value::Record(vec![Value::Bytes(empty.clone().into())]),
            ]))),
        };
        let encoded = encode(&shape, &link).unwrap();
        let reader = ListReader::new(&shape).unwrap();
        let (head, tail) = reader.read(&encoded).unwrap().unwrap();
        assert_eq!(head, Value::I64(42));
        assert_eq!(tail, empty);
        assert_eq!(tail.as_ptr(), encoded[encoded.len() - empty.len()..].as_ptr());
        assert_eq!(reader.read(tail).unwrap(), None);
        assert!(reader.read(&encoded[..encoded.len() - 1]).is_err());
        let wrong = encode(&ValueShape::I64, &Value::I64(42)).unwrap();
        assert!(reader.read(&wrong).is_err());
    }
}

#[cfg(test)]
#[test]
fn reserved_vector_requires_canonical_publication() {
    let shape = ValueShape::Vector(Box::new(ValueShape::U64));
    let reserved = Value::Vector { elements: vec![Value::U64(1)].into(), capacity: 8 };
    assert!(validate_deferred_value(&shape, &reserved).is_err());
    let canonical = decode(&shape, &encode(&shape, &reserved).unwrap()).unwrap();
    assert!(matches!(&canonical, Value::Vector { capacity: 1, .. }));
    assert!(validate_deferred_value(&shape, &canonical).is_ok());
}

#[cfg(test)]
mod equality_budget_tests {
    use super::*;

    #[test]
    fn logical_equality_bounds_depth_and_visited_nodes() {
        let value = Value::U64(1);
        let mut nodes = max_wire_nodes();
        assert!(equal(&ValueShape::U64, &value, &value, &[], MAX_EQUAL_DEPTH + 1, &mut nodes).is_err());
        let mut nodes = 0;
        assert!(equal(&ValueShape::U64, &value, &value, &[], 0, &mut nodes).is_err());
    }
}

#[cfg(test)]
mod atom_id_tests{
 use super::*;
 #[test]
 fn wire_preserves_names_and_reinterns_into_existing_identity(){
    let value=Value::atom("状态").unwrap();
    let Value::Atom(id)=value else{unreachable!()};
    let shape=ValueShape::Atom;
    // The portable codec's payload must carry the UTF-8 name, never
    // the local registry word. The current writer emits CELVAL02.
    let encoded=encode(&shape,&Value::Atom(id)).unwrap();
    assert!(encoded.windows("状态".len()).any(|w|w=="状态".as_bytes()));
    assert_eq!(decode(&shape,&encoded).unwrap(),Value::Atom(id));
 }
}

#[cfg(test)]
mod wide_portable_descriptor_tests {
 use super::*;
 #[test]
 fn descriptor_and_value_cross_former_4096_node_limit(){
  let fields=(0..4096).map(|i|(format!("f{i}"),ValueShape::U64)).collect::<Vec<_>>();
  let shape=ValueShape::Struct{name:"Wide".into(),fields};
  let value=Value::Record(vec![Value::U64(42);4096]);
  let desc=descriptor(&shape).unwrap();
  assert!(desc.len()<=MAX_DESCRIPTOR_BYTES);
  assert_eq!(decode(&shape,&encode(&shape,&value).unwrap()).unwrap(),value);
 }
 #[test]
 fn malformed_payload_does_not_leak_new_atoms_and_rejects_forged_collection_len(){
  let pair=ValueShape::Struct{name:"AtomPair".into(),fields:vec![("a".into(),ValueShape::Atom),("b".into(),ValueShape::Bool)]};
  let desc=descriptor(&pair).unwrap();
  let digest=descriptor_digest(desc.as_bytes());
  let unique="never_intern_this_malformed_wire_atom_20261202";
  assert!(AtomId::existing(unique).is_none());
  // Build a CELVAL02 frame: 2 fields, field0 = Atom(unique), field1 = invalid bool byte (9).
  let mut payload=Vec::new();
  payload.extend_from_slice(&2u32.to_le_bytes());
  payload.extend_from_slice(&(unique.len() as u32).to_le_bytes());
  payload.extend_from_slice(unique.as_bytes());
  payload.push(9u8);
  let mut frame=Vec::new();
  frame.extend_from_slice(MAGIC2);
  frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
  frame.extend_from_slice(&digest);
  frame.extend_from_slice(&payload);
  assert!(decode(&pair,&frame).is_err());
  assert!(AtomId::existing(unique).is_none(),"malformed payload must not intern new atoms");
  // Fix bool byte to 1: decode_existing_atoms still rejects unknown atom, decode succeeds.
  *frame.last_mut().unwrap()=1u8;
  assert!(decode_existing_atoms(&pair,&frame).is_err());
  assert!(AtomId::existing(unique).is_none());
  let decoded=decode(&pair,&frame).unwrap();
  assert!(matches!(decoded,Value::Record(ref v) if v.len()==2));
  assert!(AtomId::existing(unique).is_some());
  assert_eq!(decode_existing_atoms(&pair,&frame).unwrap(),decoded);

  // Forged huge Vec count on a 4-byte payload must fail before reservation.
  let vec_shape=ValueShape::Vector(Box::new(ValueShape::U64));
  let vec_digest=descriptor_digest(descriptor(&vec_shape).unwrap().as_bytes());
  let mut forged=Vec::new();
  forged.extend_from_slice(MAGIC2);
  forged.extend_from_slice(&4u32.to_le_bytes());
  forged.extend_from_slice(&vec_digest);
  forged.extend_from_slice(&1_000_000u32.to_le_bytes());
  assert!(decode(&vec_shape,&forged).is_err());
 }

 #[test]
 fn value_wire_fast_path_matches_generic_encoder_byte_for_byte() {
  fn encode_generic(shape: &ValueShape, value: &Value) -> Vec<u8> {
   let desc = descriptor(shape).unwrap();
   let digest = descriptor_digest(desc.as_bytes());
   let mut out = Output::new(max_wire_bytes());
   out.put(MAGIC2).unwrap();
   out.number(0).unwrap();
   out.put(&digest).unwrap();
   let payload = out.bytes.len();
   write_value(shape, value, &mut out, &mut Budget::new(max_wire_nodes()), 0).unwrap();
   let length = u32::try_from(out.bytes.len() - payload).unwrap();
   out.bytes[8..12].copy_from_slice(&length.to_le_bytes());
   out.bytes
  }
  let cases: Vec<(ValueShape, Vec<Value>)> = vec![
   (ValueShape::Binary, vec![Value::Bytes(vec![].into()), Value::Bytes(vec![1, 2, 3, 255].into())]),
   (ValueShape::HeapText, vec![Value::Text(String::new()), Value::Text("hello-cel-wire".into())]),
   (ValueShape::Text, vec![Value::Text(String::new()), Value::Text("inline-240".into())]),
   (
    ValueShape::Result(Box::new(ValueShape::U64), Box::new(ValueShape::HeapText)),
    vec![Value::Ok(Box::new(Value::U64(0))), Value::Ok(Box::new(Value::U64(u64::MAX))), Value::Err(Box::new(Value::Text("boom".into())))],
   ),
   (
    ValueShape::Result(Box::new(ValueShape::I64), Box::new(ValueShape::HeapText)),
    vec![Value::Ok(Box::new(Value::I64(-42))), Value::Err(Box::new(Value::Text("err-i64".into())))],
   ),
   (
    ValueShape::Result(Box::new(ValueShape::Bool), Box::new(ValueShape::HeapText)),
    vec![Value::Ok(Box::new(Value::Bool(true))), Value::Ok(Box::new(Value::Bool(false))), Value::Err(Box::new(Value::Text("err-bool".into())))],
   ),
   (
    ValueShape::Result(Box::new(ValueShape::U64), Box::new(ValueShape::Text)),
    vec![Value::Ok(Box::new(Value::U64(12345))), Value::Err(Box::new(Value::Text("short".into())))],
   ),
   (
    ValueShape::Result(Box::new(ValueShape::I64), Box::new(ValueShape::Text)),
    vec![Value::Ok(Box::new(Value::I64(i64::MIN))), Value::Err(Box::new(Value::Text("short-i64".into())))],
   ),
   (
    ValueShape::Option(Box::new(ValueShape::U64)),
    vec![Value::None, Value::Some(Box::new(Value::U64(999)))],
   ),
   (
    ValueShape::Option(Box::new(ValueShape::I64)),
    vec![Value::None, Value::Some(Box::new(Value::I64(-999)))],
   ),
   (
    ValueShape::Option(Box::new(ValueShape::Bool)),
    vec![Value::None, Value::Some(Box::new(Value::Bool(true))), Value::Some(Box::new(Value::Bool(false)))],
   ),
   (
    ValueShape::Option(Box::new(ValueShape::Binary)),
    vec![Value::None, Value::Some(Box::new(Value::Bytes(vec![9, 8, 7].into())))],
   ),
   (
    ValueShape::Option(Box::new(ValueShape::HeapText)),
    vec![Value::None, Value::Some(Box::new(Value::Text("opt-str".into())))],
   ),
  ];
  for (shape, values) in cases {
   let fast_d = fast_static_digest(&shape).expect("expected fast_static_digest hit");
   let slow_d = descriptor_digest(descriptor(&shape).unwrap().as_bytes());
   assert_eq!(fast_d, slow_d, "static digest mismatch for {shape:?}");
   for val in values {
    let fast_bytes = encode(&shape, &val).unwrap();
    let generic_bytes = encode_generic(&shape, &val);
    assert_eq!(fast_bytes, generic_bytes, "fast wire bytes differ for {shape:?} / {val:?}");
    assert_eq!(decode(&shape, &fast_bytes).unwrap(), val, "roundtrip mismatch for {shape:?}");
   }
  }
 }
}

#[cfg(test)]
mod bulk_blit_tests {
    use super::*;
    use celc_parser::narrow::NarrowInt;

    #[test]
    fn one_megabyte_vec_u8_roundtrips_without_blowing_node_budget() {
        let shape = ValueShape::Vector(Box::new(ValueShape::Narrow(NarrowInt::U8)));
        let n = (MAX_NODES + 8_192).min(max_container_items());
        assert!(n * 2 > MAX_NODES, "BulkBlit payload must exceed old 2*N node budget");
        let elems: Vec<Value> = (0..n).map(|i| Value::U64((i & 0xFF) as u64)).collect();
        let val = Value::Vector {
            elements: elems.into(),
            capacity: n,
        };
        assert!(validate_deferred_value(&shape, &val).is_ok());
        let encoded = encode(&shape, &val).expect("BulkBlit 1 MiB Vec<u8> encode");
        assert_eq!(encoded.len(), 28 + 4 + n);
        let decoded = decode(&shape, &encoded).expect("BulkBlit 1 MiB Vec<u8> decode");
        assert_eq!(decoded, val);
    }
}
