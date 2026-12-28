//! Typed, bounded SSA CFG for dynamically constructed recursive sums.
//!
//! This is a separate opt-in native profile, preserving the old shallow
//! tagged ABI. Every register carries an exact ValueShape. Extraction
//! is always checked at the native instruction before reading payloads.
//! The synchronous source profile supports typed locals, scalar
//! arithmetic, loops, match and private Actor state captures at every
//! return. Captured fields form a private multi-value native ABI;
//! async continuations, ownership and cross-CodeImage ABI are separate.
use std::collections::{HashMap,HashSet};
use celc_parser::{Program,Item,Expr,Statement,Pattern,MatchArm,TypeDecl,ComprehensionOutput,Qualifier};
use crate::sum_layout::{ValueShape,Value,SumVariant,narrow_literal};
use celc_parser::narrow::integer_literal;
use celc_parser::bitwise::Bitwise;
pub mod session;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Error(pub String);
pub type Result<T>=std::result::Result<T,Error>;
/// Classify whether a MIR call operation must be dispatched by the VM host
/// rather than inlined as a pure codec or print builtin.
pub fn is_host_call(op:&Op)->bool{
 matches!(op,Op::Call{name,..}|Op::CallUnit{name,..} if !crate::codecs::is_builtin(name)&&!matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"))
}
fn fail<T>(msg:impl Into<String>)->Result<T>{Err(Error(msg.into()))}
fn is_fixed_int_shape(shape:&ValueShape)->bool{
 matches!(shape,ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_))
}
fn fixed_int_shape(name:&str)->Result<ValueShape>{
 use celc_parser::wide::WideInt;
 match name{
  "i64"=>Ok(ValueShape::I64),
  "u64"=>Ok(ValueShape::U64),
  "i128"=>Ok(ValueShape::Wide(WideInt::I128)),
  "u128"=>Ok(ValueShape::Wide(WideInt::U128)),
  other=>celc_parser::narrow::NarrowInt::from_name(other)
   .map(ValueShape::Narrow)
   .ok_or_else(||Error(format!("unsupported checked cast target '{other}'"))),
 }
}
fn fixed_int_bounds(shape:&ValueShape)->Option<(i128,u128)>{
 use celc_parser::wide::WideInt;
 match shape{
  ValueShape::I64=>Some((i128::from(i64::MIN),i64::MAX as u128)),
  ValueShape::U64=>Some((0,u128::from(u64::MAX))),
  ValueShape::Wide(WideInt::I128)=>Some((i128::MIN,i128::MAX as u128)),
  ValueShape::Wide(WideInt::U128)=>Some((0,u128::MAX)),
  ValueShape::Narrow(kind) if kind.signed()=>{
   let limit=1i128<<(kind.bits()-1);
   Some((-limit,(limit-1) as u128))
  }
  ValueShape::Narrow(kind)=>Some((0,(1u128<<kind.bits())-1)),
  _=>None,
 }
}
fn fixed_int_const_lo(shape:&ValueShape,value:i128)->Result<Value>{
 use celc_parser::wide::{WideInt,WideValue};
 match shape{
  ValueShape::I64=>i64::try_from(value).map(Value::I64).map_err(|_|Error("i64 cast bound overflow".into())),
  ValueShape::U64=>u64::try_from(value).map(Value::U64).map_err(|_|Error("u64 cast bound overflow".into())),
  ValueShape::Wide(WideInt::I128)=>Ok(Value::Wide(WideValue::I128(value))),
  ValueShape::Wide(WideInt::U128)=>u128::try_from(value).map(|v|Value::Wide(WideValue::U128(v))).map_err(|_|Error("u128 cast bound overflow".into())),
  ValueShape::Narrow(kind)=>narrow_literal(*kind,value).ok_or_else(||Error("narrow cast bound overflow".into())),
  _=>fail("expected fixed-width integer shape"),
 }
}
fn fixed_int_const_hi(shape:&ValueShape,value:u128)->Result<Value>{
 use celc_parser::wide::{WideInt,WideValue};
 match shape{
  ValueShape::I64=>i64::try_from(value).map(Value::I64).map_err(|_|Error("i64 cast bound overflow".into())),
  ValueShape::U64=>u64::try_from(value).map(Value::U64).map_err(|_|Error("u64 cast bound overflow".into())),
  ValueShape::Wide(WideInt::I128)=>i128::try_from(value).map(|v|Value::Wide(WideValue::I128(v))).map_err(|_|Error("i128 cast bound overflow".into())),
  ValueShape::Wide(WideInt::U128)=>Ok(Value::Wide(WideValue::U128(value))),
  ValueShape::Narrow(kind)=>i128::try_from(value).ok().and_then(|v|narrow_literal(*kind,v)).ok_or_else(||Error("narrow cast bound overflow".into())),
  _=>fail("expected fixed-width integer shape"),
 }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Reg(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct Block(pub usize);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Binary{
 Add,Subtract,Multiply,Divide,Remainder,
 Bits(Bitwise),
 Less,LessEqual,Greater,GreaterEqual,NotEqual,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Unary{Neg,Not,BitNot,IntCast,ToU64Bits}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum TextQuery{Contains,StartsWith,EndsWith,Find}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Op{
 Const{dest:Reg,value:Value},
 Array{dest:Reg,elements:Vec<Reg>},
 Index{dest:Reg,source:Reg,index:Reg},
 WithIndex{dest:Reg,source:Reg,index:Reg,value:Reg},
 Slice{dest:Reg,source:Reg,start:Reg,end:Reg},
 Len{dest:Reg,source:Reg},
 TextConcat{dest:Reg,left:Reg,right:Reg},
 TextClone{dest:Reg,source:Reg},
 TextSplice{dest:Reg,source:Reg,start:Reg,end:Reg,replacement:Reg},
 TextTruncate{dest:Reg,source:Reg,length:Reg},
 TextQuery{dest:Reg,source:Reg,needle:Reg,query:TextQuery},
 Clone{dest:Reg,source:Reg},
 MapNew{dest:Reg},MapPut{dest:Reg,source:Reg,key:Reg,value:Reg},
 MapGet{dest:Reg,source:Reg,key:Reg},
 MapRemove{dest:Reg,updated:Reg,source:Reg,key:Reg},
 BinaryNew{dest:Reg},BinaryPush{dest:Reg,source:Reg,value:Reg},
 BinaryConcat{dest:Reg,left:Reg,right:Reg},
 VecNew{dest:Reg,capacity:Reg},
 VecFrom{dest:Reg,source:Reg},
 VecPush{dest:Reg,source:Reg,value:Reg},
 VecInsert{dest:Reg,source:Reg,index:Reg,value:Reg},
 VecReserve{dest:Reg,source:Reg,additional:Reg},
 VecClear{dest:Reg,source:Reg},
 VecClone{dest:Reg,source:Reg},
 VecExtend{dest:Reg,source:Reg,other:Reg},
 VecTruncate{dest:Reg,source:Reg,length:Reg},
 VecReverse{dest:Reg,source:Reg},
 VecSwap{dest:Reg,source:Reg,left:Reg,right:Reg},
 VecPop{dest:Reg,updated:Reg,source:Reg},
 VecRemove{dest:Reg,updated:Reg,source:Reg,index:Reg},
 Capacity{dest:Reg,source:Reg},
 Record{dest:Reg,fields:Vec<Reg>},
 Field{dest:Reg,source:Reg,index:usize},
 WithField{dest:Reg,source:Reg,index:usize,value:Reg},
 Make{dest:Reg,variant:SumVariant,payload:Option<Reg>},
 Test{dest:Reg,source:Reg,variant:SumVariant},
 Extract{dest:Reg,source:Reg,variant:SumVariant},
 Equal{dest:Reg,left:Reg,right:Reg},
 Binary{dest:Reg,op:Binary,left:Reg,right:Reg},
 Unary{dest:Reg,op:Unary,value:Reg},
 Call{dest:Reg,name:String,args:Vec<Reg>},
 CallUnit{name:String,args:Vec<Reg>},
 Phi{dest:Reg,sources:Vec<(Block,Reg)>},
}
/// Every SSA result, including updated collection bindings of pop/remove.
pub fn defined_registers(op:&Op)->Vec<Reg>{
 defined_register_iter(op).collect()
}
pub fn defined_register_iter(op:&Op)->impl Iterator<Item=Reg>{
 let registers=match op{
  Op::VecPop{dest,updated,..}|Op::VecRemove{dest,updated,..}|Op::MapRemove{dest,updated,..}=>[Some(*dest),Some(*updated)],
  Op::Const{dest,..}|Op::Array{dest,..}|Op::Index{dest,..}|
  Op::WithIndex{dest,..}|Op::Slice{dest,..}|Op::Len{dest,..}|
  Op::TextConcat{dest,..}|Op::TextClone{dest,..}|Op::TextSplice{dest,..}|
  Op::TextTruncate{dest,..}|Op::TextQuery{dest,..}|Op::Clone{dest,..}|Op::VecNew{dest,..}|
  Op::MapNew{dest}|Op::MapPut{dest,..}|Op::MapGet{dest,..}|Op::BinaryNew{dest}|Op::BinaryPush{dest,..}|Op::BinaryConcat{dest,..}|
  Op::VecFrom{dest,..}|Op::VecPush{dest,..}|Op::VecInsert{dest,..}|
  Op::VecReserve{dest,..}|Op::VecClear{dest,..}|Op::VecClone{dest,..}|
  Op::VecExtend{dest,..}|Op::VecTruncate{dest,..}|Op::VecReverse{dest,..}|Op::VecSwap{dest,..}|
  Op::Capacity{dest,..}|Op::Record{dest,..}|Op::Field{dest,..}|
  Op::WithField{dest,..}|Op::Make{dest,..}|Op::Test{dest,..}|
  Op::Extract{dest,..}|Op::Equal{dest,..}|Op::Binary{dest,..}|
  Op::Unary{dest,..}|Op::Call{dest,..}|Op::Phi{dest,..}=>[Some(*dest),None],
  Op::CallUnit{..}=>[None,None],
 };
 registers.into_iter().flatten()
}
/// Allocation-free traversal, including variadic record/call/Phi inputs.
pub fn operand_iter(op:&Op)->impl Iterator<Item=Reg>+'_ {
 let mut index=0usize;
 std::iter::from_fn(move||{
 let reg=match op{
  Op::Const{..}|Op::MapNew{..}|Op::BinaryNew{..}=>None,
  Op::Array{elements,..}|Op::Record{fields:elements,..}=>elements.get(index).copied(),
  Op::Index{source,index:position,..}|Op::VecRemove{source,index:position,..}=>[*source,*position].get(index).copied(),
  Op::WithIndex{source,index:position,value,..}|Op::VecInsert{source,index:position,value,..}=>[*source,*position,*value].get(index).copied(),
  Op::Slice{source,start,end,..}=>[*source,*start,*end].get(index).copied(),
  Op::Len{source,..}|Op::Capacity{source,..}|Op::TextClone{source,..}|Op::Clone{source,..}|
  Op::VecFrom{source,..}|Op::VecClear{source,..}|Op::VecClone{source,..}|Op::VecReverse{source,..}|
  Op::VecPop{source,..}|Op::Field{source,..}|Op::Test{source,..}|Op::Extract{source,..}=>[*source].get(index).copied(),
  Op::TextConcat{left,right,..}|Op::BinaryConcat{left,right,..}|Op::Equal{left,right,..}|
  Op::Binary{left,right,..}=>[*left,*right].get(index).copied(),
  Op::TextSplice{source,start,end,replacement,..}=>[*source,*start,*end,*replacement].get(index).copied(),
  Op::TextTruncate{source,length,..}|Op::VecTruncate{source,length,..}=>[*source,*length].get(index).copied(),
  Op::TextQuery{source,needle,..}=>[*source,*needle].get(index).copied(),
  Op::MapPut{source,key,value,..}=>[*source,*key,*value].get(index).copied(),
  Op::MapGet{source,key,..}|Op::MapRemove{source,key,..}=>[*source,*key].get(index).copied(),
  Op::BinaryPush{source,value,..}|Op::VecPush{source,value,..}|Op::WithField{source,value,..}=>[*source,*value].get(index).copied(),
  Op::VecNew{capacity,..}=>[*capacity].get(index).copied(),
  Op::VecReserve{source,additional,..}=>[*source,*additional].get(index).copied(),
  Op::VecExtend{source,other,..}=>[*source,*other].get(index).copied(),
  Op::VecSwap{source,left,right,..}=>[*source,*left,*right].get(index).copied(),
  Op::Make{payload,..}=>if index==0{*payload}else{None},
  Op::Unary{value,..}=>[*value].get(index).copied(),
  Op::Call{args,..}|Op::CallUnit{args,..}=>args.get(index).copied(),
  Op::Phi{sources,..}=>sources.get(index).map(|(_,reg)|*reg),
 };index+=1;reg
 })
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Exit{
 Return(Reg),ReturnUnit,
 /// Captures the reply and every live Actor state-field register at
 /// the same return point, for one native execution and staged commit.
 ReturnCaptured{reply:Option<Reg>,values:Vec<Reg>},
 Jump(Block),
 Branch{condition:Reg,yes:Block,no:Block},Trap,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct BasicBlock{pub operations:Vec<Op>,pub exit:Option<Exit>,pub fault_target:Option<Block>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Signature{
 pub parameters:Vec<ValueShape>,
 pub result:Option<ValueShape>,
}
pub use celc_parser::SourceLoc;
pub const STACKTRACE: &str = "std::debug::stacktrace";
pub const CODE_APPLY: &str = celc_parser::runtime_primitives::CODE_APPLY;
pub const EXC_CLASS_INTRINSIC: &str = "__cel_exc_class";
pub const EXC_REASON_INTRINSIC: &str = "__cel_exc_reason";
pub const EXC_TRACE_INTRINSIC: &str = "__cel_exc_trace";
pub const EXC_SAVED_TRACE_INTRINSIC: &str = "__cel_exc_saved_trace";
pub const EXC_RAISE_INTRINSIC: &str = "__cel_exc_raise";
pub const EXC_RETHROW_INTRINSIC: &str = "__cel_exc_rethrow";
pub const EXC_RETHROW_SAVED_INTRINSIC: &str = "__cel_exc_rethrow_saved";

#[derive(Clone,Debug)]
pub struct Function{
 pub name:String,
 pub signature:Signature,
 pub parameters:Vec<Reg>,
 pub kinds:Vec<ValueShape>,
 pub blocks:Vec<BasicBlock>,
 /// Private native ABI outputs in stable state-field ID order.
 pub captures:Vec<ValueShape>,
 /// Actor-only profile: status-bearing private LLVM result, optional
 /// state captures, and a per-invocation basic-block execution budget.
 pub recoverable:bool,
 /// Cold source file name for diagnostic stacktraces (never read on hot paths).
 pub file:Option<String>,
 /// Cold per-operation source locations parallel to `blocks[b].operations`.
 pub locations:Vec<Vec<Option<SourceLoc>>>,
 /// Immutable constants pinned for exactly this MIR/code-image lifetime.
 pub const_tables:Vec<(String,std::sync::Arc<crate::const_table::ConstTable>)>,
 /// Per-parameter read-only borrow bitmask aligned with `parameters` (`true` => caller may retain handle).
 pub borrowed_params:Vec<bool>,
}
impl PartialEq for Function{
 fn eq(&self,other:&Self)->bool{
  self.name==other.name&&self.signature==other.signature&&self.parameters==other.parameters
   &&self.kinds==other.kinds&&self.blocks==other.blocks&&self.captures==other.captures
   &&self.recoverable==other.recoverable&&self.borrowed_params==other.borrowed_params
 }
}
impl Eq for Function{}
impl Function{
 pub fn is_param_borrowed(&self,idx:usize)->bool{
  self.borrowed_params.get(idx).copied().unwrap_or(false)
 }
 pub fn const_table(&self,name:&str)->Option<&std::sync::Arc<crate::const_table::ConstTable>>{
  self.const_tables.iter().find(|(symbol,_)|symbol==name).map(|(_,table)|table)
 }
 pub fn location(&self,block:usize,op:usize)->Option<SourceLoc>{
  self.locations.get(block).and_then(|ops|ops.get(op).copied().flatten())
 }
}
/// Small forward-only record or sum transformations which can stay in their
/// caller's registers. The cost bound also limits growth at inline sites.
pub fn small_aggregate_leaf(f: &Function) -> bool {
    !f.recoverable && f.signature.result.is_some() && f.blocks.len() <= 20
        && f.kinds.iter().all(ValueShape::is_copy_value)
        && f.signature.parameters.iter().chain(&f.signature.result).any(|s|
            matches!(s, ValueShape::Struct { .. } | ValueShape::Result(..) |
                ValueShape::Option(_) | ValueShape::Enum { .. }))
        && f.blocks.iter().map(|b| b.operations.len()).sum::<usize>() <= 64
        && f.blocks.iter().enumerate().all(|(i, b)| {
            let forward = match b.exit {
                Some(Exit::Jump(t)) => t.0 > i,
                Some(Exit::Branch { yes, no, .. }) => yes.0 > i && no.0 > i,
                Some(Exit::Return(_) | Exit::Trap) => true,
                _ => false,
            };
            b.fault_target.is_none() && forward && b.operations.iter().all(|op| matches!(op, Op::Const { .. } |
                Op::Field { .. } | Op::Extract { .. } | Op::Test { .. } | Op::Make { .. } |
                Op::Record { .. } | Op::Binary { .. } | Op::Unary { .. } | Op::Equal { .. }))
        })
}

/// Recognize a side-effect-free entry guard that returns its sole unsigned
/// argument unchanged. Backends may inline that arm at recursive call sites.
pub fn unsigned_identity_base(f:&Function)->Option<(Block,u64)> {
 let [arg]=f.parameters.as_slice() else{return None;};
 if f.signature.result!=Some(ValueShape::U64)||f.kinds.get(arg.0)!=Some(&ValueShape::U64){return None;}
 let entry=f.blocks.first()?;
 if entry.fault_target.is_some(){return None;}
 let [Op::Const{dest:limit,value:Value::U64(n)},Op::Binary{dest,op:Binary::Less,left,right}]
   =entry.operations.as_slice() else{return None;};
 let Some(Exit::Branch{condition,yes,no})=entry.exit else{return None;};
 let done=f.blocks.get(yes.0)?;
 (yes!=no && condition==*dest && left==arg && right==limit && done.operations.is_empty()
  && done.exit==Some(Exit::Return(*arg))).then_some((yes,*n))
}
fn shape(ty:&celc_parser::Type,defs:&[TypeDecl])->Result<ValueShape>{
 ValueShape::parse_with_defs(ty,defs).map_err(|e|Error(e.0))
}
fn variant(shape:&ValueShape,name:&str)->Result<SumVariant>{
 if matches!(shape,ValueShape::Enum{..}){
  return shape.named_variant(name).map_err(|e|Error(e.0));
 }
 match name{
  "Some"=>Ok(SumVariant::Some),"None"=>Ok(SumVariant::None),
  "Ok"=>Ok(SumVariant::Ok),"Err"=>Ok(SumVariant::Err),
  _=>fail(format!("unknown nested sum constructor or pattern: {name}")),
 }
}
fn payload_variant(shape:&ValueShape,name:&str)->Result<SumVariant>{
 if let ValueShape::Enum{name:owner,..}=shape{
  return variant(shape,&format!("{owner}::{name}"));
 }
 variant(shape,name)
}
fn slot(shape:&ValueShape,which:SumVariant)
 ->Result<Option<ValueShape>>{
 shape.variant_slot(which).map(|s|s.payload.cloned())
  .map_err(|e|Error(e.0))
}
fn vector_element(shape:&ValueShape)->Result<&ValueShape>{
 let ValueShape::Vector(element)=shape else{return fail("operation requires Vec<T>");};
 let layout=element.layout().map_err(|error|Error(error.0))?;
 if layout.size==0{
  return fail("Vec elements must be nonzero values");
 }
 shape.layout().map_err(|error|Error(error.0))?;
 Ok(element)
}
/// Compiler-owned numeric output signatures, shared by MIR verification
/// and native emission. These names cannot be redefined by user functions.
pub fn exc_intrinsic_signature(name:&str)->Option<Signature>{
 match name{
  EXC_CLASS_INTRINSIC|EXC_REASON_INTRINSIC=>Some(Signature{parameters:Vec::new(),result:Some(ValueShape::Atom)}),
  EXC_TRACE_INTRINSIC|EXC_SAVED_TRACE_INTRINSIC=>Some(Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)}),
  EXC_RAISE_INTRINSIC=>Some(Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom],result:None}),
  EXC_RETHROW_INTRINSIC=>Some(Signature{parameters:Vec::new(),result:None}),
  EXC_RETHROW_SAVED_INTRINSIC=>Some(Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom,ValueShape::HeapText],result:None}),
  _=>None,
 }
}
fn build_intrinsic_signatures()->Result<HashMap<String,Signature>>{
 let mut signatures:HashMap<_,_>=[("print_i64",ValueShape::I64),("print_u64",ValueShape::U64),
  ("print_bool",ValueShape::Bool),("print",ValueShape::HeapText)].into_iter().map(|(name,kind)|
   (name.to_owned(),Signature{parameters:vec![kind],result:None})
  ).collect();
 signatures.insert(STACKTRACE.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
 signatures.insert(EXC_CLASS_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::Atom)});
 signatures.insert(EXC_REASON_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::Atom)});
 signatures.insert(EXC_TRACE_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
 signatures.insert(EXC_SAVED_TRACE_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
 signatures.insert(EXC_RAISE_INTRINSIC.to_owned(),Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom],result:None});
 signatures.insert(EXC_RETHROW_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:None});
 signatures.insert(EXC_RETHROW_SAVED_INTRINSIC.to_owned(),Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom,ValueShape::HeapText],result:None});
 signatures.extend(try_value_intrinsic_signatures()?);
 Ok(signatures)
}
pub fn cached_intrinsic_signatures()->&'static HashMap<String,Signature>{
 static CACHE:std::sync::OnceLock<HashMap<String,Signature>>=std::sync::OnceLock::new();
 CACHE.get_or_init(||{
  build_intrinsic_signatures().unwrap_or_else(|_|{
   let mut signatures:HashMap<_,_>=[("print_i64",ValueShape::I64),("print_u64",ValueShape::U64),
    ("print_bool",ValueShape::Bool),("print",ValueShape::HeapText)].into_iter().map(|(name,kind)|
     (name.to_owned(),Signature{parameters:vec![kind],result:None})
    ).collect();
   signatures.insert(STACKTRACE.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
   signatures.insert(EXC_CLASS_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::Atom)});
   signatures.insert(EXC_REASON_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::Atom)});
   signatures.insert(EXC_TRACE_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
   signatures.insert(EXC_SAVED_TRACE_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:Some(ValueShape::HeapText)});
   signatures.insert(EXC_RAISE_INTRINSIC.to_owned(),Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom],result:None});
   signatures.insert(EXC_RETHROW_INTRINSIC.to_owned(),Signature{parameters:Vec::new(),result:None});
   signatures.insert(EXC_RETHROW_SAVED_INTRINSIC.to_owned(),Signature{parameters:vec![ValueShape::Atom,ValueShape::Atom,ValueShape::HeapText],result:None});
   signatures.extend(cached_value_intrinsic_signatures().clone());
   signatures
  })
 })
}
pub fn cached_value_intrinsic_signatures()->&'static HashMap<String,Signature>{
 static CACHE:std::sync::OnceLock<HashMap<String,Signature>>=std::sync::OnceLock::new();
 CACHE.get_or_init(||{
  celc_parser::value_builtins::NAMES.iter().filter_map(|&name|value_intrinsic_signature(name).map(|sig|(name.into(),sig))).collect()
 })
}
pub fn try_intrinsic_signatures()->Result<HashMap<String,Signature>>{
 Ok(cached_intrinsic_signatures().clone())
}
pub fn intrinsic_signatures()->HashMap<String,Signature>{
 cached_intrinsic_signatures().clone()
}
pub fn try_value_intrinsic_signature(name:&str)->Result<Option<Signature>>{
 if crate::heap_codec::is_builtin(name){return Ok(crate::heap_codec::signature(name));}
 if let Some(sig)=crate::const_table::signature(name){return Ok(Some(sig));}
 let Some((args,result))=celc_parser::value_builtins::signature(name) else { return Ok(None); };
 let parameters=args.iter().map(ValueShape::parse).collect::<std::result::Result<_,_>>().map_err(|e|Error(e.0))?;
 let res=ValueShape::parse(&result).map_err(|e|Error(e.0))?;
 Ok(Some(Signature{parameters,result:Some(res)}))
}
pub fn value_intrinsic_signature(name:&str)->Option<Signature>{
 try_value_intrinsic_signature(name).ok().flatten()
}
pub fn try_value_intrinsic_signatures()->Result<HashMap<String,Signature>>{
 let mut map=HashMap::with_capacity(celc_parser::value_builtins::NAMES.len());
 for &name in celc_parser::value_builtins::NAMES{
  if let Some(sig)=try_value_intrinsic_signature(name)?{
   map.insert(name.into(),sig);
  }
 }
 Ok(map)
}
pub fn value_intrinsic_signatures()->HashMap<String,Signature>{
 cached_value_intrinsic_signatures().clone()
}
/// One bounded concrete-type cache for the entire lowering unit. Type
/// keys are structural and scoped to this program's nominal definitions.
type ShapeCache=std::cell::RefCell<HashMap<celc_parser::Type,std::sync::Arc<ValueShape>>>;
fn cached_shape(cache:&ShapeCache,ty:&celc_parser::Type,defs:&[TypeDecl])->Result<ValueShape>{
 if let Some(found)=cache.borrow().get(ty){return Ok(found.as_ref().clone());}
 let resolved=shape(ty,defs)?;
 let mut cache=cache.borrow_mut();
 if cache.len()<16384{cache.insert(ty.clone(),std::sync::Arc::new(resolved.clone()));}
 Ok(resolved)
}
fn signature_table(program:&Program,cache:&ShapeCache)->Result<HashMap<String,Signature>>{
 if !program.imports.is_empty(){return fail("nested native program has unresolved imports");}
 // Standalone MIR/LLVM callers receive the same bounded type-definition
 // checks even when a malformed declaration happens to be unused.
 for definition in &program.types{
  let name=match definition{
   TypeDecl::Struct(declaration)=>&declaration.name,
   TypeDecl::Enum(declaration)=>&declaration.name,
  };
  cached_shape(cache,&celc_parser::Type{name:name.clone(),arguments:Vec::new()},&program.types)?;
 }
 let mut table=try_intrinsic_signatures()?;
 for item in &program.items{
  let Item::Function(f)=item else{
   return fail("nested native profile does not support Actor declarations");
  };
  if f.is_async||!f.type_params.is_empty(){
   return fail("nested native profile requires concrete synchronous functions");
  }
  if matches!(f.name.as_str(),"Some"|"None"|"Ok"|"Err"|"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC|"len"|"clone"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
    "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|
    "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
    "vec_new"|"vec_with_capacity"|"vec_from"|"vec_clone"|"vec_capacity"|"vec_push"|"vec_insert"|
    "vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|"vec_extend"|"vec_truncate"|
    "vec_reverse"|"vec_swap"|"vec_is_empty"|"map_new"|"map_put"|"map_get"|"map_at"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
    "binary_new"|"binary_push"|"binary_concat"|"binary_slice"|"binary_extend"|"binary_clear"){
   return fail("nested native constructors and output names are reserved");
  }
  let parameters=f.params.iter().map(|p|cached_shape(cache,&p.ty,&program.types))
   .collect::<Result<Vec<_>>>()?;
  let result=f.output.as_ref().map(|ty|cached_shape(cache,ty,&program.types)).transpose()?;
  if table.insert(f.name.clone(),Signature{parameters,result}).is_some(){
   return fail(format!("duplicate nested native function {}",f.name));
  }
 }
 Ok(table)
}
struct LoopFrame{
 // While continues target its header. A for latch is allocated lazily
 // only when an actual continue/fallthrough edge needs it.
 continue_target:Option<Block>,after:Block,
 header_phis:Vec<(String,Reg)>,
 continue_edges:Vec<(Block,HashMap<String,Reg>)>,
 break_edges:Vec<(Block,HashMap<String,Reg>)>,
}
struct FaultFrame{
 target_block:Option<Block>,
 outer_vars:Vec<String>,
 block_fault_edges:Vec<(Block,HashMap<String,Reg>)>,
}
#[derive(Clone)]
struct ActiveTryCleanup{
 after_body:Vec<Statement>,
 outer_fault_target:Option<usize>,
 loop_depth_at_entry:usize,
}
fn infer_non_faulting_functions(program:&Program)->HashSet<String>{
 fn expr_ok(e:&Expr,safe:&HashSet<String>)->bool{
  match e{
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)|
   Expr::Boolean(_)|Expr::Char(_)|Expr::String(_)|Expr::Atom(_)|Expr::Variable(_)=>true,
   Expr::Group(inner)|Expr::Typed{expression:inner,..}|Expr::Field{base:inner,..}=>expr_ok(inner,safe),
   Expr::Unary{operator,operand}=>matches!(operator.as_str(),"!"|"not"|"bnot")&&expr_ok(operand,safe),
   Expr::Binary{operator,left,right}=>
    matches!(operator.as_str(),"=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="|"&&"|"||"|"andalso"|"orelse"|"="|"band"|"bor"|"bxor")
    &&expr_ok(left,safe)&&expr_ok(right,safe),
   Expr::Record{fields,..}=>fields.iter().all(|(_,v)|expr_ok(v,safe)),
   Expr::Array(vs)|Expr::BinaryLiteral(vs)=>vs.iter().all(|v|expr_ok(v,safe)),
   Expr::MapLiteral(kvs)=>kvs.iter().all(|(k,v)|expr_ok(k,safe)&&expr_ok(v,safe)),
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=callee.as_ref() else{return false;};
    arguments.iter().all(|a|expr_ok(a,safe))&&(
     matches!(name.as_str(),
      "print"|"print_i64"|"print_u64"|"print_bool"|"Some"|"None"|"Ok"|"Err"|
      "len"|"clone"|"str_len"|"str_eq"|"str_concat"|"str_clone"|"str_is_empty"|
      "vec_new"|"vec_from"|"vec_clone"|"vec_capacity"|"vec_push"|"vec_clear"|"vec_pop"|"vec_is_empty"|
      "map_new"|"map_put"|"map_get"|"map_has"|"map_remove"|"map_clear"|"map_is_empty"|
      "binary_new"|"binary_push"|"binary_concat"|"binary_clear"
     )||safe.contains(name.as_str())
    )
   }
   _=>false,
  }
 }
 fn block_ok(stmts:&[Statement],safe:&HashSet<String>)->bool{
  stmts.iter().all(|st|match st{
   Statement::Let{value,..}|Statement::Expr(value)=>expr_ok(value,safe),
   Statement::Return(v)=>v.as_ref().is_none_or(|e|expr_ok(e,safe)),
   Statement::Block(b)=>block_ok(b,safe),
   Statement::If{condition,then_body,else_body}=>
    expr_ok(condition,safe)&&block_ok(then_body,safe)&&block_ok(else_body,safe),
   Statement::Break|Statement::Continue=>true,
   _=>false,
  })
 }
 let mut safe=HashSet::new();
 loop{
  let mut changed=false;
  for item in &program.items{
   let Item::Function(f)=item else{continue;};
   if !f.is_async&&f.type_params.is_empty()&&!safe.contains(&f.name)&&block_ok(&f.body,&safe){
    safe.insert(f.name.clone());
    changed=true;
   }
  }
  if !changed{break;}
 }
 safe
}

pub fn op_may_catchably_fault(op:&Op)->bool{
 match op{
  Op::Const{..}|Op::Phi{..}|Op::Test{..}|Op::Make{..}|Op::Record{..}|Op::Array{..}
  |Op::Field{..}|Op::WithField{..}|Op::Len{..}|Op::Capacity{..}|Op::Equal{..}
  |Op::Clone{..}|Op::VecClone{..}|Op::TextClone{..}|Op::VecNew{..}|Op::VecFrom{..}
  |Op::VecPush{..}|Op::VecPop{..}|Op::VecClear{..}|Op::VecReserve{..}|Op::VecExtend{..}
  |Op::VecTruncate{..}|Op::VecReverse{..}|Op::MapNew{..}|Op::MapPut{..}|Op::MapGet{..}
  |Op::MapRemove{..}|Op::BinaryNew{..}|Op::BinaryConcat{..}
  |Op::TextConcat{..}|Op::TextTruncate{..}|Op::TextQuery{..}=>false,
  Op::BinaryPush{..}=>true,
  Op::Unary{op:Unary::Neg|Unary::IntCast,..}=>true,
  Op::Unary{..}=>false,
  Op::Binary{op:Binary::Add|Binary::Subtract|Binary::Multiply|Binary::Divide|Binary::Remainder|Binary::Bits(_),..}=>true,
  Op::Binary{..}=>false,
  Op::Index{..}|Op::WithIndex{..}|Op::Slice{..}|Op::Extract{..}
  |Op::VecInsert{..}|Op::VecRemove{..}|Op::VecSwap{..}|Op::TextSplice{..}=>true,
  Op::Call{name,..}|Op::CallUnit{name,..}=>!matches!(
   name.as_str(),
   EXC_CLASS_INTRINSIC
    |EXC_REASON_INTRINSIC
    |EXC_TRACE_INTRINSIC
    |EXC_SAVED_TRACE_INTRINSIC
    |"print"
    |"print_i64"
    |"print_u64"
    |"print_bool"
  ),
 }
}
fn op_can_fault(op:&Op,non_faulting:&HashSet<String>)->bool{
 match op{
  Op::Const{..}|Op::Phi{..}|Op::Test{..}|Op::Make{..}|Op::Record{..}|Op::Array{..}
  |Op::Field{..}|Op::WithField{..}|Op::Len{..}|Op::Capacity{..}|Op::Equal{..}
  |Op::Clone{..}|Op::VecClone{..}|Op::TextClone{..}|Op::VecNew{..}|Op::VecFrom{..}
  |Op::VecPush{..}|Op::VecPop{..}|Op::VecClear{..}|Op::VecReserve{..}|Op::VecExtend{..}
  |Op::VecTruncate{..}|Op::VecReverse{..}|Op::MapNew{..}|Op::MapPut{..}|Op::MapGet{..}
  |Op::MapRemove{..}|Op::BinaryNew{..}|Op::BinaryPush{..}|Op::BinaryConcat{..}
  |Op::TextConcat{..}|Op::TextTruncate{..}|Op::TextQuery{..}=>false,
  Op::Unary{op:Unary::Neg|Unary::IntCast,..}=>true,
  Op::Unary{..}=>false,
  Op::Binary{op:Binary::Add|Binary::Subtract|Binary::Multiply|Binary::Divide|Binary::Remainder|Binary::Bits(_),..}=>true,
  Op::Binary{..}=>false,
  Op::Index{..}|Op::WithIndex{..}|Op::Slice{..}|Op::Extract{..}
  |Op::VecInsert{..}|Op::VecRemove{..}|Op::VecSwap{..}|Op::TextSplice{..}=>true,
  Op::Call{name,..}|Op::CallUnit{name,..}=>!matches!(
   name.as_str(),
   EXC_CLASS_INTRINSIC
    |EXC_REASON_INTRINSIC
    |EXC_TRACE_INTRINSIC
    |EXC_SAVED_TRACE_INTRINSIC
    |"print"
    |"print_i64"
    |"print_u64"
    |"print_bool"
  )&&!non_faulting.contains(name.as_str()),
 }
}
struct Lower<'a>{
 signature:Signature,all:&'a HashMap<String,Signature>,non_faulting:&'a HashSet<String>,
 defs:&'a [TypeDecl],shape_cache:&'a ShapeCache,
 kinds:Vec<ValueShape>,parameters:Vec<Reg>,op_count:usize,
 blocks:Vec<BasicBlock>,block_can_fault:Vec<bool>,current:Block,locals:HashMap<String,Reg>,
 loops:Vec<LoopFrame>,capture_names:Vec<String>,recoverable:bool,actor_vm:bool,
 // Managed session state lives in a side table, never in Function's native
 // captures or in a synthetic source-language aggregate result.
 retained:Option<Retained>,
 tail_headers:HashMap<&'a str,Block>,
 locations:Vec<Vec<Option<SourceLoc>>>,
 const_tables:Vec<(String,std::sync::Arc<crate::const_table::ConstTable>)>,
 call_locs:HashMap<String,std::collections::VecDeque<SourceLoc>>,
 stmt_locs:std::collections::VecDeque<SourceLoc>,
 decl_loc:Option<SourceLoc>,
 current_loc:Option<SourceLoc>,
 fault_frames:Vec<FaultFrame>,
 current_fault_frame:Option<usize>,
 try_cleanups:Vec<ActiveTryCleanup>,
 saw_diverging_expr:bool,
}
struct Retained{names:Vec<String>,returns:Vec<session::ReturnSite>}
enum PlaceStep<'a>{Field(&'a str),Index(&'a Expr)}
enum EvaluatedPlaceStep{
 Field{parent:Reg,index:usize},
 Index{parent:Reg,index:Reg},
}
struct LocalPlace{
 root:String,original:Reg,source:Reg,kind:ValueShape,
 path:Vec<EvaluatedPlaceStep>,
}
impl<'program> Lower<'program>{
 fn reg(&mut self,kind:ValueShape)->Result<Reg>{
  if self.kinds.len()>=MAX_REGS{return fail("nested MIR register budget exceeded");}
  let id=self.kinds.len();self.kinds.push(kind);Ok(Reg(id))
 }
 fn block(&mut self)->Result<Block>{
  if self.blocks.len()>=MAX_BLOCKS{return fail("nested MIR block budget exceeded");}
  let id=self.blocks.len();
  self.blocks.push(BasicBlock{operations:Vec::new(),exit:None,fault_target:None});
  self.block_can_fault.push(false);
  self.locations.push(Vec::new());
  Ok(Block(id))
 }
 fn push_fault_frame(&mut self,outer_vars:Vec<String>)->usize{
  let idx=self.fault_frames.len();
  self.fault_frames.push(FaultFrame{
   target_block:None,
   outer_vars,
   block_fault_edges:Vec::new(),
  });
  idx
 }
 fn is_fault_tracked_var(&self,name:&str)->bool{
  let Some(f_idx)=self.current_fault_frame else{return false;};
  self.fault_frames[f_idx].outer_vars.binary_search_by(|k|k.as_str().cmp(name)).is_ok()
 }
 fn attach_fault_edge_if_needed(&mut self)->Result<()>{
  let Some(f_idx)=self.current_fault_frame else{return Ok(());};
  let b=self.current.0;
  if self.block_can_fault[b]{return Ok(());}
  let target=match self.fault_frames[f_idx].target_block{
   Some(tb)=>tb,
   None=>{
    let tb=self.block()?;
    self.fault_frames[f_idx].target_block=Some(tb);
    tb
   }
  };
  self.block_can_fault[b]=true;
  self.blocks[b].fault_target=Some(target);
  let mut snap=HashMap::with_capacity(self.fault_frames[f_idx].outer_vars.len());
  for name in &self.fault_frames[f_idx].outer_vars{
   if let Some(&reg)=self.locals.get(name){
    snap.insert(name.clone(),reg);
   }
  }
  self.fault_frames[f_idx].block_fault_edges.push((Block(b),snap));
  Ok(())
 }
 fn split_if_faulted(&mut self)->Result<()>{
  if self.current_fault_frame.is_some()
   &&self.block_can_fault[self.current.0]
   &&self.blocks[self.current.0].exit.is_none()
  {
   let next=self.block()?;
   self.exit(Exit::Jump(next))?;
   self.current=next;
  }
  Ok(())
 }
 fn split_if_nonempty(&mut self)->Result<()>{
  if !self.blocks[self.current.0].operations.is_empty()
   &&self.blocks[self.current.0].exit.is_none()
  {
   let next=self.block()?;
   self.exit(Exit::Jump(next))?;
   self.current=next;
  }
  Ok(())
 }
 fn update_local(&mut self,name:String,reg:Reg)->Result<()>{
  if self.locals.get(&name)!=Some(&reg)&&self.is_fault_tracked_var(&name){
   self.split_if_faulted()?;
  }
  self.locals.insert(name,reg);
  Ok(())
 }
 fn charge_op(&mut self)->Result<()>{
  if self.op_count>=MAX_OPS{return fail("nested MIR instruction budget exceeded");}
  self.op_count+=1;Ok(())
 }
 fn op(&mut self,op:Op)->Result<()>{
  if self.blocks[self.current.0].exit.is_some(){
   if self.saw_diverging_expr{return Ok(());}
   return fail("nested native block already terminated");
  }
  if op_can_fault(&op,self.non_faulting){
   self.attach_fault_edge_if_needed()?;
  }
  self.charge_op()?;
  let loc=match &op{
   Op::Call{name,..}|Op::CallUnit{name,..}=>
    self.call_locs.get_mut(name).and_then(|q|q.pop_front()).or(self.current_loc).or(self.decl_loc),
   _=>self.current_loc.or(self.decl_loc),
  };
  let block=self.current.0;
  let len=self.blocks[block].operations.len();
  if self.locations[block].len()<len{self.locations[block].resize(len,None);}
  self.blocks[block].operations.push(op);
  self.locations[block].push(loc);Ok(())
 }
 fn tail_header(&mut self,function:&'program celc_parser::Function,entry:bool)->Result<(Block,HashMap<String,Reg>)>{
  let header=self.block()?;
  self.tail_headers.insert(&function.name,header);
  let mut locals=HashMap::new();
  for (index,(parameter,kind)) in function.params.iter().zip(&self.all[&function.name].parameters).enumerate(){
   let dest=self.reg(kind.clone())?;
   let sources=if entry{vec![(Block(0),self.parameters[index])]}else{Vec::new()};
   self.charge_op()?;
   self.blocks[header.0].operations.push(Op::Phi{dest,sources});
   locals.insert(parameter.name.clone(),dest);
  }
  Ok((header,locals))
 }
 fn tail_jump(&mut self,value:&Expr)->Result<bool>{
  if self.tail_headers.is_empty()||self.current_fault_frame.is_some()||!self.try_cleanups.is_empty(){return Ok(false);}
  let Some((target,arguments))=super::tail_calls::direct_call(value) else{return Ok(false);};
  let Some(&header)=self.tail_headers.get(target) else{return Ok(false);};
  let kinds=&self.all[target].parameters;
  if arguments.len()!=kinds.len(){return fail("tail call argument count mismatch");}
  // Evaluate every argument before updating any parameter. The header's
  // Phi group then transfers all arguments in parallel on this back edge.
  let values=arguments.iter().zip(kinds).map(|(value,kind)|self.expr(value,kind)).collect::<Result<Vec<_>>>()?;
  let from=self.current;
  for (phi,value) in self.blocks[header.0].operations.iter_mut().zip(values){
   let Op::Phi{sources,..}=phi else{return fail("missing tail loop parameter");};
   sources.push((from,value));
  }
  self.exit(Exit::Jump(header))?;
  Ok(true)
 }
 fn return_value(&mut self,mut expr:&Expr,kind:&ValueShape)->Result<()>{
  if !self.tail_headers.is_empty() && self.tail_jump(expr)? {
   return Ok(());
  }
  while let Expr::Group(inner)=expr{expr=inner;}
  if let Expr::Case{scrutinee,arms}=expr{
   if !self.tail_headers.is_empty()&&self.current_fault_frame.is_none()&&self.try_cleanups.is_empty(){
    return self.tail_case(scrutinee,arms);
   }
   let expected=kind.clone();
   if let Some(val)=self.lower_match(scrutinee,arms,Some(&expected),|lower,body|{
    if let Some((last,prefix))=body.split_last(){
     for stmt in prefix{lower.statement(stmt)?;}
     if lower.blocks[lower.current.0].exit.is_none(){
      match last{
       Statement::Expr(val)=>lower.return_value(val,&expected)?,
       other=>lower.statement(other)?,
      }
     }
    }
    Ok(None)
   })?{
    self.ret(Some(val))?;
   }
   return Ok(());
  }
  let value=self.expr(expr,kind)?;
  if self.blocks[self.current.0].exit.is_none(){
   self.ret(Some(value))?;
  }
  Ok(())
 }
 fn tail_case(&mut self,scrutinee:&Expr,arms:&[MatchArm])->Result<()>{
  let result=self.signature.result.clone();
  if let Some(val)=self.lower_match(scrutinee,arms,result.as_ref(),|lower,body|{
   lower.body_tail(body,true)?;
   if lower.signature.result.is_some()&&lower.blocks[lower.current.0].exit.is_none(){
    return fail("tail case arm must return a value");
   }
   Ok(None)
  })?{
   self.ret(Some(val))?;
  }
  Ok(())
 }
 fn exit(&mut self,exit:Exit)->Result<()>{
  if self.blocks[self.current.0].exit.is_some(){
   if self.saw_diverging_expr{return Ok(());}
   return fail("nested native block already terminated");
  }
  if matches!(exit,Exit::Trap){
   self.attach_fault_edge_if_needed()?;
  }
  self.blocks[self.current.0].exit=Some(exit);Ok(())
 }
 fn kind(&self,r:Reg)->Result<&ValueShape>{
  self.kinds.get(r.0).ok_or_else(||Error("missing typed nested register".into()))
 }
 fn named_shape(&self,name:&str)->Result<ValueShape>{
  cached_shape(self.shape_cache,&celc_parser::Type{name:name.into(),arguments:Vec::new()},self.defs)
 }
 fn field(kind:&ValueShape,name:&str)->Result<(usize,ValueShape)>{
  let ValueShape::Struct{fields,..}=kind else{
   return fail("nested field access requires a struct value");
  };
  fields.iter().enumerate().find(|(_, (field,_))|field==name)
   .map(|(index,(_,kind))|(index,kind.clone()))
   .ok_or_else(||Error(format!("unknown struct field {name}")))
 }
 fn index_expr(&mut self,expr:&Expr)->Result<Reg>{
  let kind=self.infer(expr)?;
  if !matches!(kind,ValueShape::I64|ValueShape::U64){return fail("sequence index must be i64 or u64");}
  self.expr(expr,&kind)
 }
 fn try_input_shape(&self,operand:&Expr,success:Option<&ValueShape>)->Result<ValueShape>{
  let outer=self.signature.result.as_ref().ok_or_else(||Error("? requires an Option/Result return type".into()))?;
  let source=self.infer(operand).or_else(|original|{
   fn constructor(expr:&Expr)->Option<&str>{
    match expr{
     Expr::Group(inner)=>constructor(inner),
     Expr::Variable(name) if name=="None"=>Some(name),
     Expr::Call{callee,..}=>match callee.as_ref(){
      Expr::Variable(name) if matches!(name.as_str(),"Some"|"None"|"Ok"|"Err")=>Some(name),
      _=>None,
     },
     _=>None,
    }
   }
   match (outer,constructor(operand)){
    (ValueShape::Option(value),Some("Some"|"None"))=>
     Ok(ValueShape::Option(Box::new(success.unwrap_or(value).clone()))),
    (ValueShape::Result(value,error),Some("Ok"|"Err"))=>
     Ok(ValueShape::Result(Box::new(success.unwrap_or(value).clone()),error.clone())),
    _=>Err(original),
   }
  })?;
  match (outer,&source){
   (ValueShape::Option(_),ValueShape::Option(_))=>{},
   (ValueShape::Result(_,outer_error),ValueShape::Result(_,source_error)) if outer_error==source_error=>{},
   (ValueShape::Result(_,_),ValueShape::Result(_,_))=>
    return fail("Result ? requires exactly the enclosing error type"),
   (ValueShape::Option(_)|ValueShape::Result(_,_),_)=>
    return fail("? operand must use the enclosing Option/Result family"),
   _=>return fail("? requires an Option/Result return type"),
  }
  Ok(source)
 }
 fn checked_int_cast(&mut self,operand:&Expr,target:&str,expected:&ValueShape)->Result<Reg>{
  let dst_shape=fixed_int_shape(target)?;
  if expected!=&ValueShape::Option(Box::new(dst_shape.clone())){
   return fail("checked cast expected type mismatch");
  }
  let src_shape=self.infer(operand)?;
  let Some((src_min,src_max))=fixed_int_bounds(&src_shape) else{
   return fail("checked cast requires a fixed-width integer operand");
  };
  let (dst_min,dst_max)=fixed_int_bounds(&dst_shape).expect("validated target int");
  let src_reg=self.expr(operand,&src_shape)?;
  let need_lo=src_min<dst_min;
  let need_hi=src_max>dst_max;
  if !need_lo&&!need_hi{
   let cast_reg=if src_shape==dst_shape{src_reg}else{
    let r=self.reg(dst_shape)?;
    self.op(Op::Unary{dest:r,op:Unary::IntCast,value:src_reg})?;
    r
   };
   let dest=self.reg(expected.clone())?;
   self.op(Op::Make{dest,variant:SumVariant::Some,payload:Some(cast_reg)})?;
   return Ok(dest);
  }
  let ok_block=self.block()?;
  let none_block=self.block()?;
  let join_block=self.block()?;
  if need_lo{
   let lo_val=fixed_int_const_lo(&src_shape,dst_min)?;
   let lo_reg=self.reg(src_shape.clone())?;
   self.op(Op::Const{dest:lo_reg,value:lo_val})?;
   let lo_ok=self.reg(ValueShape::Bool)?;
   self.op(Op::Binary{dest:lo_ok,op:Binary::GreaterEqual,left:src_reg,right:lo_reg})?;
   if need_hi{
    let hi_block=self.block()?;
    self.exit(Exit::Branch{condition:lo_ok,yes:hi_block,no:none_block})?;
    self.current=hi_block;
   }else{
    self.exit(Exit::Branch{condition:lo_ok,yes:ok_block,no:none_block})?;
   }
  }
  if need_hi{
   let hi_val=fixed_int_const_hi(&src_shape,dst_max)?;
   let hi_reg=self.reg(src_shape.clone())?;
   self.op(Op::Const{dest:hi_reg,value:hi_val})?;
   let hi_ok=self.reg(ValueShape::Bool)?;
   self.op(Op::Binary{dest:hi_ok,op:Binary::LessEqual,left:src_reg,right:hi_reg})?;
   self.exit(Exit::Branch{condition:hi_ok,yes:ok_block,no:none_block})?;
  }
  self.current=ok_block;
  let cast_reg=if src_shape==dst_shape{src_reg}else{
   let r=self.reg(dst_shape)?;
   self.op(Op::Unary{dest:r,op:Unary::IntCast,value:src_reg})?;
   r
  };
  let some_reg=self.reg(expected.clone())?;
  self.op(Op::Make{dest:some_reg,variant:SumVariant::Some,payload:Some(cast_reg)})?;
  self.exit(Exit::Jump(join_block))?;
  self.current=none_block;
  let none_reg=self.reg(expected.clone())?;
  self.op(Op::Make{dest:none_reg,variant:SumVariant::None,payload:None})?;
  self.exit(Exit::Jump(join_block))?;
  self.current=join_block;
  let dest=self.reg(expected.clone())?;
  self.op(Op::Phi{dest,sources:vec![(ok_block,some_reg),(none_block,none_reg)]})?;
  Ok(dest)
 }
 fn try_value(&mut self,operand:&Expr,expected:&ValueShape)->Result<Reg>{
  let input=self.try_input_shape(operand,Some(expected))?;
  let success=match &input{
   ValueShape::Option(value)|ValueShape::Result(value,_)=>value.as_ref(),
   _=>return fail("? requires an Option/Result operand"),
  };
  if success!=expected{return fail("? success payload differs from the expected value type");}
  // Evaluate once, including any Vec pop/remove binding update. Both
  // branches refer to this same typed sum and original owned payload.
  let source=self.expr(operand,&input)?;
  let variant=if matches!(input,ValueShape::Option(_)){SumVariant::Some}else{SumVariant::Ok};
  let condition=self.reg(ValueShape::Bool)?;self.op(Op::Test{dest:condition,source,variant})?;
  let resume=self.block()?;let propagate=self.block()?;
  self.exit(Exit::Branch{condition,yes:resume,no:propagate})?;
  self.current=propagate;
  let outer=self.signature.result.clone().ok_or_else(||Error("? requires a result type".into()))?;
  let (failure,payload)=match &input{
   ValueShape::Option(_)=>(SumVariant::None,None),
   ValueShape::Result(_,error)=>{
    let dest=self.reg(error.as_ref().clone())?;
    self.op(Op::Extract{dest,source,variant:SumVariant::Err})?;
    (SumVariant::Err,Some(dest))
   }
   _=>return fail("? requires an Option/Result operand"),
  };
  let failed=self.reg(outer)?;self.op(Op::Make{dest:failed,variant:failure,payload})?;
  self.ret(Some(failed))?;
  self.current=resume;
  let dest=self.reg(expected.clone())?;self.op(Op::Extract{dest,source,variant})?;Ok(dest)
 }
 fn length(&mut self,source:Reg)->Result<Reg>{
  if !matches!(self.kind(source)?,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Text|ValueShape::HeapText|ValueShape::Vector(_)|ValueShape::Map(_)|ValueShape::Binary){
   return fail("len requires an array, slice or String");
  }
  let dest=self.reg(ValueShape::U64)?;self.op(Op::Len{dest,source})?;Ok(dest)
 }
 fn slicing(&mut self,base:&Expr,start:Option<&Expr>,end:Option<&Expr>,expected:&ValueShape)->Result<Reg>{
  let source_kind=self.infer(base)?;
  if matches!(source_kind,ValueShape::Map(_)){return fail("Map slicing is not supported");}
  let result=match &source_kind{
   ValueShape::Text=>ValueShape::Text,
   ValueShape::HeapText=>ValueShape::HeapText,
   ValueShape::Binary=>ValueShape::Binary,
   ValueShape::Vector(element)=>ValueShape::Vector(element.clone()),
   _=>ValueShape::Slice(Box::new(source_kind.sequence_element().map_err(|e|Error(e.0))?.clone())),
  };
  if &result!=expected{return fail("slice expression has wrong result type");}
  let source=self.expr(base,&source_kind)?;
  let start=match start{Some(expr)=>self.index_expr(expr)?,None=>self.expr(&Expr::Integer(0),&ValueShape::U64)?};
  let end=match end{Some(expr)=>self.index_expr(expr)?,None=>self.length(source)?};
  let dest=self.reg(result)?;self.op(Op::Slice{dest,source,start,end})?;Ok(dest)
 }
 fn local_place_kind(&self,expr:&Expr)->Result<ValueShape>{
  let root=Self::assignment_path(expr,&mut Vec::new())?;
  if !self.locals.contains_key(&root){return fail(format!("unknown local place {root}"));}
  self.infer(expr)
 }
 fn local_place(&mut self,expr:&Expr)->Result<LocalPlace>{
  let mut steps=Vec::new();let root=Self::assignment_path(expr,&mut steps)?;
  let original=*self.locals.get(&root).ok_or_else(||Error(format!("unknown local place {root}")))?;
  let mut source=original;let mut path=Vec::with_capacity(steps.len());
  // Save each parent and each evaluated index before lowering later
  // arguments. Rebuilding the place never evaluates source syntax again.
  for step in steps{
   let parent=source;
   match step{
    PlaceStep::Field(name)=>{
     let (index,child)=Self::field(self.kind(parent)?,name)?;
     source=self.reg(child)?;self.op(Op::Field{dest:source,source:parent,index})?;
     path.push(EvaluatedPlaceStep::Field{parent,index});
    }
    PlaceStep::Index(expr)=>{
     let child=self.kind(parent)?.sequence_element().map_err(|e|Error(e.0))?.clone();
     let index=self.index_expr(expr)?;source=self.reg(child)?;
     self.op(Op::Index{dest:source,source:parent,index})?;
     path.push(EvaluatedPlaceStep::Index{parent,index});
    }
   }
  }
  let kind=self.kind(source)?.clone();
  if self.locals.get(&root)!=Some(&original){
   return fail("receiver bounds cannot mutate the same root binding");
  }
  Ok(LocalPlace{root,original,source,kind,path})
 }
 fn update_local_place(&mut self,place:LocalPlace,mut value:Reg)->Result<()>{
  if self.locals.get(&place.root)!=Some(&place.original){
   return fail("nested mutations of the same root must be separate statements");
  }
  for step in place.path.into_iter().rev(){
   match step{
    EvaluatedPlaceStep::Field{parent,index}=>{
     let dest=self.reg(self.kind(parent)?.clone())?;
     self.op(Op::WithField{dest,source:parent,index,value})?;value=dest;
    }
    EvaluatedPlaceStep::Index{parent,index}=>{
     let dest=self.reg(self.kind(parent)?.clone())?;
     self.op(Op::WithIndex{dest,source:parent,index,value})?;value=dest;
    }
   }
  }
  self.update_local(place.root,value)
 }
 fn vector_mutation(&mut self,name:&str,args:&[Expr])->Result<Option<Reg>>{
  let arity=match name{"vec_push"|"vec_reserve"|"vec_remove"|"vec_extend"|"vec_truncate"=>2,
   "vec_insert"|"vec_swap"=>3,"vec_pop"|"vec_clear"|"vec_reverse"=>1,
   _=>return fail("unknown Vec mutation")};
  if args.len()!=arity{return fail(format!("{name} requires {arity} arguments"));}
  let place=self.local_place(&args[0])?;
  let source=place.source;let kind=place.kind.clone();
  let element=vector_element(&kind)?.clone();
  let (updated,result)=match name{
   "vec_push"=>{
    let value=self.expr(&args[1],&element)?;let dest=self.reg(kind)?;
    self.op(Op::VecPush{dest,source,value})?;(dest,None)
   }
   "vec_insert"=>{
    let index=self.index_expr(&args[1])?;let value=self.expr(&args[2],&element)?;
    let dest=self.reg(kind)?;self.op(Op::VecInsert{dest,source,index,value})?;(dest,None)
   }
   "vec_reserve"=>{
    let additional=self.index_expr(&args[1])?;let dest=self.reg(kind)?;
    self.op(Op::VecReserve{dest,source,additional})?;(dest,None)
   }
   "vec_clear"=>{
    let dest=self.reg(kind)?;self.op(Op::VecClear{dest,source})?;(dest,None)
   }
   "vec_extend"=>{
    let other_kind=self.infer(&args[1])?;
    if !matches!(other_kind,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Vector(_))||
      other_kind.sequence_element().map_err(|e|Error(e.0))?!=&element{
     return fail("vec_extend requires an array, slice or Vec with exactly matching element type");
    }
    let other=self.expr(&args[1],&other_kind)?;let dest=self.reg(kind)?;
    self.op(Op::VecExtend{dest,source,other})?;(dest,None)
   }
   "vec_truncate"=>{
    let length=self.index_expr(&args[1])?;let dest=self.reg(kind)?;
    self.op(Op::VecTruncate{dest,source,length})?;(dest,None)
   }
   "vec_reverse"=>{
    let dest=self.reg(kind)?;self.op(Op::VecReverse{dest,source})?;(dest,None)
   }
   "vec_swap"=>{
    let left=self.index_expr(&args[1])?;let right=self.index_expr(&args[2])?;let dest=self.reg(kind)?;
    self.op(Op::VecSwap{dest,source,left,right})?;(dest,None)
   }
   "vec_pop"=>{
    let dest=self.reg(ValueShape::Option(Box::new(element)))?;let updated=self.reg(kind)?;
    self.op(Op::VecPop{dest,updated,source})?;(updated,Some(dest))
   }
   "vec_remove"=>{
    let index=self.index_expr(&args[1])?;let dest=self.reg(element)?;let updated=self.reg(kind)?;
    self.op(Op::VecRemove{dest,updated,source,index})?;(updated,Some(dest))
   }
   _=>return fail("unknown Vec mutation"),
  };
  self.update_local_place(place,updated)?;Ok(result)
 }
 fn text_mutation(&mut self,name:&str,args:&[Expr])->Result<Option<Reg>>{
  let arity=match name{
   "str_push"|"str_truncate"=>2,"str_insert"|"str_remove_range"=>3,
   "str_replace_range"=>4,"str_clear"=>1,_=>return fail("unknown String mutation"),
  };
  if args.len()!=arity{return fail(format!("{name} requires {arity} arguments"));}
  let place=self.local_place(&args[0])?;
  if place.kind!=ValueShape::HeapText{return fail("String mutation requires a String place");}
  let source=place.source;
  let (updated,result)=match name{
   "str_clear"=>(self.expr(&Expr::String(String::new()),&ValueShape::HeapText)?,None),
   "str_truncate"=>{
    let length=self.index_expr(&args[1])?;let dest=self.reg(ValueShape::HeapText)?;
    self.op(Op::TextTruncate{dest,source,length})?;(dest,None)
   }
   "str_push"=>{
    let replacement=self.expr(&args[1],&ValueShape::HeapText)?;
    let dest=self.reg(ValueShape::HeapText)?;
    self.op(Op::TextConcat{dest,left:source,right:replacement})?;
    (dest,None)
   }
   _=>{
    let (start,end)=match name{
     "str_insert"=>{let index=self.index_expr(&args[1])?;(index,index)},
     "str_remove_range"|"str_replace_range"=>(self.index_expr(&args[1])?,self.index_expr(&args[2])?),
     _=>return fail("unknown String mutation"),
    };
    let result=if name=="str_remove_range"{
     let dest=self.reg(ValueShape::HeapText)?;self.op(Op::Slice{dest,source,start,end})?;Some(dest)
    }else{None};
    let replacement=match name{
     "str_insert"=>self.expr(&args[2],&ValueShape::HeapText)?,
     "str_replace_range"=>self.expr(&args[3],&ValueShape::HeapText)?,
     "str_remove_range"=>self.expr(&Expr::String(String::new()),&ValueShape::HeapText)?,
     _=>return fail("unknown String mutation"),
    };
    let dest=self.reg(ValueShape::HeapText)?;self.op(Op::TextSplice{dest,source,start,end,replacement})?;
    (dest,result)
   }
  };
  self.update_local_place(place,updated)?;Ok(result)
 }
 fn collection_mutation(&mut self,name:&str,args:&[Expr])->Result<Option<Reg>>{
  let arity=match name{"map_put"=>3,"map_clear"|"binary_clear"=>1,_=>2};
  if args.len()!=arity{return fail(format!("{name} requires {arity} arguments"));}
  let place=self.local_place(&args[0])?;let source=place.source;
  let mut result=None;
  let updated=match name{
   "map_put"=>{
    let (key_kind,value_kind)=place.kind.map_parts().map_err(|e|Error(e.0))?;
    let key=self.expr(&args[1],key_kind)?;let value=self.expr(&args[2],value_kind)?;
    let dest=self.reg(place.kind.clone())?;self.op(Op::MapPut{dest,source,key,value})?;dest
   }
   "binary_push"=>{
    if place.kind!=ValueShape::Binary{return fail("binary_push requires a Binary place");}
    let value=self.index_expr(&args[1])?;let dest=self.reg(ValueShape::Binary)?;
    self.op(Op::BinaryPush{dest,source,value})?;dest
   }
   "map_remove"=>{
    let (key_kind,value_kind)=place.kind.map_parts().map_err(|e|Error(e.0))?;
    let key=self.expr(&args[1],key_kind)?;
    let dest=self.reg(ValueShape::Option(Box::new(value_kind.clone())))?;
    let updated=self.reg(place.kind.clone())?;self.op(Op::MapRemove{dest,updated,source,key})?;
    result=Some(dest);updated
   }
   "map_clear"=>{
    place.kind.map_parts().map_err(|e|Error(e.0))?;
    let dest=self.reg(place.kind.clone())?;self.op(Op::MapNew{dest})?;dest
   }
   "binary_clear"|"binary_extend"=>{
    if place.kind!=ValueShape::Binary{return fail("Binary mutation requires a Binary place");}
    let dest=self.reg(ValueShape::Binary)?;
    if name=="binary_clear"{self.op(Op::BinaryNew{dest})?;}else{
     let right=self.expr(&args[1],&ValueShape::Binary)?;
     self.op(Op::BinaryConcat{dest,left:source,right})?;
    }
    dest
   }
   _=>return fail("unknown collection mutation"),
  };
  self.update_local_place(place,updated)?;Ok(result)
 }
 fn map_kind(key:ValueShape,value:ValueShape)->ValueShape{
  ValueShape::Map(Box::new(ValueShape::Struct{name:"__cel_map_entry".into(),
   fields:vec![("key".into(),key),("value".into(),value)]}))
 }
 fn comprehension_scope(&self,qualifiers:&[Qualifier])->Result<Lower<'_>>{
  let mut scope=Lower{signature:self.signature.clone(),all:self.all,non_faulting:self.non_faulting,defs:self.defs,shape_cache:self.shape_cache,kinds:Vec::with_capacity(self.locals.len()),
   parameters:Vec::new(),op_count:0,blocks:Vec::new(),block_can_fault:Vec::new(),current:Block(0),locals:HashMap::with_capacity(self.locals.len()),
   loops:Vec::new(),capture_names:Vec::new(),recoverable:self.recoverable,actor_vm:self.actor_vm,retained:None,tail_headers:HashMap::new(),
   locations:Vec::new(),const_tables:Vec::new(),call_locs:HashMap::new(),stmt_locs:Default::default(),decl_loc:None,current_loc:None,
   fault_frames:Vec::new(),current_fault_frame:None,try_cleanups:Vec::new(),saw_diverging_expr:false};
  // Inference needs only live bindings, not every temporary SSA register.
  for (name,reg) in &self.locals{
   let local=scope.reg(self.kind(*reg)?.clone())?;
   scope.locals.insert(name.clone(),local);
  }
  for qualifier in qualifiers{
   let bindings=match qualifier{
    Qualifier::Filter(expr)=>{
     if scope.infer(expr)?!=ValueShape::Bool{return fail("comprehension filter must be bool");}continue;
    }
    Qualifier::Generate{name,iterable}=>{
     let kind=scope.infer(iterable)?;
     if !matches!(kind,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Vector(_)){
      return fail("list generator requires an array, slice or Vec");
     }
     vec![(name,kind.sequence_element().map_err(|e|Error(e.0))?.clone())]
    }
    Qualifier::BinaryGenerate{name,iterable}=>{
     if scope.infer(iterable)?!=ValueShape::Binary{return fail("binary generator requires Binary");}
     vec![(name,ValueShape::U64)]
    }
    Qualifier::MapGenerate{key,value,iterable}=>{
     let kind=scope.infer(iterable)?;let (key_kind,value_kind)=kind.map_parts().map_err(|e|Error(e.0))?;
     vec![(key,key_kind.clone()),(value,value_kind.clone())]
    }
   };
   for (name,kind) in bindings{
    if name=="_"{continue;}
    if scope.locals.contains_key(name){return fail("comprehension binding shadows an existing local");}
    let reg=scope.reg(kind)?;scope.locals.insert(name.clone(),reg);
   }
  }
  Ok(scope)
 }
 fn comprehension(&mut self,output:&ComprehensionOutput,qualifiers:&[Qualifier],expected:&ValueShape)->Result<Reg>{
  if self.recoverable&&!self.actor_vm{return fail("comprehensions are not supported in native Actor handlers");}
  self.comprehension_scope(qualifiers)?;
  let accumulator=format!("\0comprehension_{}",self.kinds.len());
  let call=|name:&str,arguments:Vec<Expr>|Statement::Expr(Expr::Call{callee:Box::new(Expr::Variable(name.into())),arguments});
  let acc=||Expr::Variable(accumulator.clone());
  let mut body=match output{
   ComprehensionOutput::List(value)=>{
    vector_element(expected)?;vec![call("vec_push",vec![acc(),value.as_ref().clone()])]
   }
   ComprehensionOutput::Map{key,value}=>{
    expected.map_parts().map_err(|e|Error(e.0))?;
    vec![call("map_put",vec![acc(),key.as_ref().clone(),value.as_ref().clone()])]
   }
   ComprehensionOutput::Binary(values)=>{
    if *expected!=ValueShape::Binary{return fail("binary comprehension requires Binary output");}
    values.iter().map(|value|call("binary_push",vec![acc(),value.clone()])).collect()
   }
  };
  for (index,qualifier) in qualifiers.iter().enumerate().rev(){
   body=vec![match qualifier{
    Qualifier::Generate{name,iterable}|Qualifier::BinaryGenerate{name,iterable}=>
     Statement::For{name:name.clone(),iterable:iterable.clone(),body},
    Qualifier::MapGenerate{key,value,iterable}=>{
     let entry=format!("{accumulator}_entry_{index}");let mut inner=Vec::new();
     for (binding,field) in [(key,"key"),(value,"value")]{
      if binding!="_"{inner.push(Statement::Let{name:binding.clone(),ty:None,
       value:Expr::Field{base:Box::new(Expr::Variable(entry.clone())),name:field.into()}});}
     }
     inner.extend(body);Statement::For{name:entry,iterable:iterable.clone(),body:inner}
    }
    Qualifier::Filter(condition)=>Statement::If{condition:condition.clone(),then_body:body,else_body:Vec::new()},
   }];
  }
  let initial=self.reg(expected.clone())?;
  match expected{
   ValueShape::Vector(_)=>{
    let capacity=match qualifiers{
     [Qualifier::Generate{iterable:Expr::Variable(name),..}|
      Qualifier::BinaryGenerate{iterable:Expr::Variable(name),..}|
      Qualifier::MapGenerate{iterable:Expr::Variable(name),..}]=>{
      if let Some(&src)=self.locals.get(name){
       if matches!(self.kinds[src.0],ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Array(_,_)|ValueShape::Map(_)|ValueShape::Binary){
        self.length(src)?
       }else{self.expr(&Expr::Integer(0),&ValueShape::U64)?}
      }else{self.expr(&Expr::Integer(0),&ValueShape::U64)?}
     }
     _=>self.expr(&Expr::Integer(0),&ValueShape::U64)?,
    };
    self.op(Op::VecNew{dest:initial,capacity})?;
   }
   ValueShape::Map(_)=>self.op(Op::MapNew{dest:initial})?,
   ValueShape::Binary=>self.op(Op::BinaryNew{dest:initial})?,
   _=>return fail("invalid comprehension accumulator type"),
  }
  self.locals.insert(accumulator.clone(),initial);
  // The hidden output is freshly allocated after the input binding. Its
  // pushes cannot affect a traversal of that pre-existing input.
  if let [Statement::For{name,iterable:iterable @ Expr::Variable(_),body}]=body.as_slice(){
   self.for_statement(name,iterable,body,Some(&accumulator))?;
  }else{self.body(&body)?;}
  self.locals.remove(&accumulator).ok_or_else(||Error("comprehension accumulator escaped its scope".into()))
 }
 fn wrap_comprehension_qualifiers(prefix:&str,qualifiers:&[Qualifier],mut body:Vec<Statement>)->Vec<Statement>{
  for (index,qualifier) in qualifiers.iter().enumerate().rev(){
   body=vec![match qualifier{
    Qualifier::Generate{name,iterable}|Qualifier::BinaryGenerate{name,iterable}=>
     Statement::For{name:name.clone(),iterable:iterable.clone(),body},
    Qualifier::MapGenerate{key,value,iterable}=>{
     let entry=format!("{prefix}_entry_{index}");let mut inner=Vec::new();
     for (binding,field) in [(key,"key"),(value,"value")]{
      if binding!="_"{inner.push(Statement::Let{name:binding.clone(),ty:None,
       value:Expr::Field{base:Box::new(Expr::Variable(entry.clone())),name:field.into()}});}
     }
     inner.extend(body);Statement::For{name:entry,iterable:iterable.clone(),body:inner}
    }
    Qualifier::Filter(condition)=>Statement::If{condition:condition.clone(),then_body:body,else_body:Vec::new()},
   }];
  }
  body
 }
 fn discard_comprehension(&mut self,output:&ComprehensionOutput,qualifiers:&[Qualifier])->Result<()>{
  if self.recoverable&&!self.actor_vm{return fail("comprehensions are not supported in native Actor handlers");}
  self.comprehension_scope(qualifiers)?;
  let prefix=format!("\0discard_comp_{}",self.kinds.len());
  let inner=match output{
   ComprehensionOutput::List(value)=>vec![Statement::Expr(value.as_ref().clone())],
   ComprehensionOutput::Map{key,value}=>vec![
    Statement::Expr(key.as_ref().clone()),
    Statement::Expr(value.as_ref().clone()),
   ],
   ComprehensionOutput::Binary(_)=>return fail("binary comprehension cannot be discarded without validation"),
  };
  let body=Self::wrap_comprehension_qualifiers(&prefix,qualifiers,inner);
  self.body(&body)
 }
 fn len_comprehension(&mut self,elem:&Expr,qualifiers:&[Qualifier])->Result<Reg>{
  if self.recoverable&&!self.actor_vm{return fail("comprehensions are not supported in native Actor handlers");}
  self.comprehension_scope(qualifiers)?;
  // A single unfiltered generator produces exactly one element per
  // input. Eliminate the traversal only for an elementary, Copy result
  // and a Copy input element, preserving faults and ownership for all
  // other heads. This fast path applies across array/Vec/Map/Binary.
  if let [qualifier]=qualifiers{
   let (iterable,head_is_bound)=match qualifier{
    Qualifier::Generate{name,iterable}|Qualifier::BinaryGenerate{name,iterable}=>
     (Some(iterable),matches!(elem,Expr::Variable(v) if v==name&&name!="_")),
    Qualifier::MapGenerate{key,value,iterable}=>
     (Some(iterable),matches!(elem,Expr::Variable(v) if (v==key||v==value)&&v!="_")),
    Qualifier::Filter(_)=>(None,false),
   };
   let literal=matches!(elem,Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)|Expr::Char(_));
   if head_is_bound||literal{
    if let Some(Expr::Variable(name))=iterable{
     if let Some(&source)=self.locals.get(name){
      if self.fusion_copy_values(elem,qualifiers)?{return self.length(source);}
     }
    }
   }
  }
  let count_var=format!("\0len_comp_{}",self.kinds.len());
  let initial=self.expr(&Expr::Integer(0),&ValueShape::U64)?;
  self.locals.insert(count_var.clone(),initial);
  let inner=vec![
   Statement::Expr(elem.clone()),
   Statement::Expr(Expr::Binary{
    operator:"=".into(),
    left:Box::new(Expr::Variable(count_var.clone())),
    right:Box::new(Expr::Binary{
     operator:"+".into(),
     left:Box::new(Expr::Variable(count_var.clone())),
     right:Box::new(Expr::UnsignedInteger(1)),
    }),
   }),
  ];
  let body=Self::wrap_comprehension_qualifiers(&count_var,qualifiers,inner);
  self.body(&body)?;
  self.locals.remove(&count_var).ok_or_else(||Error("comprehension length counter escaped its scope".into()))
 }
 fn expr(&mut self,expr:&Expr,expected:&ValueShape)->Result<Reg>{
  if let ValueShape::Wide(kind)=expected{
   if celc_parser::wide::is_literal(expr){
    let value=celc_parser::wide::literal(*kind,expr).ok_or_else(||Error(format!("integer literal does not fit {}",kind.name())))?;
    let dest=self.reg(expected.clone())?;self.op(Op::Const{dest,value:Value::Wide(value)})?;return Ok(dest);
   }
  }
  if let ValueShape::Narrow(kind)=expected{
   if let Some(number)=integer_literal(expr){
    let value=narrow_literal(*kind,number).ok_or_else(||Error(format!("{number} does not fit {}",kind.name())))?;
    let dest=self.reg(expected.clone())?;self.op(Op::Const{dest,value})?;return Ok(dest);
   }
  }
  match expr{
   Expr::Case{scrutinee,arms}=>{
    let matched=self.lower_match(scrutinee,arms,Some(expected),|lower,body|{
     let Some((Statement::Expr(value),prefix))=body.split_last() else{
      lower.body(body)?;
      return Ok(None);
     };
     lower.body(prefix)?;
     if lower.blocks[lower.current.0].exit.is_some(){return Ok(None);}
     let r=lower.expr(value,expected)?;
     if lower.blocks[lower.current.0].exit.is_some(){return Ok(None);}
     Ok(Some(r))
    })?;
    if let Some(r)=matched{
     Ok(r)
    }else if self.blocks[self.current.0].exit.is_some(){
     self.saw_diverging_expr=true;
     self.reg(expected.clone())
    }else{
     Err(Error("case has no reachable result".into()))
    }
   }
   Expr::Try(t)=>{
    if let Some(r)=self.lower_try(t,Some(expected))?{
     Ok(r)
    }else if self.blocks[self.current.0].exit.is_some(){
     self.saw_diverging_expr=true;
     self.reg(expected.clone())
    }else{
     Err(Error("try has no reachable result".into()))
    }
   }
   Expr::Group(inner)=>self.expr(inner,expected),
   Expr::Atom(name) if *expected==ValueShape::Atom=>{
    let value=Value::atom(name).map_err(|e|Error(e.to_string()))?;
    let dest=self.reg(ValueShape::Atom)?;self.op(Op::Const{dest,value})?;Ok(dest)
   }
   Expr::String(value) if matches!(expected,ValueShape::Text|ValueShape::HeapText)=>{
    expected.validate_value(&Value::Text(value.clone())).map_err(|e|Error(e.0))?;
    let dest=self.reg(expected.clone())?;self.op(Op::Const{dest,value:Value::Text(value.clone())})?;Ok(dest)
   }
   Expr::Array(elements)=>{
    if let ValueShape::Vector(child)=expected{
     expected.layout().map_err(|e|Error(e.0))?;
     let capacity=self.expr(&Expr::UnsignedInteger(elements.len() as u64),&ValueShape::U64)?;
     let mut source=self.reg(expected.clone())?;
     self.op(Op::VecNew{dest:source,capacity})?;
     for item in elements{
      let value=self.expr(item,child)?;
      let dest=self.reg(expected.clone())?;
      self.op(Op::VecPush{dest,source,value})?;
      source=dest;
     }
     return Ok(source);
    }
    let ValueShape::Array(child,count)=expected else{return fail("array literal requires an array or Vec type");};
    if elements.len()!=*count{return fail("array literal length differs from declared type");}
    expected.layout().map_err(|e|Error(e.0))?;
    let elements=elements.iter().map(|expr|self.expr(expr,child)).collect::<Result<Vec<_>>>()?;
    let dest=self.reg(expected.clone())?;self.op(Op::Array{dest,elements})?;Ok(dest)
   }
   Expr::MapLiteral(pairs)=>{
    let (key_kind,value_kind)=expected.map_parts().map_err(|e|Error(e.0))?;
    let mut source=self.reg(expected.clone())?;self.op(Op::MapNew{dest:source})?;
    for (key,value) in pairs{
     let key=self.expr(key,key_kind)?;let value=self.expr(value,value_kind)?;
     let dest=self.reg(expected.clone())?;self.op(Op::MapPut{dest,source,key,value})?;source=dest;
    }
    Ok(source)
   }
   Expr::BinaryLiteral(values)=>{
    if *expected!=ValueShape::Binary{return fail("binary literal requires Binary type");}
    if !values.is_empty() && values.len()<=crate::sum_layout::max_heap_bytes(){
     let mut bytes=Vec::with_capacity(values.len());
     let mut all_const=true;
     for value in values{
      match value{
       Expr::Integer(n) if (0..=255).contains(n)=>bytes.push(*n as u8),
       Expr::UnsignedInteger(n) if *n<=255=>bytes.push(*n as u8),
       _=>{all_const=false;break;}
      }
     }
     if all_const{
      let dest=self.reg(ValueShape::Binary)?;
      self.op(Op::Const{dest,value:Value::Bytes(bytes.into())})?;
      return Ok(dest);
     }
    }
    let mut source=self.reg(ValueShape::Binary)?;self.op(Op::BinaryNew{dest:source})?;
    for value in values{
     let value=self.index_expr(value)?;let dest=self.reg(ValueShape::Binary)?;
     self.op(Op::BinaryPush{dest,source,value})?;source=dest;
    }
    Ok(source)
   }
   Expr::Comprehension{output,qualifiers}=>self.comprehension(output,qualifiers,expected),
   Expr::Index{base,index}=>{
    let parent=self.infer(base)?;
    let child=parent.sequence_element().map_err(|e|Error(e.0))?.clone();
    if &child!=expected{return fail("sequence index has wrong result type");}
    let source=self.expr(base,&parent)?;let index=self.index_expr(index)?;
    let dest=self.reg(child)?;self.op(Op::Index{dest,source,index})?;Ok(dest)
   }
   Expr::Slice{base,start,end}=>self.slicing(base,start.as_deref(),end.as_deref(),expected),
   Expr::Record{name,fields}=>{
    let ValueShape::Struct{name:declared,fields:declared_fields}=expected else{
     return fail("record literal requires its declared struct type");
    };
    if name!=declared || fields.len()!=declared_fields.len(){
     return fail("record literal has wrong nominal type or field count");
    }
    let mut values=vec![None;declared_fields.len()];
    // Evaluate in source order, then arrange the already evaluated SSA
    // values in declaration order for the canonical field layout.
    for (name,value) in fields{
     let (index,kind)=Self::field(expected,name)?;
     if values[index].is_some(){return fail("duplicate record literal field");}
     values[index]=Some(self.expr(value,&kind)?);
    }
    let fields=values.into_iter().collect::<Option<Vec<_>>>()
     .ok_or_else(||Error("record literal is missing a field".into()))?;
    let dest=self.reg(expected.clone())?;
    self.op(Op::Record{dest,fields})?;Ok(dest)
   }
   Expr::Field{base,name}=>{
    let parent=self.infer(base)?;
    let (index,child)=Self::field(&parent,name)?;
    if &child!=expected{return fail("struct field has wrong expected type");}
    let source=self.expr(base,&parent)?;
    let dest=self.reg(child)?;
    self.op(Op::Field{dest,source,index})?;Ok(dest)
   }
   Expr::Unary{operator,operand}=>{
    if let Some(little)=celc_parser::list_patterns::pack_word_endian(operator){
     if *expected!=ValueShape::Binary{return fail("integer segment produces Binary");}
     let shape=self.infer(operand)?;
     let name=match shape{
      ValueShape::I64=>"std::binary::pack_i64",
      ValueShape::U64=>"std::binary::pack_u64",
      _=>return fail("64-bit binary segments require i64 or u64"),
     };
     let word=self.expr(operand,&shape)?;
     let endian=self.expr(&Expr::Boolean(little),&ValueShape::Bool)?;
     let dest=self.reg(ValueShape::Binary)?;
     self.op(Op::Call{dest,name:name.into(),args:vec![word,endian]})?;
     return Ok(dest);
    }
    if operator=="try"{return self.try_value(operand,expected);}
    if let Some(target)=celc_parser::narrow::typed_int_literal_target(operator){
     let shape=fixed_int_shape(target)?;
     if &shape!=expected{return fail(format!("typed integer literal `{target}` does not match expected type"));}
     return self.expr(operand,&shape);
    }
    if let Some(target)=celc_parser::narrow::checked_cast_target(operator){
     return self.checked_int_cast(operand,target,expected);
    }
    if celc_parser::list_patterns::is_to_u64_bits(operator){
     if *expected!=ValueShape::U64{
      return fail("to_u64_bits requires u64 expected type");
     }
     let src_shape=self.infer(operand)?;
     if !is_fixed_int_shape(&src_shape){
      return fail("integer binary segment requires a fixed-width integer operand");
     }
     let src_reg=self.expr(operand,&src_shape)?;
     if src_shape==ValueShape::U64{
      return Ok(src_reg);
     }
     let dest=self.reg(ValueShape::U64)?;
     self.op(Op::Unary{dest,op:Unary::ToU64Bits,value:src_reg})?;
     return Ok(dest);
    }
    let op=match operator.as_str(){
     "-" if expected.supports_negation()=>Unary::Neg,
     "!" if *expected==ValueShape::Bool=>Unary::Not,
     "bnot" if expected.is_integer()=>Unary::BitNot,
     _=>return fail("invalid nested unary operation or expected type"),
    };
    let value=self.expr(operand,expected)?;
    let dest=self.reg(expected.clone())?;
    self.op(Op::Unary{dest,op,value})?;
    Ok(dest)
   }
   Expr::Binary{operator,left,right} if operator=="&&"||operator=="||"=>{
    if *expected!=ValueShape::Bool{
     return fail("boolean short circuit requires bool result");
    }
    let lhs=self.expr(left,&ValueShape::Bool)?;
    // LHS effects occur on both paths; RHS Vec mutations occur only on
    // the evaluation path. Snapshot the environment after the LHS.
    let outer=self.locals.clone();
    let evaluate=self.block()?;let skip=self.block()?;
    let (yes,no)=if operator=="&&"{(evaluate,skip)}else{(skip,evaluate)};
    self.exit(Exit::Branch{condition:lhs,yes,no})?;
    self.current=skip;
    let skipped=self.reg(ValueShape::Bool)?;
    self.op(Op::Const{dest:skipped,value:Value::Bool(operator=="||")})?;
    let skip_end=self.current;
    self.current=evaluate;self.locals=outer.clone();
    let rhs=self.expr(right,&ValueShape::Bool)?;
    let eval_end=self.current;
    let eval_locals=self.locals.clone();
    let join=self.block()?;
    self.current=skip_end;self.exit(Exit::Jump(join))?;
    self.current=eval_end;self.exit(Exit::Jump(join))?;
    self.current=join;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Phi{dest,sources:vec![(skip_end,skipped),(eval_end,rhs)]})?;
    self.locals=outer.clone();
    let mut names=outer.keys().cloned().collect::<Vec<_>>();names.sort();
    for name in names{
     let skipped=outer[&name];
     let evaluated=*eval_locals.get(&name).ok_or_else(||
      Error("missing live local after short-circuit RHS".into())
     )?;
     let chosen=if skipped==evaluated{skipped}else{
      let kind=self.kind(skipped)?.clone();
      if self.kind(evaluated)?!=&kind{return fail("short-circuit join has incompatible local types");}
      let joined=self.reg(kind)?;
      self.op(Op::Phi{dest:joined,sources:vec![(skip_end,skipped),(eval_end,evaluated)]})?;
      joined
     };
     self.update_local(name,chosen)?;
    }
    Ok(dest)
   }
   Expr::Binary{operator,left,right}=>{
    if operator=="+" && matches!(expected,ValueShape::Text|ValueShape::HeapText){
     let left=self.expr(left,expected)?;let right=self.expr(right,expected)?;
     let dest=self.reg(expected.clone())?;self.op(Op::TextConcat{dest,left,right})?;return Ok(dest);
    }
    let (opcode,operand_kind)=match operator.as_str(){
     "band"|"bor"|"bxor"|"bsl"|"bsr"=>{
      if !expected.is_integer(){return fail("bitwise operations require matching integer operands");}
      (Binary::Bits(Bitwise::from_operator(operator).unwrap()),expected.clone())
     }
     "+"|"-"|"*"|"/"|"%"=>{
      if !expected.is_numeric(){
       return fail("nested arithmetic requires a numeric result");
      }
      (match operator.as_str(){
       "+"=>Binary::Add,"-"=>Binary::Subtract,
       "*"=>Binary::Multiply,"/"=>Binary::Divide,
       _=>Binary::Remainder
      },expected.clone())
     }
     "=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="=>{
      if *expected!=ValueShape::Bool{
       return fail("nested comparison must return bool");
      }
      let left_kind=self.infer(left).ok();
      let right_kind=self.infer(right).ok();
      if matches!(operator.as_str(),"=:="|"=/="){
       if let (Some(lk),Some(rk))=(&left_kind,&right_kind){
        if lk!=rk{
         let _=self.expr(left,lk)?;
         let _=self.expr(right,rk)?;
         let dest=self.reg(expected.clone())?;
         self.op(Op::Const{dest,value:Value::Bool(operator=="=/=")})?;
         return Ok(dest);
        }
       }
      }
      let kind=Self::operand_kind(left,left_kind,right_kind)
       .ok_or_else(||Error("cannot infer nested comparison operands".into()))?;
      if !kind.is_numeric()&&!matches!(kind,ValueShape::Bool|ValueShape::Char|ValueShape::Text|ValueShape::HeapText|ValueShape::Atom){
       return fail("nested comparison operands must be scalar");
      }
      if !matches!(operator.as_str(),"=="|"!="|"=:="|"=/=")&&!kind.is_numeric()&&kind!=ValueShape::Char{
       return fail("nested ordered comparison requires numeric operands");
      }
      (match operator.as_str(){
       "=="|"=:="=>Binary::NotEqual, // rewritten below as explicit Equal
       "!="|"=/="=>Binary::NotEqual,
       "<"=>Binary::Less,"<="=>Binary::LessEqual,
       ">"=>Binary::Greater,_=>Binary::GreaterEqual,
      },kind)
     }
     _=>return fail("unsupported nested binary operator"),
    };
    let lhs=self.expr(left,&operand_kind)?;
    let rhs=self.expr(right,&operand_kind)?;
    let dest=self.reg(expected.clone())?;
    if matches!(operator.as_str(),"=="|"=:="){
     self.op(Op::Equal{dest,left:lhs,right:rhs})?;
    }else{
     self.op(Op::Binary{dest,op:opcode,left:lhs,right:rhs})?;
    }
    Ok(dest)
   }
   Expr::Float(text)=>{
    let ValueShape::Float(width)=expected else{return fail("floating-point literal requires f32 or f64");};
    let value=width.parse_literal(text).ok_or_else(||Error(format!("floating-point literal does not fit {}",width.name())))?;
    let dest=self.reg(expected.clone())?;self.op(Op::Const{dest,value:Value::Float(value)})?;Ok(dest)
   }
   Expr::Char(value) if *expected==ValueShape::Char=>{
    let dest=self.reg(ValueShape::Char)?;self.op(Op::Const{dest,value:Value::Char(*value)})?;Ok(dest)
   }
   Expr::Integer(n)=>match expected{
    ValueShape::I64=>{
     let dest=self.reg(expected.clone())?;
     self.op(Op::Const{dest,value:Value::I64(*n)})?;Ok(dest)
    }
    ValueShape::U64 if *n>=0=>{
     let dest=self.reg(expected.clone())?;
     self.op(Op::Const{dest,value:Value::U64(*n as u64)})?;Ok(dest)
    }
    _=>fail("integer literal does not match expected nested type"),
   },
   Expr::UnsignedInteger(n) if *expected==ValueShape::U64=>{
    let dest=self.reg(expected.clone())?;
    self.op(Op::Const{dest,value:Value::U64(*n)})?;Ok(dest)
   }
   Expr::Boolean(v) if *expected==ValueShape::Bool=>{
    let dest=self.reg(expected.clone())?;
    self.op(Op::Const{dest,value:Value::Bool(*v)})?;Ok(dest)
   }
   Expr::Variable(name) if name=="None"||name.contains("::")=>{
    // Nullary constructors have the same contextual type with or
    // without parentheses, including recursive Option payloads.
    let which=variant(expected,name)?;
    if slot(expected,which)?.is_some(){
     return fail("payload-bearing enum constructor requires an argument");
    }
    let dest=self.reg(expected.clone())?;
    self.op(Op::Make{dest,variant:which,payload:None})?;
    Ok(dest)
   }
   Expr::Variable(name)=>{
    let r=*self.locals.get(name).ok_or_else(||
     Error(format!("unknown nested native local {name}"))
    )?;
    if self.kind(r)?!=expected{
     return fail(format!("nested native local {name} has wrong type"));
    }
    Ok(r)
   }
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return fail("nested native call needs a statically known function name");
    };
    if celc_parser::is_diverging_exception_intrinsic(name){
     self.emit_diverging_exception_call(name,arguments)?;
     self.saw_diverging_expr=true;
     return self.reg(expected.clone());
    }
    use celc_parser::list_patterns::{MATCH_INDEXED_ITEM,MATCH_INDEXED_TAIL};
    match (name.as_str(),arguments.as_slice()){
     ("nif_call",[Expr::String(mod_name),Expr::String(func_name),rest @ ..])=>{
      let mut lowered=Vec::with_capacity(rest.len());
      for arg in rest{
       let kind=self.infer(arg)?;
       lowered.push(self.expr(arg,&kind)?);
      }
      let dest=self.reg(expected.clone())?;
      let callee=format!("__cel_nif__{mod_name}__{func_name}");
      self.op(Op::Call{dest,name:callee,args:lowered})?;
      return Ok(dest);
     }
     (MATCH_INDEXED_ITEM|MATCH_INDEXED_TAIL,[value,position])=>{
      let kind=self.infer(value)?;
      let source=self.expr(value,&kind)?;
      let start=self.index_expr(position)?;
      let dest=self.reg(expected.clone())?;
      if name==MATCH_INDEXED_ITEM{
       self.op(Op::Index{dest,source,index:start})?;
      }else{
       let end=self.length(source)?;
       self.op(Op::Slice{dest,source,start,end})?;
      }
      return Ok(dest);
     }
     (celc_parser::list_patterns::VARIANT_PROBE,[argument])=>{
      return self.expr(argument,expected);
     }
     (celc_parser::list_patterns::MATCH_UNWRAP,arguments)=>{
      let (argument,name)=celc_parser::list_patterns::unwrap_arguments(arguments)
       .ok_or_else(||Error("invalid pattern extraction arguments".into()))?;
      let kind=self.infer(argument)?;
      let variant=payload_variant(&kind,name)?;
      let source=self.expr(argument,&kind)?;
      let dest=self.reg(expected.clone())?;
      self.op(Op::Extract{dest,source,variant})?;
      return Ok(dest);
     }
     ("map_new",[])=>{
      expected.map_parts().map_err(|e|Error(e.0))?;let dest=self.reg(expected.clone())?;self.op(Op::MapNew{dest})?;return Ok(dest);
     }
     ("binary_new",[]) if *expected==ValueShape::Binary=>{
      let dest=self.reg(ValueShape::Binary)?;self.op(Op::BinaryNew{dest})?;return Ok(dest);
     }
     ("map_remove",_)=>{
      let result=self.collection_mutation(name,arguments)?.ok_or_else(||Error("map_remove result missing".into()))?;
      if self.kind(result)?!=expected{return fail("map_remove has wrong Option payload type");}
      return Ok(result);
     }
     ("map_is_empty",[value]) if *expected==ValueShape::Bool=>{
      let shape=self.infer(value)?;shape.map_parts().map_err(|e|Error(e.0))?;
      let source=self.expr(value,&shape)?;let length=self.length(source)?;
      let zero=self.expr(&Expr::Integer(0),&ValueShape::U64)?;let dest=self.reg(ValueShape::Bool)?;
      self.op(Op::Equal{dest,left:length,right:zero})?;return Ok(dest);
     }
     ("binary_concat",[left,right]) if *expected==ValueShape::Binary=>{
      let left=self.expr(left,&ValueShape::Binary)?;let right=self.expr(right,&ValueShape::Binary)?;
      let dest=self.reg(ValueShape::Binary)?;self.op(Op::BinaryConcat{dest,left,right})?;return Ok(dest);
     }
     ("binary_slice",[value,start,end]) if *expected==ValueShape::Binary=>{
      let source=self.expr(value,&ValueShape::Binary)?;
      let start=self.index_expr(start)?;let end=self.index_expr(end)?;let dest=self.reg(ValueShape::Binary)?;
      self.op(Op::Slice{dest,source,start,end})?;return Ok(dest);
     }
     ("map_at",[value,index])=>{
      let source_kind=self.infer(value)?;
      let (k_ref,v_ref)=source_kind.map_parts().map_err(|e|Error(e.0))?;
      let k_kind=k_ref.clone();let v_kind=v_ref.clone();
      let tuple_kind=ValueShape::Struct{
       name:celc_parser::TUPLE_TYPE.into(),
       fields:vec![
        (celc_parser::tuple_field(2,0),k_kind.clone()),
        (celc_parser::tuple_field(2,1),v_kind.clone()),
       ],
      };
      if &tuple_kind!=expected{return fail("Map entry index has wrong result type");}
      let entry_kind=source_kind.sequence_element().map_err(|e|Error(e.0))?.clone();
      let source=self.expr(value,&source_kind)?;let index=self.index_expr(index)?;
      let raw_entry=self.reg(entry_kind)?;self.op(Op::Index{dest:raw_entry,source,index})?;
      let k_reg=self.reg(k_kind)?;self.op(Op::Field{dest:k_reg,source:raw_entry,index:0})?;
      let v_reg=self.reg(v_kind)?;self.op(Op::Field{dest:v_reg,source:raw_entry,index:1})?;
      let dest=self.reg(tuple_kind)?;self.op(Op::Record{dest,fields:vec![k_reg,v_reg]})?;
      return Ok(dest);
     }
     ("map_get"|"map_has",[value,key])=>{
      let source_kind=self.infer(value)?;let (key_kind,value_kind)=source_kind.map_parts().map_err(|e|Error(e.0))?;
      let option=ValueShape::Option(Box::new(value_kind.clone()));
      let result=if name=="map_has"{ValueShape::Bool}else{option.clone()};
      if &result!=expected{return fail("Map query has wrong result type");}
      let source=self.expr(value,&source_kind)?;let key=self.expr(key,key_kind)?;
      let dest=self.reg(option)?;self.op(Op::MapGet{dest,source,key})?;
      if name=="map_get"{return Ok(dest);}
      let found=self.reg(ValueShape::Bool)?;self.op(Op::Test{dest:found,source:dest,variant:SumVariant::Some})?;return Ok(found);
     }
     ("map_put"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear",_)=>return fail("void collection mutation cannot be used as a value"),
     ("clone",[value])=>{
      let source=self.expr(value,expected)?;let dest=self.reg(expected.clone())?;
      self.op(Op::Clone{dest,source})?;return Ok(dest);
     }
     ("vec_new",[])|("vec_with_capacity",[_])=>{
      vector_element(expected)?;
      let capacity=if arguments.is_empty(){self.expr(&Expr::Integer(0),&ValueShape::U64)?}
       else{self.index_expr(&arguments[0])?};
      let dest=self.reg(expected.clone())?;self.op(Op::VecNew{dest,capacity})?;return Ok(dest);
     }
     ("vec_from",[value])=>{
      if let Expr::Array(items)=value{
       let element=vector_element(expected)?.clone();
       let cap=self.expr(&Expr::UnsignedInteger(items.len() as u64),&ValueShape::U64)?;
       let mut cur=self.reg(expected.clone())?;
       self.op(Op::VecNew{dest:cur,capacity:cap})?;
       for item in items{
        let elem_reg=self.expr(item,&element)?;
        let next=self.reg(expected.clone())?;
        self.op(Op::VecPush{dest:next,source:cur,value:elem_reg})?;
        cur=next;
       }
       return Ok(cur);
      }
      let source_kind=self.infer(value)?;
      if !matches!(source_kind,ValueShape::Array(_,_)|ValueShape::Slice(_)){
       return fail("vec_from requires an array or slice");
      }
      let element=vector_element(expected)?;
      if source_kind.sequence_element().map_err(|e|Error(e.0))?!=element{
       return fail("vec_from element type differs from the expected Vec type");
      }
      let source=self.expr(value,&source_kind)?;let dest=self.reg(expected.clone())?;
      self.op(Op::VecFrom{dest,source})?;return Ok(dest);
     }
     ("vec_clone",[value])=>{
      vector_element(expected)?;let source=self.expr(value,expected)?;
      let dest=self.reg(expected.clone())?;self.op(Op::VecClone{dest,source})?;return Ok(dest);
     }
     ("vec_capacity",[value]) if *expected==ValueShape::U64=>{
      let source_kind=self.infer(value)?;vector_element(&source_kind)?;
      let source=self.expr(value,&source_kind)?;let dest=self.reg(ValueShape::U64)?;
      self.op(Op::Capacity{dest,source})?;return Ok(dest);
     }
     ("vec_is_empty",[value]) if *expected==ValueShape::Bool=>{
      let kind=self.infer(value)?;vector_element(&kind)?;
      let source=self.expr(value,&kind)?;let length=self.length(source)?;
      let zero=self.expr(&Expr::Integer(0),&ValueShape::U64)?;
      let dest=self.reg(ValueShape::Bool)?;self.op(Op::Equal{dest,left:length,right:zero})?;return Ok(dest);
     }
     ("vec_pop"|"vec_remove",_)=>{
      let actual=self.infer(expr)?;
      if &actual!=expected{return fail("Vec mutation result differs from expected type");}
      return self.vector_mutation(name,arguments)?.ok_or_else(||Error("Vec mutation has no result".into()));
     }
     ("vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_extend"|"vec_truncate"|
       "vec_reverse"|"vec_swap",_)=>
      return fail("void Vec mutation cannot be used as a value"),
     ("str_remove_range",_)=>{
      if *expected!=ValueShape::HeapText{return fail("str_remove_range returns String");}
      return self.text_mutation(name,arguments)?.ok_or_else(||Error("String mutation has no result".into()));
     }
     ("str_push"|"str_insert"|"str_replace_range"|"str_truncate"|"str_clear",_)=>
      return fail("void String mutation cannot be used as a value"),
     ("str_contains"|"str_starts_with"|"str_ends_with"|"str_find",[value,needle])=>{
      let query=match name.as_str(){
       "str_contains"=>TextQuery::Contains,"str_starts_with"=>TextQuery::StartsWith,
       "str_ends_with"=>TextQuery::EndsWith,"str_find"=>TextQuery::Find,
       _=>return fail("unknown String query"),
      };
      let result=if query==TextQuery::Find{ValueShape::Option(Box::new(ValueShape::U64))}else{ValueShape::Bool};
      if &result!=expected{return fail("String query has wrong result type");}
      let source=self.expr(value,&ValueShape::HeapText)?;let needle=self.expr(needle,&ValueShape::HeapText)?;
      let dest=self.reg(result)?;self.op(Op::TextQuery{dest,source,needle,query})?;return Ok(dest);
     }
     ("str_is_empty",[value]) if *expected==ValueShape::Bool=>{
      let source=self.expr(value,&ValueShape::HeapText)?;let length=self.length(source)?;
      let zero=self.expr(&Expr::Integer(0),&ValueShape::U64)?;
      let dest=self.reg(ValueShape::Bool)?;self.op(Op::Equal{dest,left:length,right:zero})?;return Ok(dest);
     }
     ("len"|"str_len",[value]) if *expected==ValueShape::U64=>{
      if name=="len"{
       let mut inner=value;
       while let Expr::Group(g)=inner{inner=g;}
       if let Expr::Comprehension{output:ComprehensionOutput::List(elem),qualifiers}=inner{
        return self.len_comprehension(elem,qualifiers);
       }
      }
      let kind=self.infer(value)?;
      if name=="str_len" && !matches!(kind,ValueShape::Text|ValueShape::HeapText){return fail("str_len requires String");}
      let source=self.expr(value,&kind)?;return self.length(source);
     }
     ("str_eq",[left,right]) if *expected==ValueShape::Bool=>{
      let text=self.infer(left)?;
      if !matches!(text,ValueShape::Text|ValueShape::HeapText){return fail("str_eq requires String inputs");}
      let left=self.expr(left,&text)?;let right=self.expr(right,&text)?;
      let dest=self.reg(ValueShape::Bool)?;self.op(Op::Equal{dest,left,right})?;return Ok(dest);
     }
     ("str_concat",[left,right]) if matches!(expected,ValueShape::Text|ValueShape::HeapText)=>{
      let left=self.expr(left,expected)?;let right=self.expr(right,expected)?;
      let dest=self.reg(expected.clone())?;self.op(Op::TextConcat{dest,left,right})?;return Ok(dest);
     }
     ("str_clone",[value]) if matches!(expected,ValueShape::Text|ValueShape::HeapText)=>{
      let source=self.expr(value,expected)?;let dest=self.reg(expected.clone())?;
      self.op(Op::TextClone{dest,source})?;return Ok(dest);
     }
     ("str_slice",[source,start,end])=>return self.slicing(source,Some(start),Some(end),expected),
     _=>{}
    }
    if matches!(name.as_str(),"Some"|"None"|"Ok"|"Err")||name.contains("::")&&!crate::codecs::is_builtin(name)&&name!=STACKTRACE&&name!=CODE_APPLY{
     let which=variant(expected,name)?;
     let child=slot(expected,which)?;
     if child.is_some()!= (arguments.len()==1){
      return fail("nested native constructor payload arity mismatch");
     }
     let payload=match (child,arguments.as_slice()){
      (Some(child),[expr])=>Some(self.expr(expr,&child)?),
      (None,[])=>None,
      _=>return fail("invalid nested native constructor"),
     };
     let dest=self.reg(expected.clone())?;
     self.op(Op::Make{dest,variant:which,payload})?;
     return Ok(dest);
    }
    let sig=self.all.get(name).ok_or_else(||
     Error(format!("unknown nested native function {name}"))
    )?.clone();
    let result=sig.result.ok_or_else(||
     Error("void native function cannot be used as an expression".into())
    )?;
    if &result!=expected||sig.parameters.len()!=arguments.len(){
     return fail(format!("nested native call type/arity mismatch: {name}"));
    }
    let args=arguments.iter().zip(&sig.parameters).map(|(e,k)|
     self.expr(e,k)
    ).collect::<Result<Vec<_>>>()?;
    let dest=self.reg(result)?;
    self.op(Op::Call{dest,name:name.clone(),args})?;
    Ok(dest)
   }
   _=>fail("unsupported dynamic nested expression in this native profile"),
  }
 }
 fn positive_literal(expr:&Expr)->bool{
  match expr{
   Expr::Integer(n)=>*n>=0,
   Expr::Group(inner)=>Self::positive_literal(inner),
   _=>false,
  }
 }
 /// Infer the concrete operand family without silently converting
 /// a variable's i64 into u64. Only nonnegative literal constants
 /// may accept the other operand's u64 type.
 fn numeric_kind(&self,left:&Expr,right:&Expr)->Result<ValueShape>{
  let left_kind=self.infer(left);
  let right_kind=self.infer(right);
  let chosen=Self::operand_kind(left,left_kind.ok(),right_kind.ok()).ok_or_else(||Error("cannot infer numeric operands".into()))?;
  if !chosen.is_numeric(){
   return fail("numeric expression requires a numeric type");
  }
  Ok(chosen)
 }
 fn operand_kind(left:&Expr,lhs:Option<ValueShape>,rhs:Option<ValueShape>)->Option<ValueShape>{
  if Self::positive_literal(left)&&matches!(rhs,Some(ValueShape::U64))||matches!(rhs,Some(ValueShape::Narrow(_)))&&integer_literal(left).is_some()||
   matches!(rhs,Some(ValueShape::Wide(_)))&&celc_parser::wide::is_literal(left)||
   matches!(rhs,Some(ValueShape::Float(_)))&&celc_parser::float::is_literal_expression(left){
   rhs.or(lhs)
  }else{lhs.or(rhs)}
 }
 fn infer(&self,expr:&Expr)->Result<ValueShape>{
  match expr{
   Expr::Case{scrutinee,arms}=>{
    let source=self.case_source_kind(scrutinee,arms,None)?;
    for arm in arms{
     let Some((Statement::Expr(value),prefix))=arm.body.split_last() else{continue;};
     let mut scope=self.comprehension_scope(&[])?;
     if let Pattern::Variant{name,binding:Some(binding)}=&arm.pattern{
      if binding!="_"{
       let child=slot(&source,variant(&source,name)?)?.ok_or_else(||Error("case pattern has no payload".into()))?;
       let reg=scope.reg(child)?;
       scope.locals.insert(binding.clone(),reg);
      }
     }
     for statement in prefix{
      if let Statement::Let{name,ty,value}=statement{
       let kind=match ty{Some(ty)=>cached_shape(self.shape_cache,ty,self.defs)?,None=>scope.infer(value)?};
       let reg=scope.reg(kind)?;
       scope.locals.insert(name.clone(),reg);
      }
     }
     if let Ok(inferred)=scope.infer(value){
      return Ok(inferred);
     }
    }
    fail("case has no branch with a value")
   }
   Expr::Try(t)=>{
    if let Some((s,of_e))=&t.of_matcher{
     let bt=self.infer_try_body_shape(&t.body)?;
     let mut of_scope=self.comprehension_scope(&[])?;
     let reg=of_scope.reg(bt)?;
     of_scope.locals.insert(s.clone(),reg);
     if let Ok(inferred)=of_scope.infer(of_e){
      return Ok(inferred);
     }
    }else if let Ok(bt)=self.infer_try_body_shape(&t.body){
     return Ok(bt);
    }
    if let Some((s,ht,catch_e))=&t.catch_matcher{
     let mut c_scope=self.comprehension_scope(&[])?;
     let tup_shape=Self::catch_tuple_shape(*ht);
     let reg=c_scope.reg(tup_shape)?;
     c_scope.locals.insert(s.clone(),reg);
     if let Ok(inferred)=c_scope.infer(catch_e){
      return Ok(inferred);
     }
    }
    fail("try expression has no value-producing branch")
   }
   Expr::Typed{..}=>fail("unexpanded nominal specialization in MIR"),
   Expr::Group(inner)=>self.infer(inner),
   Expr::Unary{operator,operand}=>match operator.as_str(){
    op if celc_parser::list_patterns::pack_word_endian(op).is_some()=>Ok(ValueShape::Binary),
    op if celc_parser::list_patterns::is_to_u64_bits(op)=>Ok(ValueShape::U64),
    "try"=>match self.try_input_shape(operand,None)?{
     ValueShape::Option(value)|ValueShape::Result(value,_)=>Ok(*value),
     _=>fail("? requires an Option/Result operand"),
    },
    "!"=>Ok(ValueShape::Bool),
    "bnot"=>self.infer(operand),
    "-"=>match celc_parser::wide::inferred_kind(expr){
     Some(kind)=>Ok(ValueShape::Wide(kind)),
     None=>self.infer(operand),
    },
    other=>{
     if let Some(target)=celc_parser::narrow::typed_int_literal_target(other){
      fixed_int_shape(target)
     }else if let Some(target)=celc_parser::narrow::checked_cast_target(other){
      Ok(ValueShape::Option(Box::new(fixed_int_shape(target)?)))
     }else{
      fail("cannot infer nested unary expression")
     }
    }
   },
   Expr::Binary{operator,left,right}=>match operator.as_str(){
    "=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="|"&&"|"||"=>
     Ok(ValueShape::Bool),
    "+" if matches!(self.infer(left),Ok(ValueShape::Text|ValueShape::HeapText))=>self.infer(left),
    "+"|"-"|"*"|"/"|"%"|"band"|"bor"|"bxor"|"bsl"|"bsr"=>self.numeric_kind(left,right),
    _=>fail("cannot infer nested binary expression type"),
   },
   Expr::Integer(_)=>Ok(ValueShape::I64),
   Expr::UnsignedInteger(_)=>Ok(ValueShape::U64),
   Expr::Float(_)=>Ok(ValueShape::Float(celc_parser::float::FloatKind::F64)),
   Expr::WideInteger(_)=>Ok(ValueShape::Wide(celc_parser::wide::WideInt::U128)),
   Expr::Char(_)=>Ok(ValueShape::Char),
   Expr::Boolean(_)=>Ok(ValueShape::Bool),
   Expr::String(_)=>Ok(ValueShape::HeapText),
   Expr::Atom(_)=>Ok(ValueShape::Atom),
   Expr::Array(elements)=>{
    let first=elements.first().ok_or_else(||Error("empty array requires an explicit element type".into()))?;
    let child=self.infer(first)?;
    if child.is_copy_value(){
     Ok(ValueShape::Array(Box::new(child),elements.len()))
    }else{
     Ok(ValueShape::Vector(Box::new(child)))
    }
   }
   Expr::MapLiteral(pairs)=>{
    let (key,value)=pairs.first().ok_or_else(||Error("empty Map requires an expected Map<K,V> type".into()))?;
    let kind=Self::map_kind(self.infer(key)?,self.infer(value)?);kind.layout().map_err(|e|Error(e.0))?;Ok(kind)
   }
   Expr::BinaryLiteral(_)=>Ok(ValueShape::Binary),
   Expr::Comprehension{output,qualifiers}=>{
    let scope=self.comprehension_scope(qualifiers)?;
    let kind=match output{
     ComprehensionOutput::List(value)=>ValueShape::Vector(Box::new(scope.infer(value)?)),
     ComprehensionOutput::Map{key,value}=>Self::map_kind(scope.infer(key)?,scope.infer(value)?),
     ComprehensionOutput::Binary(_)=>ValueShape::Binary,
    };
    kind.layout().map_err(|e|Error(e.0))?;Ok(kind)
   }
   Expr::Index{base,..}=>self.infer(base)?.sequence_element().cloned().map_err(|e|Error(e.0)),
   Expr::Slice{base,..}=>match self.infer(base)?{
    ValueShape::Map(_)=>fail("Map slicing is not supported"),
    ValueShape::Binary=>Ok(ValueShape::Binary),
    ValueShape::Text=>Ok(ValueShape::Text),
    ValueShape::HeapText=>Ok(ValueShape::HeapText),
    ValueShape::Vector(element)=>Ok(ValueShape::Vector(element)),
    kind=>Ok(ValueShape::Slice(Box::new(kind.sequence_element().map_err(|e|Error(e.0))?.clone()))),
   },
   Expr::Record{name,fields} if name==celc_parser::TUPLE_TYPE=>
    Ok(ValueShape::tuple(fields.iter().map(|(_,value)|self.infer(value)).collect::<Result<Vec<_>>>()?)),
   Expr::Record{name,..}=>self.named_shape(name),
   Expr::Field{base,name}=>Self::field(&self.infer(base)?,name)
    .map(|(_,kind)|kind),
   Expr::Variable(name) if name.contains("::")=>{
    let (owner,_)=name.rsplit_once("::").ok_or_else(||
     Error("enum constructor requires a qualified name".into())
    )?;
    let kind=self.named_shape(owner)?;
    variant(&kind,name)?;
    Ok(kind)
   }
   Expr::Variable(name)=>{
    let r=self.locals.get(name).ok_or_else(||
     Error(format!("unknown nested native local {name}"))
    )?;
    Ok(self.kind(*r)?.clone())
   }
   Expr::Call{callee,arguments}=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return fail("native nested indirect calls are unsupported");
    };
    if celc_parser::is_diverging_exception_intrinsic(name){
     return fail("diverging exception expression has no intrinsic type");
    }
    match name.as_str(){
     celc_parser::list_patterns::MATCH_INDEXED_ITEM|celc_parser::list_patterns::MATCH_INDEXED_TAIL=>{
      let [value,_]=arguments.as_slice()else{return fail("invalid indexed pattern extraction arguments");};
      let kind=self.infer(value)?;
      if name==celc_parser::list_patterns::MATCH_INDEXED_ITEM{
       return kind.sequence_element().cloned().map_err(|error|Error(error.0));
      }
      return Ok(match kind{
       ValueShape::Array(element,_)=>ValueShape::Slice(element),
       ValueShape::Slice(_)|ValueShape::Binary|ValueShape::Vector(_)=>kind,
       _=>return fail("indexed pattern tail requires Array, Vec, Slice or Binary"),
      });
     }
     celc_parser::list_patterns::VARIANT_PROBE=>{
      let [argument]=arguments.as_slice() else { return fail("variant probe requires one argument"); };
      return self.infer(argument);
     }
     celc_parser::list_patterns::MATCH_UNWRAP=>{
      let (argument,name)=celc_parser::list_patterns::unwrap_arguments(arguments)
       .ok_or_else(||Error("invalid pattern extraction arguments".into()))?;
      let kind=self.infer(argument)?;
      return slot(&kind,payload_variant(&kind,name)?)?.ok_or_else(||Error("pattern variant has no payload".into()));
     }
     "map_new"=>return fail("Map construction requires an expected Map<K,V> type"),
     "binary_new"=>{
      if !arguments.is_empty(){return fail("binary_new requires no arguments");}return Ok(ValueShape::Binary);
     }
     "map_at"=>{
      if arguments.len()!=2{return fail("map_at requires two arguments");}
      let source=self.infer(&arguments[0])?;
      let (k,v)=source.map_parts().map_err(|e|Error(e.0))?;
      return Ok(ValueShape::Struct{
       name:celc_parser::TUPLE_TYPE.into(),
       fields:vec![
        (celc_parser::tuple_field(2,0),k.clone()),
        (celc_parser::tuple_field(2,1),v.clone()),
       ],
      });
     }
     "map_get"|"map_has"|"map_remove"=>{
      if arguments.len()!=2{return fail(format!("{name} requires two arguments"));}
      let source=self.infer(&arguments[0])?;let (_,value)=source.map_parts().map_err(|e|Error(e.0))?;
      return Ok(if name=="map_has"{ValueShape::Bool}else{ValueShape::Option(Box::new(value.clone()))});
     }
     "map_is_empty"=>{
      if arguments.len()!=1{return fail("map_is_empty requires one argument");}
      self.infer(&arguments[0])?.map_parts().map_err(|e|Error(e.0))?;return Ok(ValueShape::Bool);
     }
     "binary_concat"|"binary_slice"=>{
      let arity=if name=="binary_concat"{2}else{3};
      if arguments.len()!=arity{return fail(format!("{name} requires {arity} arguments"));}
      if self.infer(&arguments[0])?!=ValueShape::Binary{return fail("Binary operation requires Binary");}
      return Ok(ValueShape::Binary);
     }
     "len"|"str_len"|"vec_capacity"=>return Ok(ValueShape::U64),
     "str_eq"=>return Ok(ValueShape::Bool),
     "vec_is_empty"=>{
      let [value]=arguments.as_slice() else{return fail("vec_is_empty requires one argument");};
      vector_element(&self.infer(value)?)?;return Ok(ValueShape::Bool);
     }
     "str_concat"|"str_slice"|"str_clone"=>return Ok(ValueShape::HeapText),
     "str_remove_range"=>{
      if arguments.len()!=3{return fail("str_remove_range requires three arguments");}
      if self.local_place_kind(&arguments[0])?!=ValueShape::HeapText{
       return fail("String mutation requires a String place");
      }
      return Ok(ValueShape::HeapText);
     }
     "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"=>{
      if arguments.len()!=2{return fail(format!("{name} requires two arguments"));}
      return Ok(if name=="str_find"{ValueShape::Option(Box::new(ValueShape::U64))}else{ValueShape::Bool});
     }
     "str_is_empty"=>{
      if arguments.len()!=1{return fail("str_is_empty requires one argument");}
      return Ok(ValueShape::Bool);
     }
     "clone"=>{
      let [value]=arguments.as_slice() else{return fail("clone requires one argument");};
      return self.infer(value);
     }
     "vec_new"|"vec_with_capacity"=>return fail("Vec construction needs an explicit expected Vec<T> type"),
     "vec_from"=>{
      let [value]=arguments.as_slice() else{return fail("vec_from requires one argument");};
      if let Expr::Array(items)=value{
       let Some(first)=items.first() else{return fail("empty vec_from([]) needs an explicit expected Vec<T> type");};
       let elem=self.infer(first)?;
       let result=ValueShape::Vector(Box::new(elem));
       vector_element(&result)?;return Ok(result);
      }
      let source=self.infer(value)?;
      if !matches!(source,ValueShape::Array(_,_)|ValueShape::Slice(_)){return fail("vec_from requires an array or slice");}
      let result=ValueShape::Vector(Box::new(source.sequence_element().map_err(|e|Error(e.0))?.clone()));
      vector_element(&result)?;return Ok(result);
     }
     "vec_clone"=>{
      let [value]=arguments.as_slice() else{return fail("vec_clone requires one argument");};
      let result=self.infer(value)?;vector_element(&result)?;return Ok(result);
     }
     "vec_pop"|"vec_remove"=>{
      let arity=if name=="vec_pop"{1}else{2};
      if arguments.len()!=arity{return fail(format!("{name} requires {arity} arguments"));}
      let kind=self.local_place_kind(&arguments[0])?;let element=vector_element(&kind)?.clone();
      return Ok(if name=="vec_pop"{ValueShape::Option(Box::new(element))}else{element});
     }
     _=>{}
    }
    if crate::codecs::is_builtin(name){return self.all.get(name).and_then(|signature|signature.result.clone()).ok_or_else(||Error("missing value intrinsic".into()));}
    if let Some((owner,_))=name.rsplit_once("::"){
     let kind=self.named_shape(owner)?;
     variant(&kind,name)?;
     return Ok(kind);
    }
    self.all.get(name).and_then(|s|s.result.clone()).ok_or_else(||
     Error(format!("cannot infer nested constructor or void function {name}"))
    )
   }
  }
 }
 fn match_condition(&mut self,source:Reg,pattern:&Pattern)->Result<Option<Reg>>{
  let source_kind=self.kind(source)?.clone();
  match pattern{
   Pattern::Wildcard=>Ok(None),
   Pattern::Atom(name) if source_kind==ValueShape::Atom=>{
    let probe=self.expr(&Expr::Atom(name.clone()),&source_kind)?;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest,left:source,right:probe})?;Ok(Some(dest))
   }
   Pattern::Variant{name,..}=>{
    let which=variant(&source_kind,name)?;
    slot(&source_kind,which)?;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Test{dest,source,variant:which})?;
    Ok(Some(dest))
   }
   Pattern::Bool(v) if source_kind==ValueShape::Bool=>{
    let probe=self.expr(&Expr::Boolean(*v),&source_kind)?;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest,left:source,right:probe})?;Ok(Some(dest))
   }
   Pattern::Integer(n) if source_kind==ValueShape::I64||
      (source_kind==ValueShape::U64&&*n>=0)||
      matches!(source_kind,ValueShape::Narrow(kind) if kind.contains(i128::from(*n)))=>{
    let probe=self.expr(&Expr::Integer(*n),&source_kind)?;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest,left:source,right:probe})?;Ok(Some(dest))
   }
   Pattern::UnsignedInteger(n) if source_kind==ValueShape::U64=>{
    let probe=self.expr(&Expr::UnsignedInteger(*n),&source_kind)?;
    let dest=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest,left:source,right:probe})?;Ok(Some(dest))
   }
   _=>fail("nested match pattern incompatible with scrutinee type"),
  }
 }
 fn match_statement(&mut self,scrutinee:&Expr,arms:&[MatchArm])->Result<()>{
  self.lower_match(scrutinee,arms,None,|lower,body|{lower.body(body)?;Ok(None)})?;
  Ok(())
 }
 fn case_source_kind(&self,scrutinee:&Expr,arms:&[MatchArm],result:Option<&ValueShape>)->Result<ValueShape>{
  if let Some(hint)=celc_parser::coalesce::constructor_hint(scrutinee,arms){
   let payload=match result{Some(kind)=>kind.clone(),None=>self.infer(hint)?};
   return Ok(ValueShape::Option(Box::new(payload)));
  }
  self.infer(scrutinee)
 }
 fn try_eval_const_expr(expr:&Expr,expected:&ValueShape)->Option<Value>{
  match (expr,expected){
   (Expr::Group(inner),_)=>Self::try_eval_const_expr(inner,expected),
   (Expr::Unary{operator,operand},_) if celc_parser::narrow::typed_int_literal_target(operator).is_some()=>{
    let shape=fixed_int_shape(celc_parser::narrow::typed_int_literal_target(operator)?).ok()?;
    (&shape==expected).then(||Self::try_eval_const_expr(operand,expected))?
   }
   (Expr::Integer(n),ValueShape::I64)=>Some(Value::I64(*n)),
   (Expr::Integer(n),ValueShape::U64) if *n>=0=>Some(Value::U64(*n as u64)),
   (Expr::Integer(n),ValueShape::Narrow(kind))=>narrow_literal(*kind,i128::from(*n)),
   (Expr::UnsignedInteger(n),ValueShape::U64)=>Some(Value::U64(*n)),
   (Expr::Unary{operator,operand},ValueShape::I64) if operator=="-"=>{
    let Value::I64(n)=Self::try_eval_const_expr(operand,expected)? else{return None;};
    Some(Value::I64(n.checked_neg()?))
   }
   (Expr::Boolean(b),ValueShape::Bool)=>Some(Value::Bool(*b)),
   (Expr::Char(c),ValueShape::Char)=>Some(Value::Char(*c)),
   (Expr::String(s),ValueShape::Text|ValueShape::HeapText)=>Some(Value::Text(s.clone())),
   (Expr::Atom(a),ValueShape::Atom)=>Value::atom(a).ok(),
   (Expr::Variable(name),ValueShape::Option(_)) if name=="None"=>Some(Value::None),
   (Expr::Call{callee,arguments},ValueShape::Option(inner))=>{
    let Expr::Variable(name)=callee.as_ref() else{return None;};
    if name=="Some"&&arguments.len()==1{
     return Some(Value::Some(Box::new(Self::try_eval_const_expr(&arguments[0],inner)?)));
    }
    None
   }
   (Expr::Call{callee,arguments},ValueShape::Result(ok,err))=>{
    let Expr::Variable(name)=callee.as_ref() else{return None;};
    if name=="Ok"&&arguments.len()==1{
     return Some(Value::Ok(Box::new(Self::try_eval_const_expr(&arguments[0],ok)?)));
    }
    if name=="Err"&&arguments.len()==1{
     return Some(Value::Err(Box::new(Self::try_eval_const_expr(&arguments[0],err)?)));
    }
    None
   }
   (Expr::Record{name,fields},ValueShape::Struct{name:sname,fields:sfields}) if name==sname&&fields.len()==sfields.len()=>{
    let mut vals=Vec::with_capacity(sfields.len());
    for (fname,fshape) in sfields{
     let (_,fexpr)=fields.iter().find(|(n,_)|n==fname)?;
     vals.push(Self::try_eval_const_expr(fexpr,fshape)?);
    }
    Some(Value::Record(vals))
   }
   (Expr::Variable(vname),ValueShape::Enum{name:ename,variants})=>{
    let short=vname.strip_prefix(&format!("{ename}::"))?;
    let (tag,(_,payload))=variants.iter().enumerate().find(|(_, (n,_))|n==short)?;
    if payload.is_none(){Some(Value::Variant{tag:tag as u32,payload:None})}else{None}
   }
   (Expr::Call{callee,arguments},ValueShape::Enum{name:ename,variants}) if arguments.len()==1=>{
    let Expr::Variable(vname)=callee.as_ref() else{return None;};
    let short=vname.strip_prefix(&format!("{ename}::"))?;
    let (tag,(_,payload))=variants.iter().enumerate().find(|(_, (n,_))|n==short)?;
    let pshape=payload.as_ref()?;
    Some(Value::Variant{tag:tag as u32,payload:Some(Box::new(Self::try_eval_const_expr(&arguments[0],pshape)?))})
   }
   _=>None,
  }
 }
 fn try_eval_const_arm(body:&[Statement],expected:&ValueShape)->Option<(Value,bool)>{
  let [stmt]=body else{return None;};
  match stmt{
   Statement::Return(Some(expr))=>Some((Self::try_eval_const_expr(expr,expected)?,true)),
   Statement::Expr(expr)=>Some((Self::try_eval_const_expr(expr,expected)?,false)),
   _=>None,
  }
 }
 fn int_pattern_key(pattern:&Pattern)->Option<i128>{
  match pattern{
   Pattern::Integer(n)=>Some(i128::from(*n)),
   Pattern::UnsignedInteger(n)=>Some(i128::from(*n)),
   _=>None,
  }
 }
 fn int_key_probe(&mut self,key:i128,source_kind:&ValueShape)->Result<Reg>{
  if *source_kind==ValueShape::U64{
   self.expr(&Expr::UnsignedInteger(key as u64),source_kind)
  }else{
   self.expr(&Expr::Integer(key as i64),source_kind)
  }
 }
 /// Emit a balanced binary search tree for sorted integer match arms.
 /// Turns O(N) linear chains into O(log2 N) lookups and shallow CFGs,
 /// critical for large Erlang-style config-as-code tables (e.g. 10,000+ clauses).
 fn emit_int_bst(&mut self,source:Reg,source_kind:&ValueShape,entries:&[(i128,Block)],default_block:Block)->Result<()>{
  match entries{
   []=>{
    self.exit(Exit::Jump(default_block))?;
    Ok(())
   }
   [(key,target)]=>{
    let probe=self.int_key_probe(*key,source_kind)?;
    let eq=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest:eq,left:source,right:probe})?;
    self.exit(Exit::Branch{condition:eq,yes:*target,no:default_block})?;
    Ok(())
   }
   [(k0,t0),(k1,t1)]=>{
    let p0=self.int_key_probe(*k0,source_kind)?;
    let eq0=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest:eq0,left:source,right:p0})?;
    let check1=self.block()?;
    self.exit(Exit::Branch{condition:eq0,yes:*t0,no:check1})?;
    self.current=check1;
    let p1=self.int_key_probe(*k1,source_kind)?;
    let eq1=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest:eq1,left:source,right:p1})?;
    self.exit(Exit::Branch{condition:eq1,yes:*t1,no:default_block})?;
    Ok(())
   }
   _=>{
    let mid=entries.len()/2;
    let (pivot_key,pivot_target)=entries[mid];
    let probe=self.int_key_probe(pivot_key,source_kind)?;
    let is_lt=self.reg(ValueShape::Bool)?;
    self.op(Op::Binary{dest:is_lt,op:Binary::Less,left:source,right:probe})?;
    let left_block=self.block()?;
    let ge_block=self.block()?;
    self.exit(Exit::Branch{condition:is_lt,yes:left_block,no:ge_block})?;

    self.current=ge_block;
    let is_eq=self.reg(ValueShape::Bool)?;
    self.op(Op::Equal{dest:is_eq,left:source,right:probe})?;
    let right_block=self.block()?;
    self.exit(Exit::Branch{condition:is_eq,yes:pivot_target,no:right_block})?;

    self.current=left_block;
    self.emit_int_bst(source,source_kind,&entries[..mid],default_block)?;
    self.current=right_block;
    self.emit_int_bst(source,source_kind,&entries[mid+1..],default_block)?;
    Ok(())
   }
  }
 }
 fn lower_match(
  &mut self,scrutinee:&Expr,arms:&[MatchArm],result:Option<&ValueShape>,
  mut branch:impl FnMut(&mut Self,&[Statement])->Result<Option<Reg>>,
 )->Result<Option<Reg>>{
  if let Some(body)=celc_parser::unconditional_block(scrutinee,arms){
   let mut outer=self.locals.clone();
   let value=branch(self,body)?;
   if self.blocks[self.current.0].exit.is_none(){
    for (name,reg) in &mut outer{
     if let Some(next)=self.locals.get(name){*reg = *next;}
    }
   }
   self.locals=outer;
   return Ok(value);
  }
  let source_kind=self.case_source_kind(scrutinee,arms,result)?;
  let source=self.expr(scrutinee,&source_kind)?;
  if arms.is_empty(){return fail("nested native match requires arms");}
  let mut tags=HashSet::new();
  let mut bools=HashSet::new();
  let mut integers=HashSet::new();
  let mut wide_integers=HashSet::new();
  let mut atoms=HashSet::new();
  let mut wildcard=false;
  for (i,arm) in arms.iter().enumerate(){
   match &arm.pattern{
    Pattern::Wildcard=>{
     if i+1!=arms.len(){return fail("nested wildcard must be final");}
     wildcard=true;
    }
    Pattern::Variant{name,binding}=>{
     let v=variant(&source_kind,name)?;
     let child=slot(&source_kind,v)?;
     if child.is_some()!=binding.is_some(){
      return fail("nested match binding arity mismatch");
     }
     let tag=source_kind.variant_slot(v).map_err(|e|Error(e.0))?.tag;
     if !tags.insert(tag){return fail("duplicate nested match variant");}
    }
    Pattern::Bool(b)=>{
     if source_kind!=ValueShape::Bool||!bools.insert(*b){
      return fail("invalid or duplicate nested bool pattern");
     }
    }
    Pattern::Atom(name)=>{
     if source_kind!=ValueShape::Atom||!atoms.insert(name){
      return fail("invalid or duplicate nested atom pattern");
     }
    }
    Pattern::Integer(n)=>{
     if !source_kind.is_integer()||
       matches!(&source_kind,ValueShape::U64|ValueShape::Wide(celc_parser::wide::WideInt::U128))&&*n<0||
       matches!(&source_kind,ValueShape::Narrow(kind) if !kind.contains(i128::from(*n)))||
       !integers.insert(*n)||
       matches!(&source_kind,ValueShape::U64|ValueShape::Wide(celc_parser::wide::WideInt::U128|celc_parser::wide::WideInt::I128))&&
        *n>=0&&wide_integers.contains(&(*n as u64)){
      return fail("invalid or duplicate nested signed integer pattern");
     }
    }
    Pattern::UnsignedInteger(n)=>{
     if !matches!(&source_kind,ValueShape::U64|ValueShape::Wide(celc_parser::wide::WideInt::U128|celc_parser::wide::WideInt::I128))||
       !wide_integers.insert(*n)||
       *n<=i64::MAX as u64&&integers.contains(&(*n as i64)){
      return fail("invalid or duplicate nested unsigned integer pattern");
     }
    }
   }
  }
  let exhaustive=match &source_kind{
   ValueShape::Option(_)|ValueShape::Result(_,_)=>tags.len()==2,
   ValueShape::Enum{variants,..}=>tags.len()==variants.len(),
   ValueShape::Bool=>bools.len()==2,
   ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_)|ValueShape::Float(_)|ValueShape::Char|ValueShape::Struct{..}|
   ValueShape::Text|ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>false,
  };
  if !exhaustive&&!wildcard{
   return fail("nonexhaustive nested match requires final wildcard");
  }
  if exhaustive&&wildcard{
   return fail("unreachable nested wildcard after exhaustive match");
  }
  let original=self.locals.clone();
  let mut after=None;
  let mut live=Vec::new();
  let mut results=Vec::new();
  let int_arm_count=arms.iter().filter(|a|Self::int_pattern_key(&a.pattern).is_some()).count();
  let atom_arm_count=arms.iter().filter(|a|matches!(a.pattern,Pattern::Atom(_))).count();
  // Tier A: O(1) read-only ConstTable for large pure-constant config-as-code tables
  // (dense integer array or sparse integer/atom hash map). Compiles to 1 basic block!
  let const_target_shape=result.or(self.signature.result.as_ref());
  // Tables need a portable value encoding in every supported backend.
  let can_try_const_table=const_target_shape.is_some_and(crate::const_table::portable_result)
   && ((matches!(&source_kind,ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_))
        && int_arm_count>=8 && int_arm_count+usize::from(wildcard)==arms.len())
       || (source_kind==ValueShape::Atom && atom_arm_count>=8 && atom_arm_count+usize::from(wildcard)==arms.len()));
  if can_try_const_table{
   let expected=const_target_shape.unwrap().clone();
   let mut all_const=true;
   let mut any_return=false;
   let mut all_return=true;
   let mut int_entries=Vec::new();
   let mut atom_entries=Vec::new();
   let mut default_val=None;
   for arm in arms{
    let Some((val,is_ret))=Self::try_eval_const_arm(&arm.body,&expected) else{
     all_const=false;break;
    };
    any_return|=is_ret;
    all_return&=is_ret;
    match &arm.pattern{
     Pattern::Wildcard=>{default_val=Some(val);}
     Pattern::Atom(a)=>{atom_entries.push((a.clone(),val));}
     other=>{
      if let Some(k)=Self::int_pattern_key(other){int_entries.push((k,val));}
      else{all_const=false;break;}
     }
    }
   }
   if all_const&&(all_return||!any_return){
    let table=if source_kind==ValueShape::Atom{
     crate::const_table::ConstTable::try_from_atom_entries(expected.clone(),atom_entries,default_val).map_err(|e|Error(e.to_string()))?
    }else{
     crate::const_table::ConstTable::from_int_entries(source_kind.clone(),expected.clone(),int_entries,default_val)
    };
    let (callee,table)=crate::const_table::register(table);
    self.const_tables.push((callee.clone(),table));
    let dest=self.reg(expected)?;
    self.op(Op::Call{dest,name:callee,args:vec![source]})?;
    if all_return {
     self.ret(Some(dest))?;
     return Ok(None);
    }
    return Ok(Some(dest));
   }
  }
  let use_int_bst=matches!(&source_kind,ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_))
   && int_arm_count>=8
   && int_arm_count + usize::from(wildcard) == arms.len();
  if use_int_bst{
   let default_block=self.block()?;
   let mut sorted=Vec::with_capacity(int_arm_count);
   let mut arm_blocks=Vec::with_capacity(arms.len());
   for arm in arms{
    if let Some(key)=Self::int_pattern_key(&arm.pattern){
     let b=self.block()?;
     sorted.push((key,b));
     arm_blocks.push((arm,b));
    }else{
     arm_blocks.push((arm,default_block));
    }
   }
   sorted.sort_unstable_by_key(|&(k,_)|k);
   self.emit_int_bst(source,&source_kind,&sorted,default_block)?;
   for (arm,body_block) in arm_blocks{
    self.current=body_block;
    self.locals=original.clone();
    let value=branch(self,&arm.body)?;
    if self.blocks[self.current.0].exit.is_none(){
     live.push((self.current,self.locals.clone()));
     if let Some(value)=value{results.push((self.current,value));}
    }
   }
   if !wildcard{
    self.current=default_block;
    self.locals=original.clone();
    self.exit(Exit::Trap)?;
   }
  }else{
  for arm in arms{
   let body_block=self.block()?;
   let alternative=match &arm.pattern{
    Pattern::Wildcard=>{
     self.exit(Exit::Jump(body_block))?;None
    }
    _=>{
     let cond=self.match_condition(source,&arm.pattern)?
      .ok_or_else(||Error("missing nested pattern condition".into()))?;
     let next=self.block()?;
     self.exit(Exit::Branch{condition:cond,yes:body_block,no:next})?;
     Some(next)
    }
   };
   self.current=body_block;
   self.locals=original.clone();
   if let Pattern::Variant{name,binding:Some(binding)}=&arm.pattern{
    if binding!="_"{
    let which=variant(&source_kind,name)?;
    let inner=slot(&source_kind,which)?.ok_or_else(||
     Error("nested variant has no bindable payload".into())
    )?;
    let dest=self.reg(inner)?;
    self.op(Op::Extract{dest,source,variant:which})?;
    if self.locals.insert(binding.clone(),dest).is_some(){
     return fail("nested match binding shadows an existing local");
    }
    }
   }
   let value=branch(self,&arm.body)?;
   if self.blocks[self.current.0].exit.is_none(){
    live.push((self.current,self.locals.clone()));
    if let Some(value)=value{results.push((self.current,value));}
   }
   after=alternative;
   if let Some(next)=after{
    self.current=next;
    self.locals=original.clone();
   }
  }
  if let Some(next)=after{
   self.current=next;
   self.locals=original.clone();
   self.exit(Exit::Trap)?;
  }
  }
  self.locals=original.clone();
  if !live.is_empty(){
   let join=self.block()?;
   for (tail,_) in &live{
    self.current= *tail;self.exit(Exit::Jump(join))?;
   }
   self.current=join;
   let mut names=original.keys().cloned().collect::<Vec<_>>();names.sort();
   for name in names{
    let sources=live.iter().map(|(tail,locals)|
     locals.get(&name).copied().map(|value|(*tail,value))
      .ok_or_else(||Error("missing live local at nested match join".into()))
    ).collect::<Result<Vec<_>>>()?;
    let first=sources[0].1;
    let value=if sources.iter().all(|(_,value)|*value==first){first}else{
     let kind=self.kind(first)?.clone();
     if sources.iter().any(|(_,value)|self.kind(*value).ok()!=Some(&kind)){
      return fail("nested match join has incompatible local types");
     }
     let dest=self.reg(kind)?;self.op(Op::Phi{dest,sources})?;dest
    };
    self.locals.insert(name,value);
   }
  }
  if let Some((_,first))=results.first().copied(){
   let kind=self.kind(first)?.clone();
   if results.len()!=live.len()||results.iter().any(|(_,reg)|self.kind(*reg).ok()!=Some(&kind)){
    return fail("case branches must produce compatible values");
   }
   if results.len()==1{return Ok(Some(first));}
   let dest=self.reg(kind)?;
   self.op(Op::Phi{dest,sources:results})?;
   return Ok(Some(dest));
  }
  Ok(None)
 }
 fn if_statement(&mut self,condition:&Expr,yes:&[Statement],no:&[Statement],tail:bool)
  ->Result<()>{
  let condition=self.expr(condition,&ValueShape::Bool)?;
  let y=self.block()?;let n=self.block()?;
  self.exit(Exit::Branch{condition,yes:y,no:n})?;
  let outer=self.locals.clone();
  self.current=y;self.locals=outer.clone();
  self.body_tail(yes,tail)?;
  let end_yes=self.current;
  let yes_open=self.blocks[end_yes.0].exit.is_none();
  let yes_locals=self.locals.clone();
  self.current=n;self.locals=outer.clone();
  self.body_tail(no,tail)?;
  let end_no=self.current;
  let no_open=self.blocks[end_no.0].exit.is_none();
  let no_locals=self.locals.clone();
  self.locals=outer.clone();
  if yes_open||no_open{
   let join=self.block()?;
   if yes_open{self.current=end_yes;self.exit(Exit::Jump(join))?;}
   if no_open{self.current=end_no;self.exit(Exit::Jump(join))?;}
   self.current=join;
   let mut names=outer.keys().cloned().collect::<Vec<_>>();
   names.sort();
   for name in names{
    let left=yes_locals.get(&name).copied().ok_or_else(||
     Error("missing live nested branch local".into())
    )?;
    let right=no_locals.get(&name).copied().ok_or_else(||
     Error("missing live nested branch local".into())
    )?;
    let chosen=match (yes_open,no_open){
     (true,false)=>left,(false,true)=>right,
     (true,true) if left==right=>left,
     (true,true)=>{
      let ty=self.kind(left)?.clone();
      if self.kind(right)?!=&ty{
       return fail("nested SSA join has incompatible local types");
      }
      let dest=self.reg(ty)?;
      self.op(Op::Phi{dest,sources:vec![(end_yes,left),(end_no,right)]})?;
      dest
     }
     (false,false)=>unreachable!(),
    };
    self.locals.insert(name,chosen);
   }
  }else{
   // No live successor: leave the current block terminated.
   self.current=end_no;
  }
  Ok(())
 }
 /// Loop-carried SSA values: the header owns one Phi for every local
 /// visible before the loop. All ordinary and explicit continue edges
 /// feed that Phi; normal condition-false and break edges merge at the
 /// after-loop block. Each edge uses its own actual CFG predecessor.
 fn loop_scalar_writes(condition:Option<&Expr>,body:&[Statement])->Option<HashSet<String>>{
  fn expr(e:&Expr)->bool{
   match e{
    Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Boolean(_)|Expr::Float(_)|Expr::Char(_)|Expr::Atom(_)|Expr::String(_)|Expr::Variable(_)=>true,
    Expr::Group(v)=>expr(v),
    Expr::Unary{operator,operand}=>(matches!(operator.as_str(),"-"|"!"|"bnot")||celc_parser::list_patterns::is_to_u64_bits(operator)||celc_parser::narrow::typed_int_literal_target(operator).is_some())&&expr(operand),
    Expr::Binary{operator,left,right}=>matches!(operator.as_str(),"+"|"-"|"*"|"/"|"%"|"=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="|"&&"|"||"|"band"|"bor"|"bxor"|"bsl"|"bsr")&&expr(left)&&expr(right),
    _=>false,
   }
  }
  fn stmts(body:&[Statement],writes:&mut HashSet<String>)->bool{
   body.iter().all(|s|match s{
    Statement::Expr(Expr::Binary{operator,left,right}) if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
     if let Expr::Variable(name)=left.as_ref(){
      writes.insert(name.clone());expr(right)
     }else{false}
    }
    Statement::Let{name,value,..}=>{writes.insert(name.clone());expr(value)}
    Statement::Expr(e)=>expr(e),
    Statement::Return(e)=>e.as_ref().is_none_or(expr),
    Statement::Block(b)=>stmts(b,writes),
    Statement::If{condition,then_body,else_body}=>expr(condition)&&stmts(then_body,writes)&&stmts(else_body,writes),
    Statement::Break|Statement::Continue=>true,
    _=>false,
   })
  }
  let mut writes=HashSet::new();
  if condition.is_none_or(expr)&&stmts(body,&mut writes){Some(writes)}else{None}
 }
 fn while_statement(&mut self,condition:&Expr,body:&[Statement])->Result<()>{
  let preheader=self.current;
  let outer=self.locals.clone();
  let header=self.block()?;
  self.exit(Exit::Jump(header))?;
  self.current=header;
  let mut names=outer.keys().cloned().collect::<Vec<_>>();
  names.sort();
  let mut header_phis=Vec::new();
  let writes=Self::loop_scalar_writes(Some(condition),body);
  for name in &names{
   let prior=outer[name];
   if self.kind(prior)?.is_copy_value()&&writes.as_ref().is_some_and(|set|!set.contains(name)){continue;}
   let dest=self.reg(self.kind(prior)?.clone())?;
   self.op(Op::Phi{dest,sources:vec![(preheader,prior)]})?;
   self.locals.insert(name.clone(),dest);
   header_phis.push((name.clone(),dest));
  }
  let cond=self.expr(condition,&ValueShape::Bool)?;
  let body_start=self.block()?;
  let after=self.block()?;
  self.exit(Exit::Branch{condition:cond,yes:body_start,no:after})?;
  let condition_end=self.current;
  let header_locals=self.locals.clone();
  self.loops.push(LoopFrame{
   continue_target:Some(header),after,header_phis,
   continue_edges:Vec::new(),break_edges:Vec::new(),
  });
  self.current=body_start;
  self.locals=header_locals.clone();
  self.body(body)?;
  if self.blocks[self.current.0].exit.is_none(){
   let tail=self.current;
   let values=self.locals.clone();
   self.exit(Exit::Jump(header))?;
   self.loops.last_mut().expect("nested loop stack")
    .continue_edges.push((tail,values));
  }
  let frame=self.loops.pop().expect("balanced nested while lowering");
  for (name,dest) in &frame.header_phis{
   let phi=self.blocks[header.0].operations.iter_mut()
    .find(|op|matches!(op,Op::Phi{dest:r,..} if *r==*dest))
    .expect("loop header Phi exists");
   let Op::Phi{sources,..}=phi else{unreachable!()};
   for (edge,locals) in &frame.continue_edges{
    sources.push((*edge,*locals.get(name)
     .expect("loop continue retains all incoming locals")));
   }
  }
  self.current=after;
  self.locals=header_locals.clone();
  let mut exits=vec![(condition_end,header_locals)];
  exits.extend(frame.break_edges);
  for name in names{
   let sources=exits.iter().map(|(edge,locals)|{
    (*edge,*locals.get(&name).expect("loop exit contains outer local"))
   }).collect::<Vec<_>>();
   let first=sources[0].1;
   let dest=if sources.iter().all(|(_,reg)|*reg==first){
     first
   }else{
    let kind=self.kind(first)?.clone();
    if sources.iter().any(|(_,r)|self.kind(*r).ok()!=Some(&kind)){
     return fail("loop exit has incompatible nested local types");
    }
    let dest=self.reg(kind)?;
    self.op(Op::Phi{dest,sources})?;
    dest
   };
   self.locals.insert(name,dest);
  }
  Ok(())
 }
 fn can_fuse_for_comprehension(loop_var:&str,elem:&Expr,qualifiers:&[Qualifier],body:&[Statement])->bool{
  // Strict semantic-preserving fusion:
  // 1) Exactly one generator whose iterable is a bare variable;
  // 2) `elem` and all `Filter` expressions are strictly pure, trap-free, and only reference
  //    generator bindings + literals (never external mutable vars, calls, or `/` `%` traps);
  // 3) `body` neither mutates the iterable variable nor declares/shadows/references generator bindings.
  fn is_pure_local_expr(expr:&Expr,allowed:&[&str])->bool{
   match expr{
    Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)|Expr::Char(_)=>true,
    Expr::Variable(v)=>allowed.contains(&v.as_str()),
    Expr::Group(inner)=>is_pure_local_expr(inner,allowed),
    // Arithmetic needs a separate typed totality proof before fusion.
    Expr::Unary{operator,operand}=>(matches!(operator.as_str(),"-"|"!"|"bnot")||celc_parser::list_patterns::is_to_u64_bits(operator)||celc_parser::narrow::typed_int_literal_target(operator).is_some())&&is_pure_local_expr(operand,allowed),
    Expr::Binary{operator,left,right}=>{
     matches!(operator.as_str(),"+"|"-"|"*"|"/"|"%"|"=="|"!="|"<"|"<="|">"|">="|"&&"|"||"|"band"|"bor"|"bxor")
      &&is_pure_local_expr(left,allowed)&&is_pure_local_expr(right,allowed)
    }
    _=>false,
   }
  }
  fn expr_touches_any(expr:&Expr,vars:&[&str])->bool{
   match expr{
    Expr::Variable(v)=>vars.contains(&v.as_str()),
    Expr::Group(e)|Expr::Unary{operand:e,..}|Expr::Field{base:e,..}=>expr_touches_any(e,vars),
    Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>expr_touches_any(left,vars)||expr_touches_any(right,vars),
    Expr::Call{callee,arguments}=>expr_touches_any(callee,vars)||arguments.iter().any(|a|expr_touches_any(a,vars)),
     Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Boolean(_)|Expr::Float(_)|Expr::Char(_)|Expr::String(_)|Expr::Atom(_)=>false,
    Expr::Case{scrutinee,arms}=>expr_touches_any(scrutinee,vars)||arms.iter().any(|a|body_touches_any(&a.body,vars)),
    _=>true, // conservative for complex/nested expressions
   }
  }
  fn body_touches_any(stmts:&[Statement],vars:&[&str])->bool{
   stmts.iter().any(|s|match s{
    Statement::Let{name,value,..}=>vars.contains(&name.as_str())||expr_touches_any(value,vars),
    Statement::Expr(e)=>expr_touches_any(e,vars),
    Statement::Return(e)=>e.as_ref().is_some_and(|v|expr_touches_any(v,vars)),
    Statement::Block(b)=>body_touches_any(b,vars),
    Statement::While{condition,body}=>expr_touches_any(condition,vars)||body_touches_any(body,vars),
    Statement::For{name,iterable,body}=>vars.contains(&name.as_str())||expr_touches_any(iterable,vars)||body_touches_any(body,vars),
    Statement::If{condition,then_body,else_body}=>expr_touches_any(condition,vars)||body_touches_any(then_body,vars)||body_touches_any(else_body,vars),
    Statement::Match{scrutinee,arms}=>expr_touches_any(scrutinee,vars)||arms.iter().any(|a|body_touches_any(&a.body,vars)),
    Statement::Break|Statement::Continue=>false,
   })
  }
  let mut generators=0usize;
  let mut gen_vars:Vec<&str>=Vec::new();
  let mut forbidden_in_body:Vec<&str>=Vec::new();
  for q in qualifiers{
   match q{
    Qualifier::Generate{name:b,iterable}|Qualifier::BinaryGenerate{name:b,iterable}=>{
     generators+=1;
     let Expr::Variable(v)=iterable else{return false;};
     if loop_var!="_" && b==loop_var{return false;}
     if b!="_"{gen_vars.push(b.as_str());forbidden_in_body.push(b.as_str());}
     forbidden_in_body.push(v.as_str());
    }
    Qualifier::MapGenerate{key,value,iterable}=>{
     generators+=1;
     let Expr::Variable(v)=iterable else{return false;};
     if loop_var!="_" && (key==loop_var || value==loop_var){return false;}
     if key!="_"{gen_vars.push(key.as_str());forbidden_in_body.push(key.as_str());}
     if value!="_"{gen_vars.push(value.as_str());forbidden_in_body.push(value.as_str());}
     forbidden_in_body.push(v.as_str());
    }
    Qualifier::Filter(cond)=>{
     if !is_pure_local_expr(cond,&gen_vars){return false;}
    }
   }
  }
  if generators!=1 || !is_pure_local_expr(elem,&gen_vars){return false;}
  !body_touches_any(body,&forbidden_in_body)
 }
 /// Prove that checked scalar arithmetic cannot fault in its inferred type.
 /// Bounds are conservative; unknown/wide ranges never authorize fusion.
 fn scalar_range(&self,expr:&Expr)->Option<(ValueShape,(i128,i128))>{
  fn bounds(shape:&ValueShape)->Option<(i128,i128)>{
   let (lo,hi)=fixed_int_bounds(shape)?;Some((lo,i128::try_from(hi).ok()?))
  }
  if let Expr::Unary{operator,operand}=expr{
   if let Some(target)=celc_parser::narrow::typed_int_literal_target(operator){
    let shape=fixed_int_shape(target).ok()?;
    let (lo,hi)=bounds(&shape)?;
    let val=match operand.as_ref(){
     Expr::Integer(v)=>i128::from(*v),
     Expr::UnsignedInteger(v)=>i128::from(*v),
     Expr::WideInteger(v)=>i128::try_from(*v).ok()?,
     _=>return None,
    };
    return (val>=lo&&val<=hi).then_some((shape,(val,val)));
   }
   if celc_parser::list_patterns::is_to_u64_bits(operator){
    return None;
   }
  }
  let (kind,left,right)=match expr{
   Expr::Group(v)|Expr::Unary{operator:_,operand:v}=>{
    let a=self.scalar_range(v)?;
    (a.0.clone(),Some(a),None)
   }
   Expr::Binary{left,right,..}=>{
    let a=self.scalar_range(left)?;let b=self.scalar_range(right)?;
    let kind=Self::operand_kind(left,Some(a.0.clone()),Some(b.0.clone()))?;
    (kind,Some(a),Some(b))
   }
   _=>(self.infer(expr).ok()?,None,None),
  };
  let (min,max)=bounds(&kind)?;
  // A numeric literal may adopt the other operand's type. For compound
  // operands, reject a change of width instead of proving the wrong range.
  let fits=|fact:&(ValueShape,(i128,i128)),operand:&Expr|{
   fact.1.0>=min&&fact.1.1<=max&&(fact.0==kind||matches!(operand,Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)))
  };
  let (lhs_range,rhs_range)=if let Expr::Binary{left:lhs,right:rhs,..}=expr{
   let a=left.as_ref()?;let b=right.as_ref()?;
   if !fits(a,lhs)||!fits(b,rhs){return None;}
   (Some(a.1),Some(b.1))
  }else{(None,None)};
  let result=match expr{
   Expr::Integer(v)=>(i128::from(*v),i128::from(*v)),
   Expr::UnsignedInteger(v)=>(i128::from(*v),i128::from(*v)),
   Expr::WideInteger(v)=>{let n=i128::try_from(*v).ok()?;(n,n)}
   Expr::Variable(_)=>(min,max),
   Expr::Group(_)=>left?.1,
   Expr::Unary{operator,operand} if operator=="-"=>{let _=operand;let (a,b)=left?.1;(b.checked_neg()?,a.checked_neg()?)}
   Expr::Binary{operator,left,right}=>{
    let _=(left,right);let (a,b)=lhs_range?;let (c,d)=rhs_range?;
    match operator.as_str(){
     "+"=>(a.checked_add(c)?,b.checked_add(d)?),
     "-"=>(a.checked_sub(d)?,b.checked_sub(c)?),
     "*"=>{
      let v=[a.checked_mul(c)?,a.checked_mul(d)?,b.checked_mul(c)?,b.checked_mul(d)?];
      (*v.iter().min()?,*v.iter().max()?)
     }
     "/" if c==d&&c!=0&&!(c == -1&&a==min)=>{
      let lo=a.checked_div(c)?;let hi=b.checked_div(c)?;(lo.min(hi),lo.max(hi))
     }
     "%" if c==d&&c!=0&&!(c == -1&&a==min)=>{
      let bound=c.checked_abs()?.checked_sub(1)?;
      (if a<0{-bound}else{0},if b>0{bound}else{0})
     }
     _=>return None,
    }
   }
   _=>return None,
  };
  (result.0>=min&&result.1<=max).then_some((kind,result))
 }
 fn proven_scalar_total(&self,expr:&Expr)->bool{
  match expr{
   Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::Boolean(_)|Expr::Char(_)=>true,
   Expr::Variable(_)=>self.infer(expr).is_ok_and(|kind|kind.is_copy_value()),
   Expr::Group(v)=>self.proven_scalar_total(v),
   Expr::Unary{operator,operand}=>match operator.as_str(){
    "-" => self.scalar_range(expr).is_some(),
    "!"|"bnot"=>self.proven_scalar_total(operand),
    op if celc_parser::list_patterns::is_to_u64_bits(op)=>self.proven_scalar_total(operand),
    op if celc_parser::narrow::typed_int_literal_target(op).is_some()=>true,
    _=>false,
   },
   Expr::Binary{operator,left,right}=>match operator.as_str(){
    "+"|"-"|"*"|"/"|"%"=>self.scalar_range(expr).is_some(),
    "=="|"!="|"<"|"<="|">"|">="|"&&"|"||"|"band"|"bor"|"bxor"=>self.proven_scalar_total(left)&&self.proven_scalar_total(right),
    _=>false,
   },
   _=>false,
  }
 }
 // Fusion must not change owned-element cloning or snapshot lifetimes.
 fn fusion_copy_values(&self,elem:&Expr,qualifiers:&[Qualifier])->Result<bool>{
  let scope=self.comprehension_scope(qualifiers)?;
  if !scope.infer(elem)?.is_copy_value()||!scope.proven_scalar_total(elem){return Ok(false);}
  for q in qualifiers{
   match q{
    Qualifier::Generate{iterable,..}=>{
     let kind=self.infer(iterable)?;
     if !kind.sequence_element().map_err(|e|Error(e.0))?.is_copy_value(){return Ok(false);}
    }
    Qualifier::MapGenerate{iterable,..}=>{
     let kind=self.infer(iterable)?;
     let (k,v)=kind.map_parts().map_err(|e|Error(e.0))?;
     if !k.is_copy_value()||!v.is_copy_value(){return Ok(false);}
    }
    Qualifier::BinaryGenerate{..}=>{}
    Qualifier::Filter(expr)=>if !scope.proven_scalar_total(expr){return Ok(false);},
   }
  }
  Ok(true)
 }
 fn for_statement(&mut self,name:&str,iterable:&Expr,body:&[Statement],fresh_output:Option<&str>)->Result<()>{
  if self.recoverable&&!self.actor_vm{return fail("for traversal is not supported in native Actor handlers");}
  if name!="_"&&self.locals.contains_key(name){return fail("for binding shadows an existing local");}
  if fresh_output.is_none(){
   if let Expr::Comprehension{output:ComprehensionOutput::List(elem),qualifiers}=iterable{
    if Self::can_fuse_for_comprehension(name,elem,qualifiers,body)
      && self.fusion_copy_values(elem,qualifiers)?{
      let prefix=format!("\0fuse_for_{}",self.kinds.len());
     let mut inner=Vec::with_capacity(body.len()+1);
     if name!="_"{
      inner.push(Statement::Let{name:name.to_owned(),ty:None,value:elem.as_ref().clone()});
     }else{
      inner.push(Statement::Expr(elem.as_ref().clone()));
     }
     inner.extend(body.iter().cloned());
     let wrapped=Self::wrap_comprehension_qualifiers(&prefix,qualifiers,inner);
     return self.body(&wrapped);
    }
   }
  }
  let kind=self.infer(iterable)?;
  if !matches!(kind,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Vector(_)|ValueShape::Map(_)|ValueShape::Binary){
   return fail("for traversal requires an array, slice or Vec");
  }
  kind.layout().map_err(|e|Error(e.0))?;
  let child=kind.sequence_element().map_err(|e|Error(e.0))?.clone();
  let source=self.expr(iterable,&kind)?;
  let length_site=self.blocks[self.current.0].operations.len();
  let length=self.length(source)?;
  let zero=self.expr(&Expr::Integer(0),&ValueShape::U64)?;
  let one=self.expr(&Expr::Integer(1),&ValueShape::U64)?;
  let preheader=self.current;let outer=self.locals.clone();
  let mut names=outer.keys().cloned().collect::<Vec<_>>();names.sort();
  let header=self.block()?;self.exit(Exit::Jump(header))?;self.current=header;
  let mut header_phis=Vec::new();
  let writes=Self::loop_scalar_writes(None,body);
  for name in &names{
   let prior=outer[name];
   if self.kind(prior)?.is_copy_value()&&writes.as_ref().is_some_and(|set|!set.contains(name)){continue;}
   let dest=self.reg(self.kind(prior)?.clone())?;
   self.op(Op::Phi{dest,sources:vec![(preheader,prior)]})?;
   self.locals.insert(name.clone(),dest);header_phis.push((name.clone(),dest));
  }
  // No source-spellable hidden local is needed: index and snapshot are
  // private SSA registers verified by the same dominance rules as users.
  let index=self.reg(ValueShape::U64)?;self.op(Op::Phi{dest:index,sources:vec![(preheader,zero)]})?;
  let condition=self.reg(ValueShape::Bool)?;
  self.op(Op::Binary{dest:condition,op:Binary::Less,left:index,right:length})?;
  let body_start=self.block()?;let after=self.block()?;
  self.exit(Exit::Branch{condition,yes:body_start,no:after})?;
  let condition_end=self.current;let header_locals=self.locals.clone();
  self.loops.push(LoopFrame{continue_target:None,after,header_phis,
   continue_edges:Vec::new(),break_edges:Vec::new()});
  self.current=body_start;self.locals=header_locals.clone();
  let item=self.reg(child)?;self.op(Op::Index{dest:item,source,index})?;
  if name!="_"{self.locals.insert(name.into(),item);}
  self.body(body)?;
  // The iteration source is a private SSA value. A loop over plain Vec
  // elements may borrow it if no operation in the body can mutate a buffer
  // through an alias (including a callee). Otherwise preserve the snapshot.
  let borrow=matches!(&kind,ValueShape::Vector(element) if element.is_copy_value())
   && self.blocks[body_start.0..].iter().flat_map(|block|&block.operations).all(|op|{
    matches!(op,Op::Phi{..}|Op::Index{..}|Op::Len{..}|Op::Capacity{..}|Op::Field{..})
     || matches!(op,Op::VecPush{source,..} if fresh_output.and_then(|name|header_locals.get(name))==Some(source))
     || operand_iter(op).all(|reg|self.kinds[reg.0].is_copy_value())
   });
  if !borrow{
   let snapshot=self.reg(kind)?;
   let ops=&mut self.blocks[preheader.0].operations;
   ops[length_site]=Op::Len{dest:length,source:snapshot};
   ops.insert(length_site,Op::Clone{dest:snapshot,source});
   self.blocks[body_start.0].operations[0]=Op::Index{dest:item,source:snapshot,index};
  }
  if self.blocks[self.current.0].exit.is_none(){
   let target=self.continue_target()?;let tail=self.current;let values=self.locals.clone();
   self.exit(Exit::Jump(target))?;
   self.loops.last_mut().expect("for loop frame").continue_edges.push((tail,values));
  }
  let frame=self.loops.pop().expect("balanced for lowering");
  if let Some(latch)=frame.continue_target{
   self.current=latch;self.locals=header_locals.clone();
   for name in &names{
    let sources=frame.continue_edges.iter().map(|(edge,locals)|
     locals.get(name).copied().map(|value|(*edge,value))
      .ok_or_else(||Error("for latch is missing an outer local".into()))
    ).collect::<Result<Vec<_>>>()?;
    let first=sources.first().ok_or_else(||Error("for latch has no predecessor".into()))?.1;
    let value=if sources.iter().all(|(_,value)|*value==first){first}else{
     let kind=self.kind(first)?.clone();
     if sources.iter().any(|(_,value)|self.kind(*value).ok()!=Some(&kind)){
      return fail("for latch has incompatible local types");
     }
     let dest=self.reg(kind)?;self.op(Op::Phi{dest,sources})?;dest
    };
    self.locals.insert(name.clone(),value);
   }
   let next=self.reg(ValueShape::U64)?;
   self.op(Op::Binary{dest:next,op:Binary::Add,left:index,right:one})?;
   self.exit(Exit::Jump(header))?;
   for (name,dest) in &frame.header_phis{
    let value=self.locals[name];
    let phi=self.blocks[header.0].operations.iter_mut()
     .find(|op|matches!(op,Op::Phi{dest:r,..} if *r==*dest)).expect("for header Phi");
    let Op::Phi{sources,..}=phi else{unreachable!()};sources.push((latch,value));
   }
   let phi=self.blocks[header.0].operations.iter_mut()
    .find(|op|matches!(op,Op::Phi{dest,..} if *dest==index)).expect("for index Phi");
   let Op::Phi{sources,..}=phi else{unreachable!()};sources.push((latch,next));
  }
  self.current=after;self.locals=header_locals.clone();
  let mut exits=vec![(condition_end,header_locals)];exits.extend(frame.break_edges);
  for name in names{
   let sources=exits.iter().map(|(edge,locals)|
    locals.get(&name).copied().map(|value|(*edge,value))
     .ok_or_else(||Error("for exit is missing an outer local".into()))
   ).collect::<Result<Vec<_>>>()?;
   let first=sources[0].1;
   let value=if sources.iter().all(|(_,value)|*value==first){first}else{
    let kind=self.kind(first)?.clone();
    if sources.iter().any(|(_,value)|self.kind(*value).ok()!=Some(&kind)){
     return fail("for exit has incompatible local types");
    }
    let dest=self.reg(kind)?;self.op(Op::Phi{dest,sources})?;dest
   };
   self.locals.insert(name,value);
  }
  Ok(())
 }
 fn continue_target(&mut self)->Result<Block>{
  let frame=self.loops.last().ok_or_else(||Error("continue outside a loop".into()))?;
  if let Some(target)=frame.continue_target{return Ok(target);}
  let target=self.block()?;self.loops.last_mut().expect("loop frame").continue_target=Some(target);Ok(target)
 }
 fn run_cleanups_slice(&mut self,cleanups:&[ActiveTryCleanup])->Result<bool>{
  if cleanups.is_empty(){return Ok(true);}
  let saved_cleanups=std::mem::take(&mut self.try_cleanups);
  let saved_ff=self.current_fault_frame;
  let mut completed=true;
  for (idx,c) in cleanups.iter().enumerate().rev(){
   self.try_cleanups=cleanups[..idx].to_vec();
   self.current_fault_frame=c.outer_fault_target;
   if !c.after_body.is_empty(){
    if self.block_can_fault[self.current.0]{
     self.split_if_nonempty()?;
    }
    let outer=self.locals.clone();
    self.body(&c.after_body)?;
    let inner=self.locals.clone();
    self.locals=outer.clone();
    for k in outer.keys(){
     if let Some(&v)=inner.get(k){
      self.locals.insert(k.clone(),v);
     }
    }
    if self.blocks[self.current.0].exit.is_some(){
     completed=false;
     break;
    }
   }
  }
  self.current_fault_frame=saved_ff;
  self.try_cleanups=saved_cleanups;
  Ok(completed)
 }
 fn catch_tuple_shape(has_trace:bool)->ValueShape{
  if has_trace{
   ValueShape::Struct{
    name:celc_parser::TUPLE_TYPE.into(),
    fields:vec![
     (celc_parser::tuple_field(3,0),ValueShape::Atom),
     (celc_parser::tuple_field(3,1),ValueShape::Atom),
     (celc_parser::tuple_field(3,2),ValueShape::HeapText),
    ],
   }
  }else{
   ValueShape::Struct{
    name:celc_parser::TUPLE_TYPE.into(),
    fields:vec![
     (celc_parser::tuple_field(2,0),ValueShape::Atom),
     (celc_parser::tuple_field(2,1),ValueShape::Atom),
    ],
   }
  }
 }
 fn infer_try_body_shape(&self,body:&[Statement])->Result<ValueShape>{
  let Some((Statement::Expr(tail),prefix))=body.split_last() else{
   return fail("try body has no tail value expression");
  };
  let mut scope=self.comprehension_scope(&[])?;
  for st in prefix{
   if let Statement::Let{name,ty,value}=st{
    let kind=match ty{
     Some(ty)=>cached_shape(self.shape_cache,ty,self.defs)?,
     None=>scope.infer(value)?,
    };
    let reg=scope.reg(kind)?;
    scope.locals.insert(name.clone(),reg);
   }
  }
  scope.infer(tail)
 }
 fn emit_diverging_exception_call(&mut self,name:&str,arguments:&[Expr])->Result<()>{
  match name{
   n if celc_parser::is_throw_intrinsic_name(n)=>{
    if arguments.len()!=1{return fail("throw expects 1 atom argument");}
    let cls=self.expr(&Expr::Atom("throw".into()),&ValueShape::Atom)?;
    let rsn=self.expr(&arguments[0],&ValueShape::Atom)?;
    self.op(Op::CallUnit{name:EXC_RAISE_INTRINSIC.into(),args:vec![cls,rsn]})?;
    self.exit(Exit::Trap)
   }
   n if celc_parser::is_raise_intrinsic_name(n)=>{
    if arguments.len()!=2{return fail("raise expects 2 atom arguments");}
    let cls=self.expr(&arguments[0],&ValueShape::Atom)?;
    let rsn=self.expr(&arguments[1],&ValueShape::Atom)?;
    self.op(Op::CallUnit{name:EXC_RAISE_INTRINSIC.into(),args:vec![cls,rsn]})?;
    self.exit(Exit::Trap)
   }
   celc_parser::TRY_CLAUSE_INTRINSIC=>{
    let cls=self.expr(&Expr::Atom("error".into()),&ValueShape::Atom)?;
    let rsn=self.expr(&Expr::Atom("try_clause".into()),&ValueShape::Atom)?;
    self.op(Op::CallUnit{name:EXC_RAISE_INTRINSIC.into(),args:vec![cls,rsn]})?;
    self.exit(Exit::Trap)
   }
   celc_parser::RETHROW_INTRINSIC=>{
    self.op(Op::CallUnit{name:EXC_RETHROW_INTRINSIC.into(),args:Vec::new()})?;
    self.exit(Exit::Trap)
   }
   _=>fail(format!("unknown diverging exception intrinsic {name}")),
  }
 }
 fn merge_fault_edges(&mut self,f_idx:usize,fallback_locals:&HashMap<String,Reg>)->Result<()>{
  let outer_vars=self.fault_frames[f_idx].outer_vars.clone();
  let edges=self.fault_frames[f_idx].block_fault_edges.clone();
  let mut merged=fallback_locals.clone();
  for name in outer_vars{
   let mut sources=Vec::with_capacity(edges.len());
   for (pred,snap) in &edges{
    let reg=snap.get(&name).or_else(||fallback_locals.get(&name)).copied()
     .ok_or_else(||Error(format!("missing outer local {name} on fault edge")))?;
    sources.push((*pred,reg));
   }
   let first=sources[0].1;
   let chosen=if sources.iter().all(|(_,r)|*r==first){
    first
   }else{
    let ty=self.kind(first)?.clone();
    let dest=self.reg(ty)?;
    self.op(Op::Phi{dest,sources})?;
    dest
   };
   merged.insert(name,chosen);
  }
  self.locals=merged;
  Ok(())
 }
 fn lower_try(&mut self,t:&celc_parser::TryCatchExpr,expected:Option<&ValueShape>)->Result<Option<Reg>>{
  let outer_locals=self.locals.clone();
  let mut outer_names:Vec<String>=outer_locals.keys().cloned().collect();
  outer_names.sort();
  let outer_ff=self.current_fault_frame;
  let has_catch=t.catch_matcher.is_some();
  let has_after=!t.after_body.is_empty();

  if has_catch||has_after{
   self.split_if_nonempty()?;
  }else{
   self.split_if_faulted()?;
  }

  let after_ff=if has_after{
   Some(self.push_fault_frame(outer_names.clone()))
  }else{
   outer_ff
  };
  let catch_ff=if has_catch{
   Some(self.push_fault_frame(outer_names.clone()))
  }else{
   None
  };
  let body_ff=catch_ff.or(after_ff);

  if has_after{
   self.try_cleanups.push(ActiveTryCleanup{
    after_body:t.after_body.clone(),
    outer_fault_target:outer_ff,
    loop_depth_at_entry:self.loops.len(),
   });
  }

  // 1. Lower `t.body`
  self.current_fault_frame=body_ff;
  self.locals=outer_locals.clone();
  let mut body_val:Option<Reg>=None;
  if t.of_matcher.is_some(){
   let body_shape=self.infer_try_body_shape(&t.body)?;
   if let Some((Statement::Expr(tail),prefix))=t.body.split_last(){
    self.body(prefix)?;
    if self.blocks[self.current.0].exit.is_none(){
     let v=self.expr(tail,&body_shape)?;
     if self.blocks[self.current.0].exit.is_none(){body_val=Some(v);}
    }
   }else{
    self.body(&t.body)?;
   }
  }else if let Some(exp)=expected{
   if let Some((Statement::Expr(tail),prefix))=t.body.split_last(){
    self.body(prefix)?;
    if self.blocks[self.current.0].exit.is_none(){
     let v=self.expr(tail,exp)?;
     if self.blocks[self.current.0].exit.is_none(){body_val=Some(v);}
    }
   }else{
    self.body(&t.body)?;
   }
  }else{
   self.body(&t.body)?;
  }
  let mut post_body_locals=outer_locals.clone();
  for k in &outer_names{
   if let Some(&r)=self.locals.get(k){post_body_locals.insert(k.clone(),r);}
  }
  let body_open=self.blocks[self.current.0].exit.is_none();

  // 2. Lower `t.of_matcher` (if present and `body_open`; faults skip sibling `catch` and go to `after_ff`!)
  let (normal_open,normal_end_bb,normal_end_locals,normal_val)=if let Some((of_var,of_expr))=&t.of_matcher{
   if body_open{
    if body_ff!=after_ff{
     self.split_if_nonempty()?;
    }
    self.current_fault_frame=after_ff;
    self.locals=post_body_locals;
    self.locals.insert(of_var.clone(),body_val.expect("open try body before of_matcher has value"));
    let mut oval=None;
    if let Some(exp)=expected{
     let v=self.expr(of_expr,exp)?;
     if self.blocks[self.current.0].exit.is_none(){oval=Some(v);}
    }else if let Expr::Case{scrutinee,arms}=of_expr.as_ref(){
     self.match_statement(scrutinee,arms)?;
    }else{
     let k=self.infer(of_expr)?;
     self.expr(of_expr,&k)?;
    }
    let open=self.blocks[self.current.0].exit.is_none();
    let mut end_locs=outer_locals.clone();
    for k in &outer_names{
     if let Some(&r)=self.locals.get(k){end_locs.insert(k.clone(),r);}
    }
    (open,self.current,end_locs,oval)
   }else{
    (false,self.current,post_body_locals,None)
   }
  }else{
   (body_open,self.current,post_body_locals,body_val)
  };

  let normal_tail_bb=if normal_open&&self.block_can_fault[normal_end_bb.0]{
   let clean_norm=self.block()?;
   self.current=normal_end_bb;
   self.exit(Exit::Jump(clean_norm))?;
   clean_norm
  }else{
   normal_end_bb
  };

  // 3. Lower `t.catch_matcher`
  let (catch_open,catch_tail_bb,catch_end_locals,catch_val)=if let Some((catch_var,has_trace,catch_expr))=&t.catch_matcher{
   let c_idx=catch_ff.expect("catch_ff allocated");
   if let Some(catch_bb)=self.fault_frames[c_idx].target_block{
    self.current=catch_bb;
    self.current_fault_frame=after_ff;
    self.merge_fault_edges(c_idx,&outer_locals)?;
    let cls=self.reg(ValueShape::Atom)?;
    self.op(Op::Call{dest:cls,name:EXC_CLASS_INTRINSIC.into(),args:Vec::new()})?;
    let rsn=self.reg(ValueShape::Atom)?;
    self.op(Op::Call{dest:rsn,name:EXC_REASON_INTRINSIC.into(),args:Vec::new()})?;
    let tup_shape=Self::catch_tuple_shape(*has_trace);
    let fields=if *has_trace{
     let tr=self.reg(ValueShape::HeapText)?;
     self.op(Op::Call{dest:tr,name:EXC_TRACE_INTRINSIC.into(),args:Vec::new()})?;
     vec![cls,rsn,tr]
    }else{
     vec![cls,rsn]
    };
    let tup=self.reg(tup_shape)?;
    self.op(Op::Record{dest:tup,fields})?;
    self.locals.insert(catch_var.clone(),tup);
    let mut cval=None;
    if let Some(exp)=expected{
     let v=self.expr(catch_expr,exp)?;
     if self.blocks[self.current.0].exit.is_none(){cval=Some(v);}
    }else if let Expr::Case{scrutinee,arms}=catch_expr.as_ref(){
     self.match_statement(scrutinee,arms)?;
    }else{
     let k=self.infer(catch_expr)?;
     self.expr(catch_expr,&k)?;
    }
    let open=self.blocks[self.current.0].exit.is_none();
    let end_bb=self.current;
    let mut end_locs=outer_locals.clone();
    for k in &outer_names{
     if let Some(&r)=self.locals.get(k){end_locs.insert(k.clone(),r);}
    }
    let clean_catch=if open&&self.block_can_fault[end_bb.0]{
     let cb=self.block()?;
     self.current=end_bb;
     self.exit(Exit::Jump(cb))?;
     cb
    }else{
     end_bb
    };
    (open,clean_catch,end_locs,cval)
   }else{
    (false,self.current,outer_locals.clone(),None)
   }
  }else{
   (false,self.current,outer_locals.clone(),None)
  };

  if has_after{
   self.try_cleanups.pop();
  }
  self.current_fault_frame=outer_ff;

  // 4a. Emit `after_fault_bb` ONLY when >= 1 block in the protected region attached to `after_ff`!
  if has_after{
   let a_idx=after_ff.expect("after_ff allocated");
   if let Some(after_fault_bb)=self.fault_frames[a_idx].target_block{
    self.current=after_fault_bb;
    self.merge_fault_edges(a_idx,&outer_locals)?;
    let s_cls=self.reg(ValueShape::Atom)?;
    self.op(Op::Call{dest:s_cls,name:EXC_CLASS_INTRINSIC.into(),args:Vec::new()})?;
    let s_rsn=self.reg(ValueShape::Atom)?;
    self.op(Op::Call{dest:s_rsn,name:EXC_REASON_INTRINSIC.into(),args:Vec::new()})?;
    let s_tr=self.reg(ValueShape::HeapText)?;
    self.op(Op::Call{dest:s_tr,name:EXC_SAVED_TRACE_INTRINSIC.into(),args:Vec::new()})?;
    self.body(&t.after_body)?;
    if self.blocks[self.current.0].exit.is_none(){
     self.op(Op::CallUnit{name:EXC_RETHROW_SAVED_INTRINSIC.into(),args:vec![s_cls,s_rsn,s_tr]})?;
     self.exit(Exit::Trap)?;
    }
   }
  }

  // 4b. Normal join + normal `after_body`
  let result_reg=match (normal_open,catch_open){
   (false,false)=>{
    self.locals=outer_locals;
    return Ok(None);
   }
   (true,false)=>{
    self.current=normal_tail_bb;
    self.locals=normal_end_locals;
    normal_val
   }
   (false,true)=>{
    self.current=catch_tail_bb;
    self.locals=catch_end_locals;
    catch_val
   }
   (true,true)=>{
    let join_bb=self.block()?;
    self.current=normal_tail_bb;
    self.exit(Exit::Jump(join_bb))?;
    self.current=catch_tail_bb;
    self.exit(Exit::Jump(join_bb))?;
    self.current=join_bb;
    let mut joined_locs=outer_locals.clone();
    for name in &outer_names{
     let r1=normal_end_locals[name];
     let r2=catch_end_locals[name];
     let chosen=if r1==r2{
      r1
     }else{
      let ty=self.kind(r1)?.clone();
      let dest=self.reg(ty)?;
      self.op(Op::Phi{dest,sources:vec![(normal_tail_bb,r1),(catch_tail_bb,r2)]})?;
      dest
     };
     joined_locs.insert(name.clone(),chosen);
    }
    self.locals=joined_locs;
    if let Some(exp)=expected{
     let v1=normal_val.expect("normal value");
     let v2=catch_val.expect("catch value");
     if v1==v2{
      Some(v1)
     }else{
      let dest=self.reg(exp.clone())?;
      self.op(Op::Phi{dest,sources:vec![(normal_tail_bb,v1),(catch_tail_bb,v2)]})?;
      Some(dest)
     }
    }else{
     None
    }
   }
  };

  if has_after{
   let pre_after=self.locals.clone();
   self.body(&t.after_body)?;
   let post_after=self.locals.clone();
   self.locals=pre_after.clone();
   for k in &outer_names{
    if let Some(&r)=post_after.get(k){
     self.locals.insert(k.clone(),r);
    }
   }
   if self.blocks[self.current.0].exit.is_some(){
    return Ok(None);
   }
  }
  Ok(result_reg)
 }
 fn ret(&mut self,reply:Option<Reg>)->Result<()>{
  if !self.try_cleanups.is_empty(){
   let all=self.try_cleanups.clone();
   if !self.run_cleanups_slice(&all)?{
    return Ok(());
   }
  }
  if !self.recoverable{
   let retained=self.retained.as_ref().map(|retained|retained.names.iter().map(|name|
    self.locals.get(name).copied().ok_or_else(||Error(format!("missing live session binding {name}")))
   ).collect::<Result<Vec<_>>>()).transpose()?;
   self.exit(match reply{
    Some(r)=>Exit::Return(r),None=>Exit::ReturnUnit
   })?;
   if let Some(values)=retained{
    self.retained.as_mut().expect("retained return requested").returns.push(session::ReturnSite{block:self.current,values});
   }
   return Ok(());
  }
  let mut values=Vec::with_capacity(self.capture_names.len());
  for name in &self.capture_names{
   values.push(*self.locals.get(name).ok_or_else(||
    Error(format!("missing live Actor state register {name}"))
   )?);
  }
  self.exit(Exit::ReturnCaptured{reply,values})
 }
 fn assignment_path<'a>(expr:&'a Expr,path:&mut Vec<PlaceStep<'a>>)->Result<String>{
  match expr{
   Expr::Group(inner)=>Self::assignment_path(inner,path),
   Expr::Variable(name)=>Ok(name.clone()),
   Expr::Field{base,name}=>{
    let root=Self::assignment_path(base,path)?;
    path.push(PlaceStep::Field(name));Ok(root)
   }
   Expr::Index{base,index}=>{
    let root=Self::assignment_path(base,path)?;
    path.push(PlaceStep::Index(index));Ok(root)
   }
   _=>fail("mutation target must be a stable local, field or indexed place"),
  }
 }
 fn assigned_value(&mut self,old:Reg,path:&[PlaceStep<'_>],operator:&str,right:&Expr)
  ->Result<Reg>{
  let expected=self.kind(old)?.clone();
  if let Some((step,rest))=path.split_first(){
   return match step{
    PlaceStep::Field(name)=>{
     let (index,child)=Self::field(&expected,name)?;
     let previous=self.reg(child)?;self.op(Op::Field{dest:previous,source:old,index})?;
     let value=self.assigned_value(previous,rest,operator,right)?;
     let dest=self.reg(expected)?;self.op(Op::WithField{dest,source:old,index,value})?;Ok(dest)
    }
    PlaceStep::Index(expr)=>{
     let child=expected.sequence_element().map_err(|e|Error(e.0))?.clone();
     let index=self.index_expr(expr)?;
     let previous=self.reg(child)?;self.op(Op::Index{dest:previous,source:old,index})?;
     let value=self.assigned_value(previous,rest,operator,right)?;
     let dest=self.reg(expected)?;self.op(Op::WithIndex{dest,source:old,index,value})?;Ok(dest)
    }
   };
  }
  let rhs=self.expr(right,&expected)?;
  if operator=="="{return Ok(rhs);}
  if !expected.is_numeric(){
   return fail("nested compound assignment requires a numeric field or local");
  }
  let op=match operator{
   "+="=>Binary::Add,"-="=>Binary::Subtract,
   "*="=>Binary::Multiply,"/="=>Binary::Divide,
   "%="=>Binary::Remainder,
   _=>return fail("unsupported nested compound assignment"),
  };
  let dest=self.reg(expected)?;
  self.op(Op::Binary{dest,op,left:old,right:rhs})?;Ok(dest)
 }
 fn statement(&mut self,statement:&Statement)->Result<()>{
  if let Some(loc)=self.stmt_locs.pop_front(){self.current_loc=Some(loc);}
  match statement{
   Statement::Let{name,ty,value}=>{
    if name=="_" && ty.as_ref().is_none_or(|t|t.name=="void"&&t.arguments.is_empty()){
     if let Expr::Call{callee,..}=value{
      if let Expr::Variable(callee_name)=callee.as_ref(){
       if matches!(callee_name.as_str(),
         "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|
         "map_put"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear"|
         "str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"){
        return self.statement(&Statement::Expr(value.clone()));
       }
      }
     }
    }
    if self.locals.contains_key(name){
     return fail("nested native local shadows an existing binding");
    }
    let expected=match ty{
     Some(ty)=>cached_shape(self.shape_cache,ty,self.defs)?,None=>self.infer(value)?,
    };
    let v=self.expr(value,&expected)?;
    self.locals.insert(name.clone(),v);Ok(())
   }
   Statement::Expr(Expr::Binary{operator,left,right})
      if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")=>{
    let mut path=Vec::new();
    let name=Self::assignment_path(left,&mut path)?;
    let old=*self.locals.get(&name).ok_or_else(||
     Error(format!("undeclared nested native assignment {name}"))
    )?;
    let updated=self.assigned_value(old,&path,operator,right)?;
    if self.locals.get(&name)!=Some(&old){
     return fail("indexed assignment cannot also mutate its Vec binding inside bounds or value");
    }
    self.update_local(name,updated)
   }
   Statement::Expr(Expr::Call{callee,arguments})=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return fail("nested native statement requires direct call");
    };
    if matches!(name.as_str(),"map_put"|"map_remove"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear"){
     self.collection_mutation(name,arguments)?;return Ok(());
    }
    if name=="assert"{
     if arguments.len()!=1{return fail("assert expects one bool argument");}
     let condition=self.expr(&arguments[0],&ValueShape::Bool)?;
     let passed=self.block()?;let failed=self.block()?;
     self.exit(Exit::Branch{condition,yes:passed,no:failed})?;
     self.current=failed;self.exit(Exit::Trap)?;
     self.current=passed;return Ok(());
    }
    if celc_parser::is_diverging_exception_intrinsic(name){
     return self.emit_diverging_exception_call(name,arguments);
    }
    if matches!(name.as_str(),"vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
      "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"){
     self.vector_mutation(name,arguments)?;return Ok(());
    }
    if matches!(name.as_str(),"str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"){
     self.text_mutation(name,arguments)?;return Ok(());
    }
    if matches!(name.as_str(),"len"|"clone"|"str_len"|"str_eq"|"str_concat"|"str_slice"|"str_clone"|
      "str_contains"|"str_starts_with"|"str_ends_with"|"str_find"|"str_is_empty"|
      "vec_from"|"vec_clone"|"vec_capacity"|"vec_is_empty"|"map_get"|"map_at"|"map_has"|"map_is_empty"|"binary_new"|"binary_concat"|"binary_slice"){
     let expression=Expr::Call{callee:callee.clone(),arguments:arguments.clone()};
     let expected=self.infer(&expression)?;self.expr(&expression,&expected)?;return Ok(());
    }
    let sig=self.all.get(name).ok_or_else(||
     Error(format!("unknown nested native call: {name}"))
    )?.clone();
    if arguments.len()!=sig.parameters.len(){
     return fail("nested native statement call arity mismatch");
    }
    let args=arguments.iter().zip(&sig.parameters).map(|(e,k)|
     self.expr(e,k)
    ).collect::<Result<Vec<_>>>()?;
    if let Some(result)=sig.result{
     let dest=self.reg(result)?;
     self.op(Op::Call{dest,name:name.clone(),args})?;
    }else{self.op(Op::CallUnit{name:name.clone(),args})?;}
    Ok(())
   }
   Statement::Return(Some(expr))=>{
    let expected=self.signature.result.clone().ok_or_else(||
     Error("void function cannot return a value".into())
    )?;
    self.return_value(expr,&expected)
   }
   Statement::Return(None)=>{
    if self.signature.result.is_some(){
     return fail("nonunit nested function must return a value");
    }
    self.ret(None)
   }
   Statement::If{condition,then_body,else_body}=>
    self.if_statement(condition,then_body,else_body,false),
   Statement::Match{scrutinee,arms}=>self.match_statement(scrutinee,arms),
   Statement::Expr(Expr::Case{scrutinee,arms})=>self.match_statement(scrutinee,arms),
   Statement::Expr(Expr::Try(t))=>{self.lower_try(t,None)?;Ok(())}
   Statement::Expr(expr)
    if {
     let mut inner=expr;
     while let Expr::Group(g)=inner{inner=g;}
     matches!(inner,Expr::Comprehension{output,..} if celc_parser::comprehension::can_discard_comprehension(output))
    }=>{
     let mut inner=expr;
     while let Expr::Group(g)=inner{inner=g;}
     let Expr::Comprehension{output,qualifiers}=inner else{unreachable!()};
     self.discard_comprehension(output,qualifiers)
    }
   Statement::Expr(expr)=>{
    let kind=self.infer(expr)?;
    self.expr(expr,&kind)?;
    Ok(())
   }
   Statement::While{condition,body}=>self.while_statement(condition,body),
   Statement::For{name,iterable,body}=>self.for_statement(name,iterable,body,None),
   Statement::Break=>{
    let cur_depth=self.loops.len();
    let start=self.try_cleanups.iter().rposition(|c|c.loop_depth_at_entry!=cur_depth).map_or(0,|i|i+1);
    if start<self.try_cleanups.len(){
     let slice=self.try_cleanups[start..].to_vec();
     let saved=self.try_cleanups.split_off(start);
     let ok=self.run_cleanups_slice(&slice)?;
     self.try_cleanups.extend(saved);
     if !ok{return Ok(());}
    }
    let after=self.loops.last().map(|frame|frame.after).ok_or_else(||
     Error("break outside nested while".into())
    )?;
    let edge=self.current;
    let values=self.locals.clone();
    self.exit(Exit::Jump(after))?;
    self.loops.last_mut().expect("checked while")
     .break_edges.push((edge,values));
    Ok(())
   }
   Statement::Continue=>{
    let cur_depth=self.loops.len();
    let start=self.try_cleanups.iter().rposition(|c|c.loop_depth_at_entry!=cur_depth).map_or(0,|i|i+1);
    if start<self.try_cleanups.len(){
     let slice=self.try_cleanups[start..].to_vec();
     let saved=self.try_cleanups.split_off(start);
     let ok=self.run_cleanups_slice(&slice)?;
     self.try_cleanups.extend(saved);
     if !ok{return Ok(());}
    }
    let target=self.continue_target()?;
    let edge=self.current;
    let values=self.locals.clone();
    self.exit(Exit::Jump(target))?;
    self.loops.last_mut().expect("checked while")
     .continue_edges.push((edge,values));
    Ok(())
   }
   Statement::Block(statements)=>{
    let outer=self.locals.clone();
    self.body(statements)?;
    let inner=self.locals.clone();
    let open=self.blocks[self.current.0].exit.is_none();
    self.locals=outer.clone();
    for name in outer.keys(){
     if let Some(value)=inner.get(name){
      if open{
       self.update_local(name.clone(),*value)?;
      }else{
       self.locals.insert(name.clone(),*value);
      }
     }
    }
    Ok(())
   }
  }
 }
 fn body(&mut self,body:&[Statement])->Result<()>{
  self.body_tail(body,false)
 }
 // Only the function body has an implicit return. Branches, loops and
 // ordinary blocks keep their statement semantics, just as in HIR and
 // the scalar/tagged backends.
 fn lower_function_body(&mut self,function:&celc_parser::Function)->Result<()>{
  self.body_tail(&function.body,true)?;
  if self.blocks[self.current.0].exit.is_none(){
   if self.signature.result.is_some(){return fail("nested native function has missing return path");}
   self.ret(None)?;
  }
  Ok(())
 }
 fn body_tail(&mut self,body:&[Statement],tail_returns:bool)->Result<()>{
  for (index,statement) in body.iter().enumerate(){
   if self.blocks[self.current.0].exit.is_some(){
    return fail("unreachable nested native statement");
   }
   if tail_returns&&index+1==body.len(){
    if let (Some(expected),Statement::Expr(expr))=
       (self.signature.result.clone(),statement){
     self.return_value(expr,&expected)?;
     continue;
    }
   }
   if tail_returns&&self.signature.result.is_none()&&!self.tail_headers.is_empty()&&self.current_fault_frame.is_none()&&self.try_cleanups.is_empty(){
    let rest=&body[index+1..];
    if matches!(rest,[]|[Statement::Return(None)]){
     match statement{
      Statement::Expr(Expr::Case{scrutinee,arms})=>self.tail_case(scrutinee,arms)?,
      Statement::Match{scrutinee,arms}=>self.tail_case(scrutinee,arms)?,
      Statement::If{condition,then_body,else_body}=>self.if_statement(condition,then_body,else_body,true)?,
      Statement::Block(inner)=>self.body_tail(inner,true)?,
      Statement::Expr(value) if self.tail_jump(value)?=>{}
      _=>{self.statement(statement)?;continue;}
     }
     if self.blocks[self.current.0].exit.is_some(){return Ok(());}
     continue;
    }
   }
   self.statement(statement)?;
  }
  Ok(())
 }
}
const MAX_BLOCKS:usize=65536;
const MAX_REGS:usize=262144;
const MAX_OPS:usize=524288;

/// Enforce closed-world signatures, typed SSA, reachability and
/// predecessor-edge dominance. Extract is a CHECKED operation: native
/// code must trap if the requested tag is not active before reading
/// payloads, so static must-tag reasoning is not required for safety.
pub fn verify(function:&Function,all:&HashMap<String,Signature>)->Result<()>{
 verify_with(function,|name|all.get(name))
}
pub fn verify_with<'a>(function:&Function,lookup:impl Fn(&str)->Option<&'a Signature>)->Result<()>{
 if lookup(&function.name)!=Some(&function.signature){
  return fail("nested native function signature differs from symbol table");
 }
 for kind in function.kinds.iter().chain(&function.signature.parameters)
  .chain(function.signature.result.iter()).chain(&function.captures){
  kind.layout().map_err(|error|Error(error.0))?;
 }
 let len=function.blocks.len();
 if len==0||len>MAX_BLOCKS||function.kinds.len()>MAX_REGS{
  return fail("invalid nested native MIR size");
 }
 let mut count=0usize;
 for block in &function.blocks{
  count=count.checked_add(block.operations.len())
   .ok_or_else(||Error("nested MIR instruction overflow".into()))?;
  if count>MAX_OPS{return fail("nested MIR instruction budget exceeded");}
 }
 if function.parameters.len()!=function.signature.parameters.len(){
  return fail("nested function parameter count mismatch");
 }
 let kind=|r:Reg|function.kinds.get(r.0).ok_or_else(||
  Error(format!("nested register {} out of bounds",r.0))
 );
 let mut preds=vec![Vec::<usize>::new();len];
 let mut successors=vec![Vec::<usize>::new();len];
 for (i,block) in function.blocks.iter().enumerate(){
  let exit=block.exit.as_ref().ok_or_else(||
   Error("unterminated nested native block".into())
  )?;
  let mut targets=match exit{
   Exit::Return(_)|Exit::ReturnUnit|Exit::ReturnCaptured{..}|Exit::Trap=>vec![],
   Exit::Jump(b)=>vec![b.0],
   Exit::Branch{yes,no,..}=>{
    if yes==no{return fail("nested branch targets must be distinct");}
    vec![yes.0,no.0]
   }
  };
  if let Some(ft)=block.fault_target{
   if !targets.contains(&ft.0){targets.push(ft.0);}
  }
  for j in targets{
   if j>=len{return fail("nested branch target out of bounds");}
   successors[i].push(j);preds[j].push(i);
  }
 }
 let mut reachable=vec![false;len];
 let mut work=vec![0usize];reachable[0]=true;
 while let Some(i)=work.pop(){
  for &j in &successors[i]{
   if !reachable[j]{reachable[j]=true;work.push(j);}
  }
 }
 if reachable.iter().any(|b|!*b){
  return fail("unreachable nested native basic block");
 }
 // All parameter registers are definitions in the entry block;
 // no instruction is permitted to redefine them.
 let mut definitions=vec![None::<(usize,Option<usize>)>;function.kinds.len()];
 for (index,(&reg,expected)) in function.parameters.iter()
  .zip(&function.signature.parameters).enumerate(){
  if reg.0!=index||kind(reg)?!=expected{
   return fail("nested function parameter order or type mismatch");
  }
  definitions[reg.0]=Some((0,None));
 }
 for (i,block) in function.blocks.iter().enumerate(){
  let mut seen_non_phi=false;
  for (pos,op) in block.operations.iter().enumerate(){
   if matches!(op,Op::Phi{..}){
    if seen_non_phi{return fail("nested SSA phi must precede ordinary operations");}
   }else{seen_non_phi=true;}
   for r in defined_registers(op){
    let entry=definitions.get_mut(r.0).ok_or_else(||
     Error("nested SSA definition destination out of range".into())
    )?;
    if entry.is_some(){return fail("nested SSA register defined multiple times");}
    *entry=Some((i,Some(pos)));
   }
  }
 }
 if definitions.iter().any(|d|d.is_none()){
  return fail("nested SSA register has no definition");
 }
 // Standard iterative dominance. Source CFG uses no arbitrary goto,
 // but this also verifies externally built MIR containing backedges.
 let mut dom=vec![vec![true;len];len];
 dom[0]=vec![false;len];dom[0][0]=true;
 let mut changed=true;
 while changed{
  changed=false;
  for i in 1..len{
   let first=*preds[i].first().ok_or_else(||
    Error("reachable nested block is missing predecessors".into())
   )?;
   let mut next=dom[first].clone();
   for &p in &preds[i][1..]{
    for (a,b) in next.iter_mut().zip(&dom[p]){*a &= *b;}
   }
   next[i]=true;
   if next!=dom[i]{dom[i]=next;changed=true;}
  }
 }
 let check_use=|r:Reg,block:usize,pos:Option<usize>|->Result<()>{
  let (where_defined,at)=definitions.get(r.0).and_then(|d|*d)
   .ok_or_else(||Error("nested SSA use has no definition".into()))?;
  if !dom[block][where_defined]{
   return fail("nested SSA use not dominated by definition");
  }
  if where_defined==block&&at.is_some_and(|p|
   pos.is_some_and(|limit|p>=limit)
  ){
   return fail("nested SSA use precedes same-block definition");
  }
  Ok(())
 };
 for (i,block) in function.blocks.iter().enumerate(){
  for (pos,op) in block.operations.iter().enumerate(){
   let mut used=Vec::new();
   match op{
    Op::Const{dest,value}=>{
     let expected=kind(*dest)?;
     if !matches!(value,Value::I64(_)|Value::U64(_)|Value::Wide(_)|Value::Float(_)|Value::Char(_)|Value::Bool(_)|Value::Text(_)|Value::Atom(_)|Value::Bytes(_))||
        expected.validate_value(value).is_err(){
      return fail("nested constant has wrong scalar register type");
     }
    }
    Op::Array{dest,elements}=>{
     let expected=kind(*dest)?;
     expected.layout().map_err(|e|Error(e.0))?;
     let ValueShape::Array(child,count)=expected else{return fail("array MIR requires array destination");};
     if elements.len()!=*count{return fail("array MIR element count mismatch");}
     for &element in elements{
      if kind(element)?!=child.as_ref(){return fail("array MIR element type mismatch");}
      used.push(element);
     }
    }
    Op::Index{dest,source,index}|Op::WithIndex{dest,source,index,..}=>{
     let parent=kind(*source)?;
     parent.layout().map_err(|e|Error(e.0))?;
     let child=parent.sequence_element().map_err(|e|Error(e.0))?;
     if !matches!(kind(*index)?,ValueShape::I64|ValueShape::U64){return fail("sequence MIR index must be integer");}
     match op{
      Op::Index{..} if kind(*dest)?!=child=>return fail("sequence MIR result type mismatch"),
      Op::WithIndex{value,..}=>{
       if matches!(parent,ValueShape::Map(_)|ValueShape::Binary){return fail("Map/Binary index assignment is not supported");}
       if kind(*dest)?!=parent || kind(*value)?!=child{return fail("sequence MIR update type mismatch");}
       used.push(*value);
      }
      _=>{}
     }
     used.extend([*source,*index]);
    }
    Op::Slice{dest,source,start,end}=>{
     let parent=kind(*source)?;
     if matches!(parent,ValueShape::Map(_)){return fail("Map slicing is not supported");}
     let expected=match parent{
      ValueShape::Text=>ValueShape::Text,
      ValueShape::HeapText=>ValueShape::HeapText,
      ValueShape::Binary=>ValueShape::Binary,
      ValueShape::Vector(element)=>ValueShape::Vector(element.clone()),
      _=>ValueShape::Slice(Box::new(parent.sequence_element().map_err(|e|Error(e.0))?.clone())),
     };
     if kind(*dest)?!=&expected || [start,end].iter().any(|r|
      !matches!(kind(**r),Ok(ValueShape::I64|ValueShape::U64))
     ){return fail("slice MIR bounds or result type mismatch");}
     parent.layout().map_err(|e|Error(e.0))?;
     expected.layout().map_err(|e|Error(e.0))?;
     used.extend([*source,*start,*end]);
    }
    Op::Len{dest,source}=>{
     if kind(*dest)?!=&ValueShape::U64 ||
      !matches!(kind(*source)?,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Text|ValueShape::HeapText|ValueShape::Vector(_)|ValueShape::Map(_)|ValueShape::Binary){
      return fail("length MIR requires sequence input and u64 output");
     }
     kind(*source)?.layout().map_err(|e|Error(e.0))?;
     used.push(*source);
    }
    Op::TextConcat{dest,left,right}=>{
     let output=kind(*dest)?;
     if !matches!(output,ValueShape::Text|ValueShape::HeapText)||
      kind(*left)?!=output||kind(*right)?!=output{
      return fail("String concatenation requires String inputs and output");
     }
     used.extend([*left,*right]);
    }
    Op::TextClone{dest,source}=>{
     let output=kind(*dest)?;
     if !matches!(output,ValueShape::Text|ValueShape::HeapText)||kind(*source)?!=output{
      return fail("String clone requires matching String input and output");
     }
     used.push(*source);
    }
    Op::TextSplice{dest,source,start,end,replacement}=>{
     if [dest,source,replacement].iter().any(|r|kind(**r)!=Ok(&ValueShape::HeapText))||
       [start,end].iter().any(|r|!matches!(kind(**r),Ok(ValueShape::I64|ValueShape::U64))){
      return fail("String splice requires String input, replacement and result with integer bounds");
     }
     used.extend([*source,*start,*end,*replacement]);
    }
    Op::TextTruncate{dest,source,length}=>{
     if kind(*dest)?!=&ValueShape::HeapText||kind(*source)?!=&ValueShape::HeapText||
       !matches!(kind(*length)?,ValueShape::I64|ValueShape::U64){
      return fail("String truncation requires String input and output with integer length");
     }
     used.extend([*source,*length]);
    }
    Op::TextQuery{dest,source,needle,query}=>{
     let expected=if *query==TextQuery::Find{ValueShape::Option(Box::new(ValueShape::U64))}else{ValueShape::Bool};
     if kind(*dest)?!=&expected||kind(*source)?!=&ValueShape::HeapText||kind(*needle)?!=&ValueShape::HeapText{
      return fail("String query operands or result have wrong types");
     }
     used.extend([*source,*needle]);
    }
    Op::Clone{dest,source}=>{
     if kind(*dest)?!=kind(*source)?{return fail("clone requires exactly matching source and destination types");}
     used.push(*source);
    }
    Op::MapNew{dest}=>{kind(*dest)?.map_parts().map_err(|e|Error(e.0))?;}
    Op::MapPut{dest,source,key,value}=>{
     let input=kind(*source)?;let (key_kind,value_kind)=input.map_parts().map_err(|e|Error(e.0))?;
     if kind(*dest)?!=input||kind(*key)?!=key_kind||kind(*value)?!=value_kind{return fail("MapPut operand or result type mismatch");}
     used.extend([*source,*key,*value]);
    }
    Op::MapGet{dest,source,key}=>{
     let (key_kind,value_kind)=kind(*source)?.map_parts().map_err(|e|Error(e.0))?;
     if kind(*key)?!=key_kind||kind(*dest)?!=&ValueShape::Option(Box::new(value_kind.clone())){
      return fail("MapGet key or Option payload type mismatch");
     }
     used.extend([*source,*key]);
    }
    Op::MapRemove{dest,updated,source,key}=>{
     let input=kind(*source)?;let (key_kind,value_kind)=input.map_parts().map_err(|e|Error(e.0))?;
     if kind(*updated)?!=input||kind(*key)?!=key_kind||kind(*dest)?!=&ValueShape::Option(Box::new(value_kind.clone())){
      return fail("MapRemove key, updated Map or Option payload type mismatch");
     }
     used.extend([*source,*key]);
    }
    Op::BinaryNew{dest}=>{
     if kind(*dest)?!=&ValueShape::Binary{return fail("BinaryNew requires Binary destination");}
    }
    Op::BinaryPush{dest,source,value}=>{
     if kind(*dest)?!=&ValueShape::Binary||kind(*source)?!=&ValueShape::Binary||
       !matches!(kind(*value)?,ValueShape::I64|ValueShape::U64){return fail("BinaryPush requires Binary input/output and integer byte");}
     used.extend([*source,*value]);
    }
    Op::BinaryConcat{dest,left,right}=>{
     if [dest,left,right].iter().any(|r|kind(**r)!=Ok(&ValueShape::Binary)){
      return fail("BinaryConcat requires Binary inputs and output");
     }
     used.extend([*left,*right]);
    }
    Op::VecNew{dest,capacity}=>{
     vector_element(kind(*dest)?)?;
     if !matches!(kind(*capacity)?,ValueShape::I64|ValueShape::U64){return fail("Vec capacity must be integer");}
     used.push(*capacity);
    }
    Op::VecFrom{dest,source}=>{
     let element=vector_element(kind(*dest)?)?;
     let input=kind(*source)?;
     if !matches!(input,ValueShape::Array(_,_)|ValueShape::Slice(_))||
      input.sequence_element().map_err(|error|Error(error.0))?!=element{
      return fail("Vec conversion requires a matching array/slice source");
     }
     used.push(*source);
    }
    Op::VecClone{dest,source}|Op::VecClear{dest,source}|Op::VecReverse{dest,source}=>{
     vector_element(kind(*source)?)?;
     if kind(*dest)?!=kind(*source)?{return fail("Vec operation result type mismatch");}
     used.push(*source);
    }
    Op::VecPush{dest,source,value}|Op::VecInsert{dest,source,value,..}=>{
     let element=vector_element(kind(*source)?)?;
     if kind(*dest)?!=kind(*source)?||kind(*value)?!=element{return fail("Vec insertion type mismatch");}
     used.extend([*source,*value]);
     if let Op::VecInsert{index,..}=op{
      if !matches!(kind(*index)?,ValueShape::I64|ValueShape::U64){return fail("Vec insertion index must be integer");}
      used.push(*index);
     }
    }
    Op::VecReserve{dest,source,additional}=>{
     vector_element(kind(*source)?)?;
     if kind(*dest)?!=kind(*source)?||!matches!(kind(*additional)?,ValueShape::I64|ValueShape::U64){
      return fail("Vec reserve result or additional capacity type mismatch");
     }
     used.extend([*source,*additional]);
    }
    Op::VecExtend{dest,source,other}=>{
     let element=vector_element(kind(*source)?)?;let input=kind(*other)?;
     if kind(*dest)?!=kind(*source)?||
       !matches!(input,ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Vector(_))||
       input.sequence_element().map_err(|e|Error(e.0))?!=element{
      return fail("Vec extension requires an exactly matching array, slice or Vec element type");
     }
     input.layout().map_err(|e|Error(e.0))?;used.extend([*source,*other]);
    }
    Op::VecTruncate{dest,source,length}=>{
     vector_element(kind(*source)?)?;
     if kind(*dest)?!=kind(*source)?||!matches!(kind(*length)?,ValueShape::I64|ValueShape::U64){
      return fail("Vec truncation result or length type mismatch");
     }
     used.extend([*source,*length]);
    }
    Op::VecSwap{dest,source,left,right}=>{
     vector_element(kind(*source)?)?;
     if kind(*dest)?!=kind(*source)?||[left,right].iter().any(|r|
       !matches!(kind(**r),Ok(ValueShape::I64|ValueShape::U64))
     ){return fail("Vec swap result or index type mismatch");}
     used.extend([*source,*left,*right]);
    }
    Op::VecPop{dest,updated,source}|Op::VecRemove{dest,updated,source,..}=>{
     let element=vector_element(kind(*source)?)?;
     if kind(*updated)?!=kind(*source)?{return fail("Vec extraction updated binding has wrong type");}
     let expected=if matches!(op,Op::VecPop{..}){ValueShape::Option(Box::new(element.clone()))}else{element.clone()};
     if kind(*dest)?!=&expected{return fail("Vec extraction result has wrong type");}
     used.push(*source);
     if let Op::VecRemove{index,..}=op{
      if !matches!(kind(*index)?,ValueShape::I64|ValueShape::U64){return fail("Vec removal index must be integer");}
      used.push(*index);
     }
    }
    Op::Capacity{dest,source}=>{
     vector_element(kind(*source)?)?;
     if kind(*dest)?!=&ValueShape::U64{return fail("Vec capacity result must be u64");}
     used.push(*source);
    }
    Op::Record{dest,fields}=>{
     let ValueShape::Struct{fields:expected,..}=kind(*dest)? else{
      return fail("nested Record destination must be a struct");
     };
     if fields.len()!=expected.len(){return fail("nested Record field count mismatch");}
     for (&value,(_,expected)) in fields.iter().zip(expected){
      if kind(value)?!=expected{return fail("nested Record field type mismatch");}
      used.push(value);
     }
    }
    Op::Field{dest,source,index}=>{
     let (_,expected)=kind(*source)?.field_slot(*index).map_err(|e|Error(e.0))?;
     if kind(*dest)?!=expected{return fail("nested Field result type mismatch");}
     used.push(*source);
    }
    Op::WithField{dest,source,index,value}=>{
     let parent=kind(*source)?;
     let (_,expected)=parent.field_slot(*index).map_err(|e|Error(e.0))?;
     if kind(*dest)?!=parent || kind(*value)?!=expected{
      return fail("nested WithField source, destination or field type mismatch");
     }
     used.extend([*source,*value]);
    }
    Op::Make{dest,variant,payload}=>{
     let child=slot(kind(*dest)?,*variant)?;
     if child.is_some()!=payload.is_some(){
      return fail("nested constructor payload arity mismatch");
     }
     if let (Some(child),Some(reg))=(child,payload){
      if kind(*reg)?!=&child{return fail("nested constructor payload type mismatch");}
      used.push(*reg);
     }
    }
    Op::Test{dest,source,variant}=>{
     if kind(*dest)?!=&ValueShape::Bool{
      return fail("nested tag test must return bool");
     }
     slot(kind(*source)?,*variant)?;
     used.push(*source);
    }
    Op::Extract{dest,source,variant}=>{
     let expected=slot(kind(*source)?,*variant)?.ok_or_else(||
      Error("nested extraction requires a payload-bearing variant".into())
     )?;
     if kind(*dest)?!=&expected{return fail("nested extraction type mismatch");}
     used.push(*source);
    }
    Op::Equal{dest,left,right}=>{
     if kind(*dest)?!=&ValueShape::Bool||kind(*left)?!=kind(*right)?||
       !(kind(*left)?.is_numeric()||matches!(kind(*left)?,ValueShape::Bool|ValueShape::Char|ValueShape::Text|ValueShape::HeapText|ValueShape::Atom)){
      return fail("nested equality requires matching scalar types");
     }
     used.extend([*left,*right]);
    }
    Op::Binary{dest,op,left,right}=>{
     let lhs=kind(*left)?;
     let rhs=kind(*right)?;
     if lhs!=rhs{return fail("nested binary arguments have different types");}
     let result=kind(*dest)?;
     match op{
      Binary::Add|Binary::Subtract|Binary::Multiply|
      Binary::Divide|Binary::Remainder=>{
       if !lhs.is_numeric()||result!=lhs{
        return fail("nested arithmetic must preserve numeric type");
       }
      }
      Binary::Bits(_)=>{
       if !lhs.is_integer()||result!=lhs{return fail("nested bitwise operation must preserve integer type");}
      }
      Binary::Less|Binary::LessEqual|Binary::Greater|Binary::GreaterEqual=>{
       if !(lhs.is_numeric()||lhs==&ValueShape::Char)||
          result!=&ValueShape::Bool{
        return fail("nested ordering requires same-type numeric operands");
       }
      }
      Binary::NotEqual=>{
       if !(lhs.is_numeric()||matches!(lhs,ValueShape::Bool|ValueShape::Char|ValueShape::Text|ValueShape::HeapText|ValueShape::Atom))||
          result!=&ValueShape::Bool{
        return fail("nested inequality requires same-type scalars");
       }
      }
     }
     used.extend([*left,*right]);
    }
    Op::Unary{dest,op,value}=>{
     let input=kind(*value)?;
     let output=kind(*dest)?;
     match op{
      Unary::Neg if input.supports_negation()&&output==input=>{},
      Unary::Not if input==&ValueShape::Bool&&output==input=>{},
      Unary::BitNot if input.is_integer()&&output==input=>{},
      Unary::IntCast if is_fixed_int_shape(input)&&is_fixed_int_shape(output)=>{},
      Unary::ToU64Bits if is_fixed_int_shape(input)&&output==&ValueShape::U64=>{},
      _=>return fail("invalid nested unary operation types"),
     }
     used.push(*value);
    }
    Op::Call{name,args,..}|Op::CallUnit{name,args}=>{
     if name.starts_with("__cel_nif__"){
      if let Op::Call{dest,..}=op{let _=kind(*dest)?;}
      for &arg in args{let _=kind(arg)?;used.push(arg);}
      continue;
     }
     if name==CODE_APPLY{
      let Op::Call{dest,..}=op else{return fail("std::code::apply requires a Result<Term, String> destination");};
      if args.len()!=3{return fail("std::code::apply expects 3 arguments");}
      if kind(args[0])?!=&ValueShape::Atom||kind(args[1])?!=&ValueShape::Atom{
       return fail("std::code::apply expects atom module and function names");
      }
      let ValueShape::Vector(arg_elem)=kind(args[2])? else{
       return fail("std::code::apply expects Vec<Term> arguments");
      };
      let ValueShape::Result(ok_shape,err_shape)=kind(*dest)? else{
       return fail("std::code::apply must return Result<Term, String>");
      };
      if ok_shape!=arg_elem||!matches!(err_shape.as_ref(),ValueShape::Text|ValueShape::HeapText){
       return fail("std::code::apply Result<Term, String> shape mismatch");
      }
      for &arg in args{used.push(arg);}
      continue;
     }
     // Codec schemas own their ABI; a caller-supplied table cannot override it.
     let sig=if crate::const_table::is_const_table(name){
       function.const_table(name).map(|t|t.signature())
      }else if crate::codecs::is_builtin(name){
       cached_value_intrinsic_signatures().get(name).cloned().or_else(||value_intrinsic_signature(name))
      }else if let Some(es)=exc_intrinsic_signature(name){
       Some(es)
      }else{
       lookup(name).cloned()
      }.ok_or_else(||
      Error("unknown nested call signature".into())
     )?;
     if args.len()!=sig.parameters.len(){
      return fail("nested call argument count mismatch");
     }
     match op{
      Op::Call{dest,..} if sig.result.as_ref()!=Some(kind(*dest)?)=>
       return fail("nested call return type mismatch"),
      Op::CallUnit{..} if sig.result.is_some()=>
       return fail("nested void call has a value return"),
      _=>{}
     }
     for (&arg,expected) in args.iter().zip(&sig.parameters){
      if kind(arg)?!=expected{
       return fail("nested call argument type mismatch");
      }
      used.push(arg);
     }
    }
    Op::Phi{dest,sources}=>{
     let mut received=HashSet::new();
     if sources.len()!=preds[i].len()||sources.is_empty(){
      return fail("nested phi must cover each predecessor exactly once");
     }
     for &(predecessor,value) in sources{
      if !preds[i].contains(&predecessor.0)||
         !received.insert(predecessor.0){
       return fail("nested phi incoming predecessor mismatch");
      }
      if kind(value)?!=kind(*dest)?{
       return fail("nested phi incoming type mismatch");
      }
      check_use(value,predecessor.0,None)?;
     }
    }
   }
   for reg in used{check_use(reg,i,Some(pos))?;}
  }
  match block.exit.as_ref().expect("checked terminator"){
   Exit::Return(r)=>{
    if function.recoverable||!function.captures.is_empty()||
       function.signature.result.as_ref()!=Some(kind(*r)?){
     return fail("nested function return kind mismatch");
    }
    check_use(*r,i,None)?;
   }
   Exit::ReturnUnit=>{
    if function.signature.result.is_some()||function.recoverable||
       !function.captures.is_empty(){
     return fail("invalid uncaptured void return");
    }
   }
   Exit::ReturnCaptured{reply,values}=>{
    if !function.recoverable||
       values.len()!=function.captures.len()||
       reply.as_ref().map(|r|kind(*r)).transpose()?!=
        function.signature.result.as_ref(){
     return fail("native Actor captured return signature mismatch");
    }
    if let Some(r)=reply{check_use(*r,i,None)?;}
    for (r,expected) in values.iter().zip(&function.captures){
     if kind(*r)?!=expected{
      return fail("native Actor state capture kind mismatch");
     }
     check_use(*r,i,None)?;
    }
   }
   Exit::Branch{condition,..}=>{
    if kind(*condition)?!=&ValueShape::Bool{
     return fail("nested branch condition must be bool");
    }
    check_use(*condition,i,None)?;
   }
   Exit::Jump(_)|Exit::Trap=>{}
  }
 }
 Ok(())
}
pub fn lower(program:&Program)->Result<Vec<Function>>{
 lower_with_captures(program,&HashMap::new())
}
/// Compile a synchronous, pure Actor Handler with one private native
/// multi-result ABI. Capture names must be actual parameter bindings
/// (no stack pointers or arbitrary locals may escape).
pub fn lower_with_captures(
 program:&Program,captures:&HashMap<String,Vec<String>>
)->Result<Vec<Function>>{
 lower_captures_profile(program,captures,false)
}
/// Interpreter-only captured state profile. Collection loops and
/// comprehensions become ordinary fuel-budgeted MIR blocks; no native ABI
/// or synchronous helper-call safety is implied by this entry point.
pub fn lower_vm_with_captures(
 program:&Program,captures:&HashMap<String,Vec<String>>
)->Result<Vec<Function>>{
 lower_captures_profile(program,captures,true)
}
fn lower_captures_profile(
 program:&Program,captures:&HashMap<String,Vec<String>>,actor_vm:bool
)->Result<Vec<Function>>{
 let (mut functions,_)=lower_profiles(program,captures,actor_vm,None)?;
 crate::inline::inline_small_helpers(&mut functions);
 crate::alias_safety::refine_borrowed_params_interprocedural(&mut functions);
 for _ in 0..16 {
  let s1 = crate::clone_elision::elide_redundant_clones(&mut functions);
  let s2 = crate::clone_elision::elide_readonly_borrow_clones(&mut functions);
  if s1.total() == 0 && s2.total() == 0 {
   break;
  }
 }
 crate::borrow_shadow::shadow_audit("nested",&functions);
 Ok(functions)
}
fn lower_profiles(
 program:&Program,captures:&HashMap<String,Vec<String>>,actor_vm:bool,
 retained:Option<(&str,&[String])>
)->Result<(Vec<Function>,Vec<session::ReturnSite>)>{
 celc_parser::ast_budget::validate_program(program).map_err(|e|Error(e.message))?;
 let has_templates=program.items.iter().any(|item|matches!(item,
  Item::Function(f) if !f.type_params.is_empty()
 ));
 let expanded=if has_templates||crate::monomorphize::nominal::needed(program){
  Some(crate::monomorphize::specialize(program).map_err(|e|Error(e.0))?)
 }else{
  celc_parser::local_infer::normalize_program(program)
 };
 let program=expanded.as_ref().unwrap_or(program);
 if expanded.is_some(){celc_parser::ast_budget::validate_program(program).map_err(|e|Error(e.message))?;}
 let pre_dce_program=program;
 let dce=celc_parser::dead_bindings::eliminate_program_with_retained(program,retained);
 let program=dce.as_ref().unwrap_or(program);
 let shape_cache=ShapeCache::default();
 let signatures=signature_table(program,&shape_cache)?;
 let non_faulting=infer_non_faulting_functions(program);
 for name in captures.keys(){
  if !signatures.contains_key(name){
   return fail(format!("capture table names unknown native function {name}"));
  }
 }
 let readonly_table=celc_ownership::infer_readonly_params(program);
 let functions:Vec<_>=program.items.iter().filter_map(|item|{
  let Item::Function(function)=item else{unreachable!()};
  (function.name!=CODE_APPLY).then_some(function)
 }).collect();
 let retains=|name:&str|retained.filter(|(entry,_)|*entry==name).map(|(_,names)|names);
 let borrowed_for=|fn_name:&str,param_len:usize|->Vec<bool>{
  if captures.contains_key(fn_name)||retains(fn_name).is_some(){
   vec![false;param_len]
  }else{
   readonly_table.get(fn_name).cloned().filter(|v|v.len()==param_len).unwrap_or_else(||vec![false;param_len])
  }
 };
 let mut result=Vec::new();let mut returns=Vec::new();
 if dce.is_some(){
  let pre_dce_nf=infer_non_faulting_functions(pre_dce_program);
  for item in &pre_dce_program.items{
   let Item::Function(orig_f)=item else{continue;};
   if orig_f.name==CODE_APPLY{continue;}
   if let Some(dce_f)=functions.iter().copied().find(|df|df.name==orig_f.name){
    if orig_f.body!=dce_f.body{
     let _=lower_entry(orig_f,pre_dce_program,(&signatures,&shape_cache,&pre_dce_nf),captures.get(&orig_f.name).map(Vec::as_slice),retains(&orig_f.name),actor_vm,&[],vec![false;orig_f.params.len()])?;
    }
   }
  }
 }
 for f in &functions{
  let bp=borrowed_for(&f.name,f.params.len());
  let (lowered,sites)=lower_entry(f,program,(&signatures,&shape_cache,&non_faulting),captures.get(&f.name).map(Vec::as_slice),retains(&f.name),actor_vm,&[],bp)?;
  result.push(lowered);
  returns.extend(sites);
 }
 let optimizable=|f:&celc_parser::Function|!captures.contains_key(&f.name)&&retains(&f.name).is_none();
 for group in super::tail_calls::mutual_groups(&functions,|source,target|{
  let (source,target)=(functions[source],functions[target]);
  optimizable(source)&&optimizable(target)&&signatures[&source.name].result==signatures[&target.name].result
 }){
  // Each public entry keeps its signature. Only cyclic tail edges inside
  // its merged body jump across functions; other calls still use the stack.
  let mut blocks=1;let mut registers=0;let mut operations=0;
  for &index in &group{
   let original=&result[index];
   blocks+=original.blocks.len();
   registers+=original.kinds.len()+original.parameters.len();
   operations+=original.blocks.iter().map(|block|block.operations.len()).sum::<usize>()+original.parameters.len();
  }
  if blocks>MAX_BLOCKS||registers>MAX_REGS||operations>MAX_OPS{continue;}
  let combined=group.iter().map(|&index|{
   let partners=group.iter().copied().filter(|&peer|peer!=index).map(|peer|functions[peer]).collect::<Vec<_>>();
   let bp=borrowed_for(&functions[index].name,functions[index].params.len());
   lower_entry(functions[index],program,(&signatures,&shape_cache,&non_faulting),None,None,actor_vm,&partners,bp).map(|(function,_)|function)
  }).collect::<Result<Vec<_>>>();
  // The original functions have already passed verification. A size or
  // control-flow limit on the combined graph cannot reject valid source.
  if let Ok(combined)=combined{
   for (index,function) in group.into_iter().zip(combined){
    result[index]=function;
   }
  }
 }
 // A shared terminal cleanup is optional: preserve the verified original
 // if any SSA, resource, or profile constraint rejects the transformation.
 for f in &mut result{
  if retains(&f.name).is_none(){
   if let Some(shared)=crate::cleanup_merge::share(f){
    if verify(&shared,&signatures).is_ok(){*f=shared;}
   }
  }
 }
 Ok((result,returns))
}
#[allow(clippy::too_many_arguments)]
fn lower_entry(
 f:&celc_parser::Function,program:&Program,context:(&HashMap<String,Signature>,&ShapeCache,&HashSet<String>),
 captures:Option<&[String]>,retained:Option<&[String]>,actor_vm:bool,partners:&[&celc_parser::Function],
 borrowed_params:Vec<bool>,
 )->Result<(Function,Vec<session::ReturnSite>)>{
  let (signatures,shape_cache,non_faulting)=context;
  let signature=signatures.get(&f.name).expect("indexed signature").clone();
  let recoverable=captures.is_some();
  let capture_names=captures.unwrap_or_default().to_vec();
  
  let mut seen=HashSet::new();
  let mut captured=Vec::new();
  for name in &capture_names{
   if !seen.insert(name){
    return fail("duplicate Actor state capture name");
   }
   let param=f.params.iter().find(|p|p.name==*name)
    .ok_or_else(||Error(format!("Actor state capture is not a parameter: {name}")))?;
   captured.push(cached_shape(shape_cache,&param.ty,&program.types)?);
  }
  let fn_spans=program.spans.get(&f.name);
  let mut call_locs:HashMap<String,std::collections::VecDeque<SourceLoc>>=HashMap::new();
  if let Some(spans)=fn_spans{
   for (callee,loc) in &spans.calls{call_locs.entry(callee.clone()).or_default().push_back(*loc);}
  }
  let stmt_locs=fn_spans.map(|s|s.statements.iter().copied().collect()).unwrap_or_default();
  let decl_loc=fn_spans.map(|s|s.decl).filter(|l|l.line!=0);
  let file=fn_spans.map(|s|s.file.clone()).filter(|s|!s.is_empty());
  let mut builder=Lower{
   signature:signature.clone(),all:signatures,non_faulting,defs:&program.types,shape_cache,
   parameters:Vec::new(),kinds:Vec::new(),op_count:0,
   blocks:vec![BasicBlock{operations:Vec::new(),exit:None,fault_target:None}],
   block_can_fault:vec![false],
   current:Block(0),locals:HashMap::new(),loops:Vec::new(),
   capture_names,recoverable,actor_vm,
   retained:retained.map(|names|Retained{names:names.to_vec(),returns:Vec::new()}),
   tail_headers:HashMap::new(),
   locations:vec![Vec::new()],const_tables:Vec::new(),
   call_locs,stmt_locs,decl_loc,current_loc:decl_loc,
   fault_frames:Vec::new(),current_fault_frame:None,try_cleanups:Vec::new(),saw_diverging_expr:false,
  };
  for (p,ty) in f.params.iter().zip(&signature.parameters){
   let r=builder.reg(ty.clone())?;
   builder.parameters.push(r);
   if builder.locals.insert(p.name.clone(),r).is_some(){
    return fail("duplicate nested native parameter");
   }
  }
  if !recoverable&&builder.retained.is_none()&&(!partners.is_empty()||super::tail_calls::recursive_tail(f)){
   let primary=builder.tail_header(f,true)?;
   let entries=partners.iter().map(|peer|builder.tail_header(peer,false)).collect::<Result<Vec<_>>>()?;
   builder.exit(Exit::Jump(primary.0))?;
   for (function,(block,locals)) in std::iter::once(f).chain(partners.iter().copied()).zip(std::iter::once(primary).chain(entries)){
    builder.current=block;
    builder.locals=locals;
    builder.lower_function_body(function)?;
   }
  }else{
   builder.lower_function_body(f)?;
  }
  let returns=builder.retained.take().map_or_else(Vec::new,|retained|retained.returns);
  let saw_diverging=builder.saw_diverging_expr;
  let mut lowered=Function{
   name:f.name.clone(),signature,
   parameters:builder.parameters,kinds:builder.kinds,blocks:builder.blocks,
   captures:captured,recoverable,file,locations:builder.locations,const_tables:builder.const_tables,
   borrowed_params,
  };
  if saw_diverging{
   crate::simplify_cfg::prune_unreachable_and_compact(&mut lowered);
  }
  verify(&lowered,signatures)?;
  Ok((lowered,returns))
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn length_of_unfiltered_copy_comprehension_uses_direct_len(){
  for source in [
   "f(xs: Vec<i64>): u64 -> len([x || x <- xs]).",
   "f(xs: [i64;4]): u64 -> len([1 || x <- xs]).",
   "f(xs: Binary): u64 -> len([x || <<x>> <= xs]).",
   "f(xs: Map<i64,i64>): u64 -> len([v || k := v <- xs]).",
  ]{
   let functions=lower(&parse(source).unwrap()).unwrap();
   let f=functions.iter().find(|f|f.name=="f").unwrap();
   let ops=f.blocks.iter().flat_map(|b|&b.operations).collect::<Vec<_>>();
   assert_eq!(ops.iter().filter(|op|matches!(op,Op::Len{..})).count(),1,"{source}");
   assert!(!ops.iter().any(|op|matches!(op,Op::Index{..}|Op::VecNew{..})),"{source}");
  }
 }
 #[test]
 fn length_of_filtered_comprehension_still_evaluates_predicate(){
  let functions=lower(&parse("f(xs: Vec<i64>): u64 -> len([x || x <- xs, x > 0]).").unwrap()).unwrap();
  let f=functions.iter().find(|f|f.name=="f").unwrap();
  assert!(f.blocks.iter().flat_map(|b|&b.operations).any(|op|matches!(op,Op::Index{..})));
 }

 #[test]
 fn mutual_tail_cycles_lower_to_typed_edges_instead_of_calls(){
  let program=parse(r#"
   first(n:u64) -> if n>0 -> second(n-1,true) end.
   second(n:u64,ready:bool) -> if ready andalso n>0 -> first(n-1) end.
   main() -> first(100000).
  "#).unwrap();
  assert!(crate::needs_recursive_values(&program));
  let functions=lower(&program).unwrap();
  for function in &functions[..2]{
   assert!(function.blocks.iter().flat_map(|block|&block.operations).any(|operation|matches!(operation,Op::Phi{..})));
   assert!(!function.blocks.iter().flat_map(|block|&block.operations).any(|operation|
    matches!(operation,Op::Call{..}|Op::CallUnit{..})));
  }
  assert!(functions[2].blocks.iter().flat_map(|block|&block.operations).any(|operation|
   matches!(operation,Op::CallUnit{name,..}if name=="first")));
 }
 #[test]
 fn arrays_snapshot_slices_and_text_operations_lower_to_typed_values(){
  let program=parse(r#"
   struct Bucket{values:[u64;3]}
   position():i64 -> return 1.
   replacement():u64 -> return 9.
   snapshot():[u64] ->
    bucket:Bucket=Bucket{values:[1,2,3]},
    bucket.values[position()]+=replacement(),
    view:[u64]=bucket.values[0..2],
    bucket.values[0]=7,
    return view
   .
   text(value:String):String ->
    joined:String=str_concat(value,"中"),
    return joined[0..str_len(joined)]
   .
   main():u64 ->
    view:[u64]=snapshot(),
    value:String=text("你"),
    print(value),
    print_bool(str_eq(value,"你中")),
    print_bool(value!=""),
    return len(view)+str_len(value)
   .
  "#).unwrap();
  let functions=lower(&program).unwrap();
  let snapshot=functions.iter().find(|f|f.name=="snapshot").unwrap();
  let ops=snapshot.blocks.iter().flat_map(|b|&b.operations).collect::<Vec<_>>();
  let calls=ops.iter().filter_map(|op|match op{Op::Call{name,..}=>Some(name.as_str()),_=>None}).collect::<Vec<_>>();
  assert_eq!(calls,["position","replacement"]);
  let index=ops.iter().find_map(|op|match op{Op::Index{index,..}=>Some(*index),_=>None}).unwrap();
  assert!(ops.iter().any(|op|matches!(op,Op::WithIndex{index:used,..} if *used==index)));
  assert!(ops.iter().any(|op|matches!(op,Op::Slice{..})));
  assert!(ops.iter().any(|op|matches!(op,Op::WithField{..})));
  let text=functions.iter().find(|f|f.name=="text").unwrap();
  assert_eq!(text.signature.result,Some(ValueShape::HeapText));
  assert!(text.blocks.iter().flat_map(|b|&b.operations).any(|op|matches!(op,Op::TextConcat{..})));
 }
 #[test]
 fn sequence_operations_reject_wrong_elements_bounds_sources_and_intrinsic_shadowing(){
  for source in [
   "main() -> a:[u64;2]=[1].",
   "main() -> a:[u64;2]=[1,true].",
   "main() -> a:[u64;2]=[1,2],n:u64=a[true].",
   "main() -> text:String=\"abc\",n:u64=text[0].",
   "main() -> a:[u64;2]=[1,2],s:[u64]=a[true..1].",
   "main() -> str_slice(7,0,1).",
   "main() -> str_concat(\"a\",false).",
   "main() -> len(7).",
   "main() -> str_len([1,2]).",
   "len(value:u64):u64 -> return value.",
   "str_eq(a:u64,b:u64):bool -> return true.",
  ]{
   assert!(lower(&parse(source).unwrap()).is_err(),"accepted {source}");
  }
  let large=format!("main() -> print(\"{}\").","x".repeat(crate::sum_layout::MAX_HEAP_BYTES+1));
  assert!(lower(&parse(&large).unwrap()).is_ok());
 }
 #[test]
 fn zero_length_arrays_and_inferred_sequence_literals_keep_exact_shapes(){
  let functions=lower(&parse("empty():[u64;0] -> a:[u64;0]=[],return a. main():u64 -> a=[1,2],s=a[..],return len(empty())+len(s).").unwrap()).unwrap();
  assert_eq!(functions[0].signature.result,Some(ValueShape::Array(Box::new(ValueShape::U64),0)));
  assert!(functions[0].blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Array{elements,..} if elements.is_empty())));
 }
 #[test]
 fn named_struct_fields_enum_payloads_and_loop_phis_lower_to_typed_ssa(){
  let source=r#"
   struct Inner{count:u64,active:bool}
   struct Outer{inner:Inner,tag:u64}
   enum Choice{Empty,Point(Outer),Number(u64)}
   first():u64 -> return 3.
   second():Inner -> return Inner{active:true,count:7}.
   make():Outer -> return Outer{tag:first(),inner:second()}.
   run(flag:bool):Choice ->
    value:Outer=make(),
    if flag -> begin value.inner.count+=2 end; _ -> begin
     value=Outer{inner:Inner{count:9,active:false},tag:8}
     end end,
    n:u64=0,
    while n<2{value.inner.count+=1,n+=1},
    return Choice::Point(value)
   .
   inspect(value:Choice):u64 ->
    case value of
     Choice::Empty -> begin return 0 end;
     Choice::Point(point) -> begin return point.inner.count end;
     Choice::Number(number) -> begin return number end
    end
   .
   main():u64 -> return inspect(run(true)).
  "#;
  let functions=lower(&parse(source).unwrap()).unwrap();
  let make=functions.iter().find(|f|f.name=="make").unwrap();
  let calls=make.blocks.iter().flat_map(|b|&b.operations).filter_map(|op|
   match op{Op::Call{name,dest,..}=>Some((name.as_str(),*dest)),_=>None}
  ).collect::<Vec<_>>();
  assert_eq!(calls.iter().map(|(name,_)|*name).collect::<Vec<_>>(),["first","second"]);
  assert!(make.blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Record{fields,..} if fields==&vec![calls[1].1,calls[0].1])
  ));
  let run=functions.iter().find(|f|f.name=="run").unwrap();
  let ops=run.blocks.iter().flat_map(|b|&b.operations).collect::<Vec<_>>();
  assert!(ops.iter().any(|op|matches!(op,Op::WithField{..})));
  assert!(ops.iter().any(|op|matches!(op,Op::Phi{dest,..}
   if matches!(run.kinds[dest.0],ValueShape::Struct{..}))));
  assert!(ops.iter().any(|op|matches!(op,Op::Make{variant:SumVariant::Named(1),..})));
  let inspect=functions.iter().find(|f|f.name=="inspect").unwrap();
  assert!(inspect.blocks.iter().flat_map(|b|&b.operations).any(|op|
   matches!(op,Op::Extract{variant:SumVariant::Named(1),..})
  ));
 }
 #[test]
 fn named_aggregate_profile_rejects_wrong_nominal_types_fields_and_patterns(){
  for source in [
   "struct A{x:u64} struct B{x:u64} bad():A -> return B{x:1}.",
   "struct A{x:u64,y:bool} bad():A -> return A{x:1}.",
   "struct A{x:u64,y:bool} fn bad()->A{return A{x:1,x:2};}",
   "struct A{x:u64} bad():A -> return A{y:1}.",
   "struct A{x:u64} bad() -> a:A=A{x:1},a.x=false.",
   "struct A{x:u64} bad() -> a:A=A{x:1},a.y=2.",
   "struct A{x:u64} bad():bool -> a:A=A{x:1},return a==a.",
   "enum A{Empty,Value(u64)} enum B{Empty,Value(u64)} bad():A -> return B::Empty.",
   "enum A{Empty,Value(u64)} bad():A -> return A::Value(false).",
   "enum A{Empty,Value(u64)} bad():A -> return A::Value.",
   "enum A{Empty,Value(u64)} bad(a:A):u64 -> case a of A::Empty -> begin return 0 end end.",
   "enum A{Empty,Value(u64)} bad(a:A):u64 -> case a of A::Empty -> begin return 0 end; A::Empty -> begin return 1 end; A::Value(x) -> begin return x end end.",
  ]{
   if let Ok(program)=parse(source){
    assert!(lower(&program).is_err(),"accepted {source}");
   }
  }
 }
 #[test]
 fn enum_match_fallthrough_merges_struct_and_enum_locals_without_leaking_bindings(){
  let source=r#"
   struct Point{x:u64}
   enum Choice{Empty,Value(Point),Count(u64)}
   run(value:Choice):u64 ->
    point:Point=Point{x:0},
    selected:Choice=Choice::Empty,
    case value of
     Choice::Empty -> begin point.x=1,selected=Choice::Count(2) end;
     Choice::Value(inner) -> begin point=inner,selected=Choice::Value(inner) end;
     Choice::Count(number) -> begin return number end
    end,
    print_u64(point.x),
    case selected of
     Choice::Empty -> begin return 0 end;
     Choice::Value(inner) -> begin return inner.x end;
     Choice::Count(number) -> begin return number end
    end
   .
   main():u64 -> return run(Choice::Empty).
  "#;
  let functions=lower(&parse(source).unwrap()).unwrap();
  let run=&functions[0];
  let phis=run.blocks.iter().flat_map(|b|&b.operations).filter_map(|op|
   match op{Op::Phi{dest,..}=>Some(&run.kinds[dest.0]),_=>None}
  ).collect::<Vec<_>>();
  assert!(phis.iter().any(|kind|matches!(kind,ValueShape::Struct{..})));
  assert!(phis.iter().any(|kind|matches!(kind,ValueShape::Enum{..})));
  let leaked=source.replace("print_u64(point.x)","print_u64(inner.x)");
  assert!(lower(&parse(&leaked).unwrap()).is_err());
 }
 #[test]
 fn numeric_output_intrinsics_are_typed_reserved_unit_calls(){
  let program=parse("struct Point{x:i64,flag:bool} main() -> p:Point=Point{x:-3,flag:true},print_i64(p.x),print_u64(18446744073709551615),print_bool(p.flag).").unwrap();
  let functions=lower(&program).unwrap();
  let names=functions[0].blocks.iter().flat_map(|b|&b.operations).filter_map(|op|
   match op{Op::CallUnit{name,..}=>Some(name.as_str()),_=>None}
  ).collect::<Vec<_>>();
  assert_eq!(names,["print_i64","print_u64","print_bool"]);
  for source in [
   "print_u64(value:u64) -> {}.",
   "main() -> print_i64(true).",
   "main():i64 -> return print_i64(1).",
  ]{assert!(lower(&parse(source).unwrap()).is_err());}
 }
 #[test]
 fn verifier_rejects_forged_record_field_and_update_instructions(){
  let program=parse("struct Point{x:u64,active:bool} main():u64 -> p:Point=Point{x:7,active:true},p.x=9,return p.x.").unwrap();
  let functions=lower(&program).unwrap();
  let all=symbols(&functions);
  let function=&functions[0];
  for which in 0..4{
   let mut forged=function.clone();
   let op=forged.blocks.iter_mut().flat_map(|b|&mut b.operations).find(|op|
    matches!((which,op),(0,Op::Record{..})|(1,Op::Field{..})|
     (2,Op::WithField{..})|(3,Op::Record{..}))
   ).unwrap();
   match op{
    Op::Record{fields,..} if which==0=>{fields.pop();},
    Op::Record{fields,..}=>fields.swap(0,1),
    Op::Field{index,..}=>*index=99,
    Op::WithField{index,..}=>*index=1,
    _=>unreachable!(),
   }
   assert!(verify(&forged,&all).is_err());
  }
  let mut forged=function.clone();
  let later=forged.blocks.iter().flat_map(|b|&b.operations).find_map(|op|
   match op{Op::Const{dest,value:Value::U64(9)}=>Some(*dest),_=>None}
  ).unwrap();
  let op=forged.blocks.iter_mut().flat_map(|b|&mut b.operations)
   .find(|op|matches!(op,Op::Record{..})).unwrap();
  let Op::Record{fields,..}=op else{unreachable!()};
  fields[0]=later;
  assert!(verify(&forged,&all).unwrap_err().0.contains("precedes same-block definition"));
  let mut forged=function.clone();
  let op=forged.blocks.iter_mut().flat_map(|b|&mut b.operations)
   .find(|op|matches!(op,Op::WithField{..})).unwrap();
  let Op::WithField{dest,source,..}=op else{unreachable!()};
  *dest= *source;
  assert!(verify(&forged,&all).unwrap_err().0.contains("defined multiple times"));
 }
 #[test]
 fn record_and_qualified_enum_locals_can_infer_their_nominal_type(){
  let program=parse("struct Point{x:u64} enum Choice{Empty,Value(Point)} main():u64 -> p=Point{x:7},c=Choice::Value(p),case c of Choice::Empty -> begin return 0 end; Choice::Value(inner) -> begin return inner.x end end.").unwrap();
  assert!(lower(&program).is_ok());
  let untyped=parse("main() -> value=Some(1).").unwrap();
  assert!(lower(&untyped).is_err());
 }
 fn symbols(functions:&[Function])->HashMap<String,Signature>{
  functions.iter().map(|f|(f.name.clone(),f.signature.clone())).collect()
 }
 #[test]
 fn implicit_tail_returns_preserve_recursive_and_scalar_result_types(){
  let program=parse(r#"
   wrap(value:u64):Option<Result<u64,bool>> -> Some(Ok(value)).
   forward(value:u64):Option<Result<u64,bool>> -> wrap(value).
   local(value:Option<Result<u64,bool>>):Option<Result<u64,bool>> ->
    result:Option<Result<u64,bool>>=value,
    result
   .
   difference(value:u64):u64 -> value-7.
   empty():Option<Result<u64,bool>> -> None.
   explicit_empty():Option<Result<u64,bool>> -> return None.
  "#).unwrap();
  let functions=lower(&program).unwrap();
  let table=symbols(&functions);
  for f in &functions{
   verify(f,&table).unwrap();
   assert!(f.blocks.iter().any(|block|matches!(block.exit,Some(Exit::Return(_)))));
  }
 }
 #[test]
 fn copy_only_actor_cleanup_suffix_can_share_captured_return(){
  let program=parse(r#"
   clean(v: u64) -> print_u64(v).
   update(current: u64, flag: bool): u64 ->
    defer clean(10),
    defer clean(20),
    defer clean(30),
    if flag -> current = 1, return current;
       _ -> current = 2, return current
    end.
  "#).unwrap();
  let captures=HashMap::from([("update".into(),vec!["current".into()])]);
  let functions=lower_vm_with_captures(&program,&captures).unwrap();
  let f=functions.iter().find(|f|f.name=="update").unwrap();
  verify(f,&symbols(&functions)).unwrap();
  assert_eq!(f.blocks.iter().filter(|b|matches!(b.exit,Some(Exit::ReturnCaptured{..}))).count(),1);
 }
 #[test]
 fn implicit_tail_return_captures_updated_actor_state(){
  let program=parse(r#"
   update(current:Option<Result<u64,bool>>,next:Option<Result<u64,bool>>):Option<Result<u64,bool>> ->
    current=next,
    current
   .
  "#).unwrap();
  let captures=HashMap::from([("update".into(),vec!["current".into()])]);
  let f=lower_with_captures(&program,&captures).unwrap().remove(0);
  assert_eq!(f.blocks.last().unwrap().exit,Some(Exit::ReturnCaptured{
   reply:Some(f.parameters[1]),values:vec![f.parameters[1]],
  }));
 }
 #[test]
 fn nested_blocks_do_not_inherit_function_tail_return(){
   let program=parse(r#"
    helper():i64 -> return 7.
    value(flag:bool):Option<Result<i64,bool>> ->
     if flag -> begin helper() end; _ -> begin helper() end end,
     begin helper() end,
     Some(Ok(7)).
   "#).unwrap();
   let functions=lower(&program).unwrap();
  let f=&functions[1];
  // Discarded calls in the branches/block must all join the one tail
  // return, rather than returning the helper's i64 as a recursive sum.
  assert_eq!(f.blocks.iter().filter(|b|matches!(b.exit,Some(Exit::Return(_)))).count(),1);
  for source in [
   "wrong():Option<Result<i64,bool>> -> Some(Ok(true)).",
   "wrong_none():Result<i64,bool> -> None.",
   "missing():Option<Result<i64,bool>> -> {}.",
   "unreachable():Option<Result<i64,bool>> -> return None(),None().",
  ]{
   assert!(lower(&parse(source).unwrap()).is_err(),"accepted {source}");
  }
 }
 #[test]
 fn captured_actor_state_return_uses_live_ssa_versions_on_each_branch(){
  let program=parse(
   "save(current:Option<Result<u64,bool>>,active:bool,     next:Option<Result<u64,bool>>):Option<Result<u64,bool>> ->     current=next, if active  -> begin return current end;      _ -> begin return Some(Err(false)) end end ."
  ).unwrap();
  let captures=HashMap::from([(
   "save".to_owned(),vec!["current".to_owned(),"active".to_owned()]
  )]);
  let f=lower_with_captures(&program,&captures).unwrap()
   .into_iter().next().unwrap();
  assert_eq!(f.captures,vec![
   ValueShape::Option(Box::new(ValueShape::Result(
    Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
   ))),
   ValueShape::Bool
  ]);
  let captured=f.blocks.iter().filter_map(|block|match &block.exit{
   Some(Exit::ReturnCaptured{reply,values})=>Some((reply,values)),
   _=>None,
  }).collect::<Vec<_>>();
  assert_eq!(captured.len(),2);
  assert!(captured.iter().all(|(reply,values)|
   reply.is_some()&&values.len()==2
  ));
  assert!(captured.iter().all(|(_,values)|values[0]!=f.parameters[0]));
  let table=HashMap::from([(f.name.clone(),f.signature.clone())]);
  verify(&f,&table).unwrap();
 }
 #[test]
 fn forged_actor_capture_returns_are_rejected(){
  let program=parse(
   "update(value:Option<u64>):Option<u64> -> return value."
  ).unwrap();
  let captures=HashMap::from([(
   "update".into(),vec!["value".into()]
  )]);
  let f=lower_with_captures(&program,&captures).unwrap().remove(0);
  let table=HashMap::from([(f.name.clone(),f.signature.clone())]);
  let mut corrupted=f.clone();
  for block in &mut corrupted.blocks{
   if let Some(Exit::ReturnCaptured{values,..})=&mut block.exit{
    values.clear();
   }
  }
  assert!(verify(&corrupted,&table).is_err());
  let mut corrupted=f.clone();
  corrupted.captures[0]=ValueShape::Bool;
  assert!(verify(&corrupted,&table).is_err());
  let mut corrupted=f.clone();
  for block in &mut corrupted.blocks{
   if let Some(Exit::ReturnCaptured{values,..})=&mut block.exit{
    values[0]=Reg(usize::MAX);
   }
  }
  assert!(verify(&corrupted,&table).is_err());
  let duplicate=HashMap::from([(
   "update".into(),vec!["value".into(),"value".into()]
  )]);
  assert!(lower_with_captures(&program,&duplicate).is_err());
  let missing=HashMap::from([(
   "update".into(),vec!["undeclared".into()]
  )]);
  assert!(lower_with_captures(&program,&missing).is_err());
  let unknown=HashMap::from([(
   "nonexistent".into(),vec!["value".into()]
  )]);
  assert!(lower_with_captures(&program,&unknown).is_err());
 }
 #[test]
 fn recursive_constructor_pattern_and_cross_function_call_lower_to_typed_ssa(){
  let source=r#"
   choose(v:Option<Result<u64,bool>>):Option<Result<u64,bool>> ->
    case v of
     Some(inner) -> begin
      case inner of
       Ok(number) -> begin return Some(Ok(number)) end;
       Err(reason) -> begin return Some(Err(reason)) end
      end
     end;
     None -> begin return None() end
    end
   .
   main():Option<Result<u64,bool>> ->
    value:Option<Result<u64,bool>>=Some(Ok(18446744073709551615)),
    return choose(value)
   .
  "#;
  let lowered=lower(&parse(source).unwrap()).unwrap();
  let signatures=symbols(&lowered);
  for f in &lowered{verify(f,&signatures).unwrap();}
  let choose=lowered.iter().find(|f|f.name=="choose").unwrap();
  assert_eq!(choose.signature.parameters[0],choose.signature.result.clone().unwrap());
  assert!(choose.blocks.iter().flat_map(|b|b.operations.iter())
   .any(|o|matches!(o,Op::Extract{..})));
  let main=lowered.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().flat_map(|b|b.operations.iter())
   .any(|o|matches!(o,Op::Call{name,..} if name=="choose")));
  assert!(main.blocks.iter().flat_map(|b|b.operations.iter())
   .any(|o|matches!(o,Op::Make{..})));
 }
 #[test]
 fn if_merge_creates_real_phi_for_recursive_sum_registers(){
  let source=r#"
   build_result(flag:bool):Option<Result<u64,bool>> ->
    value:Option<Result<u64,bool>>=None(),
    if flag -> begin
     value=Some(Ok(7))
     end; _ -> begin
     value=Some(Err(true))
     end end,
    return value
   .
   main():Option<Result<u64,bool>> -> return build_result(true).
  "#;
  let lowered=lower(&parse(source).unwrap()).unwrap();
  let build_result=lowered.iter().find(|f|f.name=="build_result").unwrap();
  let phi=build_result.blocks.iter().flat_map(|b|b.operations.iter())
   .find_map(|o|match o{Op::Phi{dest,sources}=>Some((*dest,sources)),_=>None})
   .expect("nested sum needs a real typed phi");
  assert_eq!(phi.1.len(),2);
  assert_eq!(build_result.kinds[phi.0.0],
   ValueShape::Option(Box::new(ValueShape::Result(
    Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
   ))));
  verify(build_result,&symbols(&lowered)).unwrap();
 }
 #[test]
 fn checked_math_and_short_circuit_bool_lower_to_typed_ssa(){
  let src=r#"
   evaluate(x:i64,y:i64):Option<Result<i64,bool>> ->
    total:i64=x+y*2,
    if total>=0 andalso not (x==y) -> begin
     return Some(Ok(total/2))
     end; _ -> begin
     return Some(Err(false))
     end end
   .
   main():Option<Result<i64,bool>> -> return evaluate(9,1).
  "#;
  let functions=lower(&parse(src).unwrap()).unwrap();
  let evaluate=functions.iter().find(|f|f.name=="evaluate").unwrap();
  let ops=evaluate.blocks.iter().flat_map(|b|b.operations.iter())
   .collect::<Vec<_>>();
  assert!(ops.iter().any(|o|matches!(o,Op::Binary{op:Binary::Multiply,..})));
  assert!(ops.iter().any(|o|matches!(o,Op::Binary{op:Binary::Add,..})));
  assert!(ops.iter().any(|o|matches!(o,Op::Binary{op:Binary::GreaterEqual,..})));
  assert!(ops.iter().any(|o|matches!(o,Op::Binary{op:Binary::Divide,..})));
  assert!(ops.iter().any(|o|matches!(o,Op::Unary{op:Unary::Not,..})));
  assert!(ops.iter().any(|o|matches!(o,Op::Phi{..})));
  verify(evaluate,&symbols(&functions)).unwrap();
 }
 #[test]
 fn nested_while_break_continue_keep_loop_carried_scalar_and_sum_versions(){
  let src=r#"
   iterate(limit:u64):Option<Result<u64,bool>> ->
    counter:u64=0,
    value:Option<Result<u64,bool>>=None(),
    while counter<limit{
     counter+=1,
     if counter==2 -> begin continue end end,
     value=Some(Ok(counter)),
     if counter==5 -> begin break end end
    },
    return value
   .
   main():Option<Result<u64,bool>> -> return iterate(9).
  "#;
  let functions=lower(&parse(src).unwrap()).unwrap();
  let func=functions.iter().find(|f|f.name=="iterate").unwrap();
  let phis=func.blocks.iter().flat_map(|b|b.operations.iter())
   .filter(|op|matches!(op,Op::Phi{..})).count();
  assert!(phis>=4,"loop header/exit must merge scalar and sum versions");
  assert!(func.blocks.iter().flat_map(|b|b.operations.iter()).any(|op|
   matches!(op,Op::Binary{op:Binary::Less,..})
  ));
  verify(func,&symbols(&functions)).unwrap();
 }
 #[test]
 fn nested_while_supports_condition_with_short_circuit_and_early_return(){
  let src=r#"
   run(limit:u64):Option<Result<u64,bool>> ->
    index:u64=0,
    while index<limit andalso index<10{
     if index==4 -> begin return Some(Err(true)) end end,
     index+=1
    },
    return Some(Ok(index))
   .
   main():Option<Result<u64,bool>> -> return run(8).
  "#;
  let functions=lower(&parse(src).unwrap()).unwrap();
  let func=functions.iter().find(|f|f.name=="run").unwrap();
  assert!(func.blocks.iter().flat_map(|b|b.operations.iter()).any(|op|
   matches!(op,Op::Phi{..})
  ));
  verify(func,&symbols(&functions)).unwrap();
 }
 #[test]
 fn positive_integer_literals_in_comparisons_adopt_u64_variable_type(){
  let source=r#"
   test(n:u64):Option<Result<u64,bool>> ->
    if (1+n)<10 -> begin return Some(Ok(n)) end;
     _ -> begin return Some(Err(false)) end end
   .
   main():Option<Result<u64,bool>> -> return test(8).
  "#;
  let lowered=lower(&parse(source).unwrap()).unwrap();
  let function=lowered.iter().find(|f|f.name=="test").unwrap();
  verify(function,&symbols(&lowered)).unwrap();
  assert!(function.blocks.iter().flat_map(|b|b.operations.iter()).any(
   |o|matches!(o,Op::Binary{op:Binary::Less,..})
  ));
 }
 #[test]
 fn nested_numeric_profile_rejects_mixed_signedness_and_wrong_unary_types(){
  for source in [
   "main():Option<Result<u64,bool>> -> x:u64=7,y:i64=-1,z:u64=x+y,return Some(Ok(z)).",
   "main():Option<Result<u64,bool>> -> x:u64=7,z:u64=-x,return Some(Ok(z)).",
   "main():Option<Result<u64,bool>> -> x:bool=true,z:bool=x<false,return Some(Ok(7)).",
   "main():Option<Result<u64,bool>> -> break,return Some(Ok(7)).",
   "main():Option<Result<u64,bool>> -> continue,return Some(Ok(7)).",
  ]{
   assert!(lower(&parse(source).unwrap()).is_err(),"{source}");
  }
 }
 #[test]
 fn forged_recursive_abi_and_ssa_are_rejected(){
  let functions=lower(&parse(
   "main():Option<Result<u64,bool>> -> return Some(Ok(7))."
  ).unwrap()).unwrap();
  let table=symbols(&functions);
  let mut forged=functions[0].clone();
  forged.signature.result=Some(ValueShape::Option(
   Box::new(ValueShape::U64)
  ));
  assert!(verify(&forged,&table).is_err());
  let mut forged=functions[0].clone();
  forged.blocks[0].operations.push(Op::Extract{
   dest:Reg(0),source:Reg(0),variant:SumVariant::Some
  });
  assert!(verify(&forged,&table).is_err());
  let mut forged=functions[0].clone();
  forged.blocks[0].exit=Some(Exit::Return(Reg(usize::MAX)));
  assert!(verify(&forged,&table).is_err());
 }
 #[test]
 fn nested_profile_fails_closed_on_bad_signatures_or_paths(){
  for source in [
   "main():Option<Result<u64,bool>> -> return Some(Ok(false)).",
   "main():Option<Result<u64,bool>> -> return Some(Err(7)).",
   "main():Option<Result<u64,bool>> -> return None(7).",
   "main():Option<Result<u64,bool>> -> x:Option<Result<u64,bool>>=None(),return x.",
  ]{
   let parsed=parse(source).unwrap();
   if source.contains("x:"){
    assert!(lower(&parsed).is_ok());continue;
   }
   assert!(lower(&parsed).is_err(),"{source}");
  }
  assert!(lower(&parse(
   "f(value:Option<Result<u64,bool>>):u64 -> case value of Some(inner) -> begin return 1 end end."
  ).unwrap()).is_err());
  assert!(lower(&parse(
   "f(value:Option<Result<u64,bool>>):u64 -> case value of None -> begin return 0 end; Some(inner) -> begin return 1 end; _ -> begin return 2 end end."
  ).unwrap()).is_err());
 }
 #[test]
 fn unit_helpers_are_not_represented_as_fake_ssa_values(){
  let source=r#"
   touch(x:Option<Result<u64,bool>>) ->
    case x of
     Some(inner) -> begin return end;
     None -> begin return end
    end
   .
   main() ->
    value:Option<Result<u64,bool>>=Some(Ok(7)),
    touch(value)
   .
  "#;
  let functions=lower(&parse(source).unwrap()).unwrap();
  let main=functions.iter().find(|f|f.name=="main").unwrap();
  assert!(main.blocks.iter().flat_map(|b|b.operations.iter())
   .any(|o|matches!(o,Op::CallUnit{name,..} if name=="touch")));
  assert!(main.blocks.iter().any(|b|b.exit==Some(Exit::ReturnUnit)));
 }

 #[test]
 fn try_catch_after_lowers_verified_ssa_fault_edges_and_roundtrips_cexe() {
  let program = parse(r#"
   risky(x: i64): i64 -> 100 / x.
   run(x: i64): i64 ->
    acc = 10,
    res = try
     acc = acc + risky(x),
     acc
    of
     v when v > 20 -> v + 1;
     v -> v
    catch
     'error':'badarith' -> acc + 500;
     _:'boom' -> 0
    after
     print_i64(acc)
    end,
    res + acc.
   non_faulting_defer(flag: bool): i64 ->
    defer print("A"),
    defer print("B"),
    if flag -> return 1 end,
    return 2.
  "#).unwrap();
  let functions = lower(&program).unwrap();
  let mut table = intrinsic_signatures();
  table.extend(symbols(&functions));
  for f in &functions {
   verify(f, &table).unwrap();
  }
  let run_fn = functions.iter().find(|f| f.name == "run").unwrap();
  assert!(run_fn.blocks.iter().any(|b| b.fault_target.is_some()));
  let encoded = crate::exec_wire::encode_sync_functions(&functions, true).unwrap();
  let decoded = crate::exec_wire::decode_sync_functions(&encoded).unwrap();
  let decoded_run = decoded.iter().find(|f| f.name == "run").unwrap();
  assert_eq!(
   run_fn.blocks.iter().map(|b| b.fault_target).collect::<Vec<_>>(),
   decoded_run.blocks.iter().map(|b| b.fault_target).collect::<Vec<_>>(),
  );
  let nf = functions.iter().find(|f| f.name == "non_faulting_defer").unwrap();
  assert!(nf.blocks.iter().all(|b| b.fault_target.is_none()));
 }

 #[test]
 fn match_arms_trap_inside_try_uses_pre_match_locals(){
  let program=parse(r#"
   f(opt: Option<u64>): u64 ->
    x: u64 = 2,
    y = try
     case opt of
      Some(v) -> if x == 2 -> x = v; _ -> x = 0 end;
      None -> if x == 2 -> x = 1 end
     end,
     x
    catch
     _ -> x
    end,
    return y
   .
  "#).unwrap();
  let functions=lower(&program).expect("lower try around exhaustive option match mutating outer local");
  assert!(functions.iter().any(|f| f.name == "f"));
 }
}
