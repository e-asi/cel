//! Executable LLVM AOT for bounded, dynamically constructed recursive
//! Option/Result values. A private intra-image [N x i8] value ABI is
//! used; it is NOT stable for FFI, reload across CodeImages or C calls.
//! Each checked extract dynamically proves the selected variant before
//! reading any payload bytes. Unsupported nested sizes fail closed.
use std::collections::{HashMap,HashSet};
use celc_mir::nested::{self,Function,Signature,Op,Exit,Reg,Binary,Unary};
use celc_mir::sum_layout::{ValueShape,Value,SumVariant,FloatKind,FloatValue};
use celc_parser::Program;
use super::{CodegenError,Result,fail,symbol};
#[path="native_checkpoints.rs"]
pub mod checkpoints;
#[path="counted_vectors.rs"]
mod counted_vectors;
#[path="heap_snapshots.rs"]
mod heap_snapshots;
#[path="const_tables.rs"]
mod const_tables;
/// An individual nested Make/Extract expands into one LLVM operation
/// per inline byte. Bound the resulting LLVM text, not only the MIR
/// operation count, to avoid adversarial compile-time memory growth.
const MAX_NATIVE_IR_LINES:usize=250_000;
const OUTLINE_OWNERSHIP_AFTER:usize=4096;
pub(super) fn size(shape:&ValueShape)->Result<usize>{
 let size=shape.layout().map_err(|e|CodegenError(e.0))?.size;
 let limit=celc_parser::value_limits::max_inline_bytes().map_err(CodegenError)?;
 if size>limit{
  return fail(format!("recursive native inline type exceeds {limit}-byte codegen limit"));
 }
 Ok(size)
}
pub(super) fn ty(shape:&ValueShape)->Result<String>{
 Ok(match shape{
  ValueShape::I64|ValueShape::U64=>"i64".into(),
  ValueShape::Narrow(kind)=>format!("i{}",kind.bits()),
  ValueShape::Float(FloatKind::F32)=>"float".into(),
  ValueShape::Float(FloatKind::F64)=>"double".into(),
  ValueShape::Wide(_)=>"i128".into(),
  ValueShape::Char=>"i32".into(),
  ValueShape::Bool=>"i1".into(),
  ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>"ptr".into(),
  ValueShape::Option(_)|ValueShape::Result(_,_)|
  ValueShape::Struct{..}|ValueShape::Enum{..}|ValueShape::Text|
  ValueShape::Array(_,_)=>format!("[{} x i8]",size(shape)?),
 })
}
/// Native-only aggregate of a Handler reply followed by all state
/// versions. No pointer or struct return crosses the external C ABI.
fn return_ty(f:&Function)->Result<String>{
 if !f.recoverable{
  return match &f.signature.result{
   Some(shape)=>ty(shape),None=>Ok("void".into()),
  };
 }
 let mut kinds=vec!["i1".to_string()];
 kinds.extend(f.signature.result.iter().chain(&f.captures)
  .map(ty).collect::<Result<Vec<_>>>()?);
 Ok(format!("{{ {} }}",kinds.join(", ")))
}
fn reg(r:Reg)->String{format!("%r{}",r.0)}
/// Private process-local buffers. Payload capacity is bounded separately
/// from the 24-byte reference-count/length/capacity header.
fn heap_runtime()->String{
 let max_heap=celc_mir::sum_layout::max_heap_bytes().min((i64::MAX as usize)-24);
 r#"
declare ptr @malloc(i64)
declare void @free(ptr)
declare void @llvm.memset.p0.i64(ptr, i8, i64, i1 immarg)
declare void @llvm.memmove.p0.p0.i64(ptr, ptr, i64, i1 immarg)
declare i64 @llvm.ctlz.i64(i64, i1 immarg)
; Shared with the Vec allocations in the Rust value ABI. The header
; keeps the language-visible capacity, while storage grows geometrically.
define internal i64 @.cel.heap.vec.storage(i64 %cap, i64 %limit) {
entry:
  %round = icmp ule i64 %cap, %limit
  %positive = icmp ugt i64 %cap, 1
  %safe = icmp ule i64 %cap, 4611686018427387904
  %valid0 = and i1 %round, %positive
  %valid = and i1 %valid0, %safe
  br i1 %valid, label %rounded, label %original
rounded:
  %previous = sub i64 %cap, 1
  %leading = call i64 @llvm.ctlz.i64(i64 %previous, i1 true)
  %shift = sub i64 64, %leading
  %power = shl i64 1, %shift
  %fits = icmp ule i64 %power, %limit
  %storage = select i1 %fits, i64 %power, i64 %limit
  ret i64 %storage
original:
  ret i64 %cap
}
define internal ptr @.cel.heap.try.storage(i64 %len, i64 %cap, i64 %storage, i64 %stride, i64 %limit) {
entry:
  %pair = call { i64, i1 } @llvm.umul.with.overflow.i64(i64 %storage, i64 %stride)
  %bytes = extractvalue { i64, i1 } %pair, 0
  %overflow = extractvalue { i64, i1 } %pair, 1
  %nooverflow = xor i1 %overflow, true
  %byteok = icmp ule i64 %bytes, __MAX_HEAP_BYTES__
  %itemok = icmp ule i64 %storage, %limit
  %capok = icmp ule i64 %cap, %storage
  %lenok = icmp ule i64 %len, %cap
  %stridepositive = icmp ugt i64 %stride, 0
  ; Element stride is determined by the verified layout, not a 256-byte cap.
  %a = and i1 %nooverflow, %byteok
  %b = and i1 %itemok, %lenok
  %abc = and i1 %a, %b
  %ab = and i1 %abc, %capok
  %valid = and i1 %ab, %stridepositive
  br i1 %valid, label %allocate, label %bad
allocate:
  %total = add i64 %bytes, 24
  %memory = call ptr @malloc(i64 %total)
  %allocated = icmp ne ptr %memory, null
  br i1 %allocated, label %initialize, label %bad
initialize:
  store i64 1, ptr %memory, align 8
  %lenptr = getelementptr i8, ptr %memory, i64 8
  store i64 %len, ptr %lenptr, align 8
  %capptr = getelementptr i8, ptr %memory, i64 16
  store i64 %cap, ptr %capptr, align 8
  %data = getelementptr i8, ptr %memory, i64 24
  call void @llvm.memset.p0.i64(ptr align 1 %data, i8 0, i64 %bytes, i1 false)
  ret ptr %memory
bad:
  ret ptr null
}
define internal ptr @.cel.heap.alloc.storage(i64 %len, i64 %cap, i64 %storage, i64 %stride, i64 %limit) {
entry:
  %memory = call ptr @.cel.heap.try.storage(i64 %len, i64 %cap, i64 %storage, i64 %stride, i64 %limit)
  %allocated = icmp ne ptr %memory, null
  br i1 %allocated, label %done, label %bad
done:
  ret ptr %memory
bad:
  call void @llvm.trap()
  unreachable
}
define internal ptr @.cel.heap.alloc(i64 %len, i64 %cap, i64 %stride, i64 %limit) {
entry:
  %buffer = call ptr @.cel.heap.alloc.storage(i64 %len, i64 %cap, i64 %cap, i64 %stride, i64 %limit)
  ret ptr %buffer
}
define internal i64 @.cel.heap.length(ptr %memory, i64 %stride, i64 %limit) {
entry:
  %nonnull = icmp ne ptr %memory, null
  br i1 %nonnull, label %header, label %bad
header:
  %lenptr = getelementptr i8, ptr %memory, i64 8
  %len = load i64, ptr %lenptr, align 8
  %capptr = getelementptr i8, ptr %memory, i64 16
  %cap = load i64, ptr %capptr, align 8
  %pair = call { i64, i1 } @llvm.umul.with.overflow.i64(i64 %cap, i64 %stride)
  %bytes = extractvalue { i64, i1 } %pair, 0
  %overflow = extractvalue { i64, i1 } %pair, 1
  %nooverflow = xor i1 %overflow, true
  %byteok = icmp ule i64 %bytes, __MAX_HEAP_BYTES__
  %itemok = icmp ule i64 %cap, %limit
  %lenok = icmp ule i64 %len, %cap
  %a = and i1 %nooverflow, %byteok
  %b = and i1 %itemok, %lenok
  %valid = and i1 %a, %b
  br i1 %valid, label %done, label %bad
done:
  ret i64 %len
bad:
  call void @llvm.trap()
  unreachable
}
define internal void @.cel.heap.retain(ptr %memory) {
entry:
  %isnull = icmp eq ptr %memory, null
  br i1 %isnull, label %done, label %retain
retain:
  %rc = load i64, ptr %memory, align 8
  ; The high bit identifies a snapshot. Only the low 63 bits count owners.
  %count = trunc i64 %rc to i63
  %positive = icmp ne i63 %count, 0
  %room = icmp ne i63 %count, -1
  %valid = and i1 %positive, %room
  br i1 %valid, label %write, label %bad
write:
  %next = add i64 %rc, 1
  store i64 %next, ptr %memory, align 8
  br label %done
done:
  ret void
bad:
  call void @llvm.trap()
  unreachable
}
define internal void @.cel.heap.release(ptr %memory) {
entry:
  %isnull = icmp eq ptr %memory, null
  br i1 %isnull, label %done, label %release
release:
  %rc = load i64, ptr %memory, align 8
  %positive = icmp ugt i64 %rc, 0
  br i1 %positive, label %write, label %bad
write:
  %next = sub i64 %rc, 1
  store i64 %next, ptr %memory, align 8
  %last = icmp eq i64 %next, 0
  br i1 %last, label %destroy, label %done
destroy:
  call void @free(ptr %memory)
  br label %done
done:
  ret void
bad:
  call void @llvm.trap()
  unreachable
}
; Only the private Binary field of a Heap carrier can own a snapshot.
define internal void @.cel.binary.release(ptr %memory) {
entry:
  %null = icmp eq ptr %memory, null
  br i1 %null, label %done, label %inspect
inspect:
  %rc = load i64, ptr %memory, align 8
  %lastsnapshot = icmp eq i64 %rc, -9223372036854775807
  br i1 %lastsnapshot, label %dropsnapshot, label %ordinary
dropsnapshot:
  %slot = getelementptr i8, ptr %memory, i64 -8
  %drop = load ptr, ptr %slot, align 8
  call void %drop(ptr %memory)
  br label %done
ordinary:
  call void @.cel.heap.release(ptr %memory)
  br label %done
done:
  ret void
}
"#.replace("__MAX_HEAP_BYTES__",&max_heap.to_string())
}

fn contains_map(shape:&ValueShape)->bool{
 match shape{
  ValueShape::Map(_)=>true,
  ValueShape::Vector(child)|ValueShape::Array(child,_)|ValueShape::Slice(child)|ValueShape::Option(child)=>contains_map(child),
  ValueShape::Result(ok,err)=>contains_map(ok)||contains_map(err),
  ValueShape::Struct{fields,..}=>fields.iter().any(|(_,shape)|contains_map(shape)),
  ValueShape::Enum{variants,..}=>variants.iter().any(|(_,shape)|shape.as_ref().is_some_and(contains_map)),
  _=>false,
 }
}
/// These constants never enter an owning slot, a call, or a mutating operand.
/// They can borrow read-only bytes in the image using the ordinary header.
fn borrowed_text_literals(f:&Function)->HashSet<Reg>{
 let mut literals=f.blocks.iter().flat_map(|block|&block.operations).filter_map(|op|match op{
  Op::Const{dest,value:Value::Text(_)} if f.kinds[dest.0]==ValueShape::HeapText=>Some(*dest),
  _=>None,
 }).collect::<HashSet<_>>();
 for block in &f.blocks{
  if literals.is_empty(){break;}
  for op in &block.operations{
   match op{
    Op::TextQuery{..}|Op::Len{..}|Op::Equal{..}=>{}
    Op::TextConcat{left,..}=>{literals.remove(left);}
    _=>for operand in nested::operand_iter(op){literals.remove(&operand);},
   }
  }
  match &block.exit{
   Some(Exit::Return(value))=>{literals.remove(value);}
   Some(Exit::ReturnCaptured{reply,values})=>{
    for reg in reply.iter().chain(values){literals.remove(reg);}
   }
   _=>{}
  }
 }
 literals
}

// In a forward-only value wrapper, parameters live for the call and adopted
// results live until cleanup. Projections and aggregate constructors can
// borrow from either without retaining every intermediate active field.
fn borrows_until_return(f:&Function)->bool{
 !f.recoverable && f.blocks.iter().enumerate().all(|(index,block)|{
  let forward=match block.exit{
   Some(Exit::Jump(target))=>target.0>index,
   Some(Exit::Branch{yes,no,..})=>yes.0>index&&no.0>index,
   Some(Exit::Return(_)|Exit::ReturnUnit|Exit::Trap)=>true,
   _=>false,
  };
  forward && block.operations.iter().all(|op|matches!(op,
   Op::Call{..}|Op::CallUnit{..}|Op::Const{..}|Op::Clone{..}|Op::Phi{..}|
   Op::Field{..}|Op::Extract{..}|Op::Make{..}|Op::Record{..}|Op::Test{..}|
   Op::Binary{..}|Op::Unary{..}|Op::Equal{..}))
 })
}
pub(super) struct Writer{
 pub(super) lines:Vec<String>,next:usize,current_label:String,
 tails:HashMap<usize,String>,pub(super) recoverable:bool,
 pub(super) allocas:Vec<String>,stack_bytes:usize,
 literals:Vec<String>,literal_prefix:String,borrowed_text:HashSet<Reg>,
 ownership_helpers:Vec<(ValueShape,bool,String)>,ownership_helper_lines:usize,
 managed:Vec<(Reg,ValueShape,String)>,
 capacity_hints:HashMap<Reg,Reg>,
 guarded_indices:HashMap<Reg,Reg>,
 private_resets:HashMap<Reg,Reg>,
 only_fresh_binaries:bool,
 native_profile:bool,
 /// Diagnostic cost probe at every block entry (never the native Actor ABI).
 /// It does NOT check a budget: the in-process JIT has no meter scope, so an
 /// out-of-line tick only measures call overhead (1.5-8x slower on tight
 /// loops). A production checkpoint needs an inlined reduction counter that
 /// only calls out when its quantum is exhausted (BEAM style); it can reuse
 /// this insertion point. See `emit_functions_profile`.
 poll:bool,
}
impl Writer{
 pub(super) fn new()->Self{Self{
  lines:Vec::new(),next:0,current_label:String::new(),
  tails:HashMap::new(),recoverable:false,allocas:Vec::new(),stack_bytes:0,
  literals:Vec::new(),literal_prefix:String::new(),borrowed_text:HashSet::new(),
  ownership_helpers:Vec::new(),ownership_helper_lines:0,
  managed:Vec::new(),capacity_hints:HashMap::new(),guarded_indices:HashMap::new(),private_resets:HashMap::new(),only_fresh_binaries:false,native_profile:false,poll:false,
 }}
 pub(super) fn line(&mut self,text:impl Into<String>){
  self.lines.push(format!("  {}",text.into()));
 }
 pub(super) fn label(&mut self,text:impl Into<String>){
  let text=text.into();self.current_label=text.clone();
  self.lines.push(format!("{text}:"));
 }
 fn temp(&mut self)->String{
  let id=self.next;self.next+=1;
  format!("%ntmp{id}")
 }
 // All generated allocas live in the entry block. Charge their total,
 // including alignment, before emitting them. This is a compiler budget,
 // not a guarantee of arbitrary native recursion fitting the OS stack.
 fn reserve_stack(&mut self,bytes:usize)->Result<()>{
  let aligned=bytes.max(1).checked_add(7).map(|n|n&!7)
   .ok_or_else(||CodegenError("native scratch size overflow".into()))?;
  let next=self.stack_bytes.checked_add(aligned)
   .ok_or_else(||CodegenError("native scratch size overflow".into()))?;
  let limit=celc_parser::value_limits::max_native_stack_bytes().map_err(CodegenError)?;
  if next>limit{return fail(format!("native function scratch requires {next} bytes, exceeds configured {limit}-byte stack budget"));}
  self.stack_bytes=next;Ok(())
 }
 fn stack_value(&mut self,shape:&ValueShape,value:&str)->Result<String>{
  self.reserve_stack(size(shape)?)?;
  let pointer=self.temp();let value_ty=ty(shape)?;
  self.allocas.push(format!("  {pointer} = alloca {value_ty}, align 8"));
  self.line(format!("store {value_ty} {value}, ptr {pointer}, align 8"));
  Ok(pointer)
 }
 fn value_codec(&mut self,f:&Function,dest:Reg,name:&str,args:&[Reg])->Result<()>{
  let heap=celc_mir::heap_codec::is_builtin(name);
  // `CEL_OWNED_NOINLINE` is a deliberately kept A/B switch, not dead probe
  // litter: it forces the old out-of-line ABI path so the inline arena
  // speed-up can be measured (about 300x). Default off; generated IR is
  // unchanged when it is unset.
  let owned=celc_mir::heap_codec::is_owned(name)
   && std::env::var_os("CEL_OWNED_NOINLINE").is_none();
  let operation=if heap{0}else{celc_parser::value_builtins::NAMES.iter().position(|candidate|*candidate==name)
   .ok_or_else(||CodegenError("unknown native value intrinsic".into()))?};
  let inputs=self.temp();let count=args.len();
  // Scratch storage lives in the entry block, including calls in loops.
  self.reserve_stack(count.max(1).checked_mul(8).ok_or_else(||CodegenError("native input slot size overflow".into()))?)?;
  self.allocas.push(format!("  {inputs} = alloca [{} x ptr], align 8",count.max(1)));
  let mut slots=Vec::with_capacity(count);
  for (index,arg) in args.iter().enumerate(){
   let source=if f.kinds[arg.0]==ValueShape::Bool{
    // The C ABI reads a canonical byte, not LLVM i1 padding bits.
    let source=self.temp();let byte=self.temp();
    self.reserve_stack(1)?;
    self.allocas.push(format!("  {source} = alloca i8, align 8"));
    self.line(format!("{byte} = zext i1 {} to i8",reg(*arg)));
    self.line(format!("store i8 {byte}, ptr {source}, align 8"));source
   }else{self.stack_value(&f.kinds[arg.0],&reg(*arg))?};
   let slot=self.byte_pointer(&inputs,&(index*8).to_string());
   self.line(format!("store ptr {source}, ptr {slot}, align 8"));
   slots.push(slot);
  }
  let output=self.temp();let output_ty=ty(&f.kinds[dest.0])?;
  self.reserve_stack(size(&f.kinds[dest.0])?)?;
  self.allocas.push(format!("  {output} = alloca {output_ty}, align 8"));
  let status=self.temp();
  let mut snapshot_join=None;
  if owned{
   self.inline_owned(f,dest,name,args,&slots,&output)?;
  }else if heap{
   let literal=format!("@.{}.{}",self.literal_prefix,self.literals.len());self.literals.push(format!("{literal} = private unnamed_addr constant [{} x i8] {}",name.len()+1,super::llvm_c_string(name)));
   if !self.native_profile && !self.poll && !f.recoverable && args.len()==1 && heap_snapshots::is_snapshot_codec(name) {
    snapshot_join=self.snapshot_arm(name,&literal,args[0],&output)?;
   }
   self.line(format!("{status} = call i32 @cel_heap_codec_v1(ptr {literal}, i64 {}, i32 {count}, ptr {inputs}, ptr {output})",name.len()));
  }else{self.line(format!("{status} = call i32 @cel_value_codec_v1(i32 {operation}, i32 {count}, ptr {inputs}, ptr {output})"));}
  if !owned{
   let valid=self.temp();self.line(format!("{valid} = icmp eq i32 {status}, 0"));
   self.check_false_traps(&valid);
  }
  if let Some(join)=snapshot_join{self.line(format!("br label %{join}"));self.label(join);}
  self.line(format!("{} = load {output_ty}, ptr {output}, align 8",reg(dest)));
  Ok(())
 }
 /// `Owned<T>` allocates one node and copies its fixed-size native layout.
 /// No ABI call per link: the reference-count header is shared with Vec and
 /// Binary, so `.cel.heap.retain/release` manage the handle as usual.
 fn inline_owned(&mut self,f:&Function,dest:Reg,name:&str,args:&[Reg],slots:&[String],output:&str)->Result<()>{
  let unpack=name.starts_with("__cel_owned_unpack_");
  let result=&f.kinds[dest.0];
  let layout=result.layout().map_err(|e|CodegenError(e.0))?;
  let slot=result.variant_slot(SumVariant::Ok).map_err(|e|CodegenError(e.0))?;
  let offset=slot.payload_offset.ok_or_else(||CodegenError("owned result has no payload slot".into()))?;
  let payload_size=if unpack{
   slot.payload.ok_or_else(||CodegenError("owned result has no payload shape".into()))?
    .layout().map_err(|e|CodegenError(e.0))?.size
  }else{size(&f.kinds[args[0].0])?};
  self.line(format!("call void @llvm.memset.p0.i64(ptr {output}, i8 0, i64 {}, i1 false)",layout.size));
  self.line(format!("store i8 {}, ptr {output}, align 1",slot.tag));
  let payload=self.byte_pointer(output,&offset.to_string());
  if unpack{
   let [arg]=slots else{return fail("owned unpack expects one handle");};
   // The slot holds the address of the value. Owned handles are plain u64,
   // so load the integer and turn it back into the arena block address.
   let address=self.temp();
   self.line(format!("{address} = load ptr, ptr {arg}, align 8"));
   let handle=self.temp();
   self.line(format!("{handle} = load i64, ptr {address}, align 8"));
   let block=self.temp();
   self.line(format!("{block} = inttoptr i64 {handle} to ptr"));
   let data=self.byte_pointer(&block,"24");
   self.line(format!("call void @llvm.memmove.p0.p0.i64(ptr {payload}, ptr {data}, i64 {payload_size}, i1 false)"));
  }else{
   let [arg]=slots else{return fail("owned pack expects one value");};
   let memory=self.temp();
   self.line(format!("{memory} = call ptr @.cel.owned.alloc(i64 {})",24+payload_size));
   // Stage 0: keep every node alive. A recursive destroy thunk arrives with
   // COW ownership; releasing a child here would dangle the whole chain.
   self.line(format!("store i64 1099511627776, ptr {memory}, align 8"));
   let length=self.byte_pointer(&memory,"8");
   self.line(format!("store i64 {payload_size}, ptr {length}, align 8"));
   let capacity=self.byte_pointer(&memory,"16");
   self.line(format!("store i64 {payload_size}, ptr {capacity}, align 8"));
   let data=self.byte_pointer(&memory,"24");
   let source=self.temp();
   self.line(format!("{source} = load ptr, ptr {arg}, align 8"));
   self.line(format!("call void @llvm.memmove.p0.p0.i64(ptr {data}, ptr {source}, i64 {payload_size}, i1 false)"));
   let handle=self.temp();
   self.line(format!("{handle} = ptrtoint ptr {memory} to i64"));
   self.line(format!("store i64 {handle}, ptr {payload}, align 8"));
  }
  Ok(())
 }
 fn byte_pointer(&mut self,pointer:&str,offset:&str)->String{
  let result=self.temp();
  self.line(format!("{result} = getelementptr i8, ptr {pointer}, i64 {offset}"));result
 }
 fn heap(shape:&ValueShape)->bool{matches!(shape,ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary)}
 fn data_offset(shape:&ValueShape)->usize{
  match shape{ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>24,
   ValueShape::Text=>8,_=>0}
 }
 fn const_table_lookup(&mut self,name:&str,table:&celc_mir::const_table::ConstTable,key:Reg,dest:Reg)->Result<()>{
  let row=self.temp();
  match &table.key_shape{
   ValueShape::Atom=>{
    let ptr=self.sequence_pointer(&table.key_shape,key)?;
    let len=self.checked_length(&table.key_shape,&ptr)?;
    let bytes=self.byte_pointer(&ptr,"24");
    self.line(format!("{row} = call i64 @.{name}.lookup(ptr {bytes}, i64 {len})"));
   }
   ValueShape::I64|ValueShape::U64=>self.line(format!("{row} = call i64 @.{name}.lookup(i64 {})",reg(key))),
   ValueShape::Narrow(kind)=>{
    let word=self.temp();
    self.line(format!("{word} = {} i{} {} to i64",if kind.signed(){"sext"}else{"zext"},kind.bits(),reg(key)));
    self.line(format!("{row} = call i64 @.{name}.lookup(i64 {word})"));
   }
   _=>return fail("unsupported native constant table key"),
  }
  if table.default.is_none(){
   let present=self.temp();self.line(format!("{present} = icmp ne i64 {row}, 0"));self.check_false_traps(&present);
  }
  let shape=&table.result_shape;
  if matches!(shape,ValueShape::HeapText|ValueShape::Atom){
   let offset_ptr=self.temp();self.line(format!("{offset_ptr} = getelementptr i64, ptr @.{name}.offsets, i64 {row}"));
   let offset=self.temp();self.line(format!("{offset} = load i64, ptr {offset_ptr}, align 8"));
   let len_ptr=self.temp();self.line(format!("{len_ptr} = getelementptr i64, ptr @.{name}.lengths, i64 {row}"));
   let len=self.temp();self.line(format!("{len} = load i64, ptr {len_ptr}, align 8"));
   let ptr=self.allocate_heap(shape,&len,&len)?;
   let src=self.byte_pointer(&format!("@.{name}.values"),&offset);
   let dst=self.byte_pointer(&ptr,"24");
   self.copy_bytes(&dst,&src,&len);
   self.finish_pointer(dest,&ptr);
  }else{
   let width=size(shape)?;
   let offset=self.temp();self.line(format!("{offset} = mul i64 {row}, {width}"));
   let ptr=self.byte_pointer(&format!("@.{name}.values"),&offset);
   self.read_pointer(shape,&ptr,dest)?;
  }
  Ok(())
 }
 fn sequence_pointer(&mut self,shape:&ValueShape,source:Reg)->Result<String>{
  if Self::heap(shape){Ok(reg(source))}else{self.stack_value(shape,&reg(source))}
 }
 fn heap_stride(shape:&ValueShape)->Result<(usize,usize)>{
  let max_heap=celc_mir::sum_layout::max_heap_bytes().min((i64::MAX as usize)-24);
  let max_items=celc_mir::sum_layout::max_container_items().min(i64::MAX as usize);
  match shape{
   ValueShape::HeapText|ValueShape::Binary=>Ok((1,max_heap)),
   ValueShape::Atom=>Ok((1,celc_mir::sum_layout::MAX_ATOM_BYTES)),
   ValueShape::Vector(child)|ValueShape::Slice(child)=>Ok((size(child)?,max_items)),
   ValueShape::Map(child)=>{
    shape.map_parts().map_err(|e|CodegenError(e.0))?;
    Ok((size(child)?,max_items.min(1<<29)))
   }
   _=>fail("native operation requires a heap String or Vec"),
  }
 }
 fn allocate_heap(&mut self,shape:&ValueShape,length:&str,capacity:&str)->Result<String>{
  let (stride,limit)=Self::heap_stride(shape)?;let result=self.temp();
  if matches!(shape,ValueShape::Vector(_)){
   let storage=self.vector_storage(capacity,stride,limit);
   self.line(format!("{result} = call ptr @.cel.heap.alloc.storage(i64 {length}, i64 {capacity}, i64 {storage}, i64 {stride}, i64 {limit})"));
  }else{
   self.line(format!("{result} = call ptr @.cel.heap.alloc(i64 {length}, i64 {capacity}, i64 {stride}, i64 {limit})"));
  }
  if self.native_profile{let valid=self.temp();self.line(format!("{valid} = icmp ne ptr {result}, null"));self.check_false_traps(&valid);}
  Ok(result)
 }
 fn vector_storage(&mut self,capacity:&str,stride:usize,limit:usize)->String{
  let storage=self.temp();
  let max_heap=celc_mir::sum_layout::max_heap_bytes().min((i64::MAX as usize)-24);
  let limit=limit.min(max_heap/stride.max(1));
  self.line(format!("{storage} = call i64 @.cel.heap.vec.storage(i64 {capacity}, i64 {limit})"));
  storage
 }
 fn checked_sum(&mut self,left:&str,right:&str)->String{
  let pair=self.temp();self.line(format!("{pair} = call {{ i64, i1 }} @llvm.uadd.with.overflow.i64(i64 {left}, i64 {right})"));
  let value=self.temp();self.line(format!("{value} = extractvalue {{ i64, i1 }} {pair}, 0"));
  let overflow=self.temp();self.line(format!("{overflow} = extractvalue {{ i64, i1 }} {pair}, 1"));
  let valid=self.temp();self.line(format!("{valid} = xor i1 {overflow}, true"));self.check_false_traps(&valid);value
 }
 fn snapshot_heap(&mut self,source_shape:&ValueShape,pointer:&str,
  output:&ValueShape,length:&str,capacity:&str)->Result<String>{
  let target=self.allocate_heap(output,length,capacity)?;
  let source=self.byte_pointer(pointer,&Self::data_offset(source_shape).to_string());
  let destination=self.byte_pointer(&target,"24");
  let (stride,_)=Self::heap_stride(output)?;
  let bytes=self.temp();self.line(format!("{bytes} = mul i64 {length}, {stride}"));
  self.copy_bytes(&destination,&source,&bytes);
  self.manage_elements(output,&target,length,true)?;
  Ok(target)
 }
 fn maximum(&mut self,left:&str,right:&str)->String{
  let larger=self.temp();self.line(format!("{larger} = icmp ugt i64 {left}, {right}"));
  let result=self.temp();self.line(format!("{result} = select i1 {larger}, i64 {left}, i64 {right}"));result
 }
 fn map_key_equal(&mut self,shape:&ValueShape,stored:&str,key:Reg)->Result<String>{
  match shape{
   ValueShape::I64|ValueShape::U64=>{
    let value=self.temp();self.line(format!("{value} = load i64, ptr {stored}, align 1"));
    let result=self.temp();self.line(format!("{result} = icmp eq i64 {value}, {}",reg(key)));Ok(result)
   }
   ValueShape::Bool=>{
    let value=self.temp();self.line(format!("{value} = load i8, ptr {stored}, align 1"));
    let valid=self.temp();self.line(format!("{valid} = icmp ule i8 {value}, 1"));self.check_false_traps(&valid);
    let supplied=self.temp();self.line(format!("{supplied} = zext i1 {} to i8",reg(key)));
    let result=self.temp();self.line(format!("{result} = icmp eq i8 {value}, {supplied}"));Ok(result)
   }
   ValueShape::HeapText|ValueShape::Atom=>{
    let value=self.temp();self.line(format!("{value} = load ptr, ptr {stored}, align 1"));
    let query=reg(key);let length=self.checked_length(shape,&value)?;
    let query_length=self.checked_length(shape,&query)?;
    let same_length=self.temp();self.line(format!("{same_length} = icmp eq i64 {length}, {query_length}"));
    let count=self.temp();self.line(format!("{count} = select i1 {same_length}, i64 {length}, i64 0"));
    let left=self.byte_pointer(&value,"24");let right=self.byte_pointer(&query,"24");
    let compared=self.temp();self.line(format!("{compared} = call i32 @memcmp(ptr {left}, ptr {right}, i64 {count})"));
    let same_bytes=self.temp();self.line(format!("{same_bytes} = icmp eq i32 {compared}, 0"));
    let result=self.temp();self.line(format!("{result} = and i1 {same_length}, {same_bytes}"));Ok(result)
   }
   _=>fail("unsupported Map key type"),
  }
 }
 /// Return (logical length, physical entry index, found).
 fn map_lookup(&mut self,shape:&ValueShape,pointer:&str,key:Reg)->Result<(String,String,String)>{
  let (key_shape,_)=shape.map_parts().map_err(|e|CodegenError(e.0))?;
  let entry=shape.sequence_element().map_err(|e|CodegenError(e.0))?;
  let (key_offset,_)=entry.field_slot(0).map_err(|e|CodegenError(e.0))?;
  let stride=size(entry)?;let length=self.checked_length(shape,pointer)?;
  if !self.native_profile{
   let (key_kind,word)=self.map_key_word(key_shape,key)?;
   let (index,_)=self.indexed_map_find(pointer,&length,stride,key_offset,key_kind,&word);
   let found=self.temp();self.line(format!("{found} = icmp ne i64 {index}, -1"));
   return Ok((length,index,found));
  }
  let result=self.stack_value(&ValueShape::U64,&length)?;
  let data=self.byte_pointer(pointer,"24");let id=self.next;self.next+=1;
  let entry_label=self.current_label.clone();let cursor=self.temp();let next=self.temp();
  self.line(format!("br label %maplookuploop{id}"));self.label(format!("maplookuploop{id}"));
  self.line(format!("{cursor} = phi i64 [ 0, %{entry_label} ], [ {next}, %maplookupnext{id} ]"));
  let active=self.temp();self.line(format!("{active} = icmp ult i64 {cursor}, {length}"));
  self.line(format!("br i1 {active}, label %maplookupentry{id}, label %maplookupdone{id}"));self.label(format!("maplookupentry{id}"));
  let offset=self.temp();self.line(format!("{offset} = mul i64 {cursor}, {stride}"));
  let entry_pointer=self.byte_pointer(&data,&offset);
  let key_pointer=self.byte_pointer(&entry_pointer,&key_offset.to_string());
  let equal=self.map_key_equal(key_shape,&key_pointer,key)?;
  self.line(format!("br i1 {equal}, label %maplookupfound{id}, label %maplookupnext{id}"));
  self.label(format!("maplookupfound{id}"));self.line(format!("store i64 {cursor}, ptr {result}, align 8"));
  self.line(format!("br label %maplookupdone{id}"));self.label(format!("maplookupnext{id}"));
  self.line(format!("{next} = add i64 {cursor}, 1"));self.line(format!("br label %maplookuploop{id}"));
  self.label(format!("maplookupdone{id}"));
  let index=self.temp();self.line(format!("{index} = load i64, ptr {result}, align 8"));
  let found=self.temp();self.line(format!("{found} = icmp ult i64 {index}, {length}"));
  Ok((length,index,found))
 }
 fn map_key_word(&mut self,shape:&ValueShape,key:Reg)->Result<(u32,String)>{
  let word=self.temp();
  match shape{
   ValueShape::I64|ValueShape::U64=>Ok((0,reg(key))),
   ValueShape::HeapText|ValueShape::Atom=>{
    self.line(format!("{word} = ptrtoint ptr {} to i64",reg(key)));
    Ok((1,word))
   }
   ValueShape::Bool=>{
    self.line(format!("{word} = zext i1 {} to i64",reg(key)));
    Ok((2,word))
   }
   _=>fail("unsupported Map key type"),
  }
 }
 fn indexed_map_find(&mut self,pointer:&str,length:&str,stride:usize,offset:usize,kind:u32,word:&str)->(String,String){
  let pair=self.temp();
  self.line(format!("{pair} = call {{ i64, i64 }} @.cel.map.find(ptr {pointer}, i64 {length}, i64 {stride}, i64 {offset}, i32 {kind}, i64 {word})"));
  let index=self.temp();let bucket=self.temp();
  self.line(format!("{index} = extractvalue {{ i64, i64 }} {pair}, 0"));
  self.line(format!("{bucket} = extractvalue {{ i64, i64 }} {pair}, 1"));
  (index,bucket)
 }
 fn indexed_map_mutation(&mut self,f:&Function,op:&Op,reuse:bool)->Result<()>{
  let (updated,source,key,insert,removed)=match *op{
   Op::MapPut{dest,source,key,value}=>(dest,source,key,Some(value),None),
   Op::MapRemove{dest,updated,source,key}=>(updated,source,key,None,Some(dest)),
   _=>return fail("native Map mutation requires put or remove"),
  };
  let shape=&f.kinds[source.0];
  let (key_shape,value_shape)=shape.map_parts().map_err(|e|CodegenError(e.0))?;
  let entry=shape.sequence_element().map_err(|e|CodegenError(e.0))?;
  let stride=size(entry)?;
  let (key_offset,_)=entry.field_slot(0).map_err(|e|CodegenError(e.0))?;
  let (value_offset,_)=entry.field_slot(1).map_err(|e|CodegenError(e.0))?;
  let (key_kind,word)=self.map_key_word(key_shape,key)?;
  let pointer=reg(source);
  let length=self.checked_length(shape,&pointer)?;
  let (index,bucket)=self.indexed_map_find(&pointer,&length,stride,key_offset,key_kind,&word);
  let found=self.temp();self.line(format!("{found} = icmp ne i64 {index}, -1"));
  let needed=if insert.is_some(){
   let missing=self.temp();let extend=self.temp();let needed=self.temp();
   self.line(format!("{missing} = xor i1 {found}, true"));
   self.line(format!("{extend} = zext i1 {missing} to i64"));
   self.line(format!("{needed} = add i64 {length}, {extend}"));
   needed
  }else{length.clone()};
  let flow=self.next;self.next+=1;
  let target_join=format!("maptarget{flow}");
  if reuse{
   let refs=self.temp();let unique=self.temp();
   self.line(format!("{refs} = load i64, ptr {pointer}, align 8"));
   self.line(format!("{unique} = icmp eq i64 {refs}, 1"));
   let reusable=if insert.is_some(){
    let header=self.temp();let capacity=self.temp();let used=self.temp();
    self.line(format!("{header} = call i64 @.cel.map.header(ptr {pointer})"));
    self.line(format!("{capacity} = and i64 {header}, 4294967295"));
    self.line(format!("{used} = call i64 @.cel.map.used(i64 {header}, i64 {length})"));
    let room=self.temp();let fits=self.temp();let indexed=self.temp();let limit=self.temp();let small=self.temp();
    self.line(format!("{room} = icmp ult i64 {used}, {capacity}"));
    self.line(format!("{fits} = or i1 {room}, {found}"));
    self.line(format!("{indexed} = icmp ugt i64 {header}, 4294967295"));
    self.line(format!("{limit} = load i64, ptr @.cel.map.small_limit, align 8"));
    self.line(format!("{small} = icmp ule i64 {needed}, {limit}"));
    let representation=self.temp();let writable=self.temp();let reusable=self.temp();
    self.line(format!("{representation} = or i1 {indexed}, {small}"));
    self.line(format!("{writable} = and i1 {fits}, {representation}"));
    self.line(format!("{reusable} = and i1 {unique}, {writable}"));
    reusable
   }else{unique};
   self.line(format!("br i1 {reusable}, label %mapreuse{flow}, label %mapcopy{flow}"));
   self.label(format!("mapreuse{flow}"));
   self.move_managed_pointer(source)?;
   self.line(format!("br label %{target_join}"));
   self.label(format!("mapcopy{flow}"));
  }
  let copy=self.temp();
  self.line(format!("{copy} = call ptr @.cel.map.copy(ptr {pointer}, i64 {length}, i64 {stride}, i64 {key_offset}, i32 {key_kind}, i64 {needed})"));
  self.manage_elements(shape,&copy,&length,true)?;
  let (copied_index,copied_bucket)=self.indexed_map_find(&copy,&length,stride,key_offset,key_kind,&word);
  let (target,index,bucket)=if reuse{
   let copied=self.current_label.clone();
   self.line(format!("br label %{target_join}"));
   self.label(target_join);
   let target=self.temp();let selected=self.temp();let destination=self.temp();
   self.line(format!("{target} = phi ptr [ {pointer}, %mapreuse{flow} ], [ {copy}, %{copied} ]"));
   self.line(format!("{selected} = phi i64 [ {index}, %mapreuse{flow} ], [ {copied_index}, %{copied} ]"));
   self.line(format!("{destination} = phi i64 [ {bucket}, %mapreuse{flow} ], [ {copied_bucket}, %{copied} ]"));
   (target,selected,destination)
  }else{(copy,copied_index,copied_bucket)};
  if let Some(value)=insert{
   let header=self.temp();let used=self.temp();let position=self.temp();
   self.line(format!("{header} = call i64 @.cel.map.header(ptr {target})"));
   self.line(format!("{used} = call i64 @.cel.map.used(i64 {header}, i64 {length})"));
   self.line(format!("{position} = select i1 {found}, i64 {index}, i64 {used}"));
   let entry=self.temp();
   self.line(format!("{entry} = call ptr @.cel.map.entry(ptr {target}, i64 {stride}, i64 {position})"));
   let value_pointer=self.byte_pointer(&entry,&value_offset.to_string());
   self.manage_value(value_shape,&reg(value),true)?;
   self.line(format!("br i1 {found}, label %mapreplace{flow}, label %mapappend{flow}"));
   self.label(format!("mapreplace{flow}"));
   self.release_pointer_value(value_shape,&value_pointer)?;
   self.line(format!("br label %mapstore{flow}"));
   self.label(format!("mapappend{flow}"));
   let key_pointer=self.byte_pointer(&entry,&key_offset.to_string());
   self.write_pointer(key_shape,&key_pointer,key)?;
   self.manage_value(key_shape,&reg(key),true)?;
   self.line(format!("call void @.cel.map.append(ptr {target}, i64 {length}, i64 {stride}, i64 {position}, i64 {bucket})"));
   self.line(format!("br label %mapstore{flow}"));
   self.label(format!("mapstore{flow}"));
   self.write_pointer(value_shape,&value_pointer,value)?;
  }
  if let Some(dest)=removed{
   let option=&f.kinds[dest.0];
   let result=self.stack_value(option,"zeroinitializer")?;
   self.line(format!("br i1 {found}, label %maptake{flow}, label %mapremoved{flow}"));
   self.label(format!("maptake{flow}"));
   let entry=self.temp();
   self.line(format!("{entry} = call ptr @.cel.map.entry(ptr {target}, i64 {stride}, i64 {index})"));
   let slot=option.variant_slot(SumVariant::Some).map_err(|e|CodegenError(e.0))?;
   self.line(format!("store i8 {}, ptr {result}, align 1",slot.tag));
   let payload=self.byte_pointer(&result,&slot.payload_offset.ok_or_else(||CodegenError("MapRemove requires Option payload storage".into()))?.to_string());
   let value=self.byte_pointer(&entry,&value_offset.to_string());
   self.copy_bytes(&payload,&value,&size(value_shape)?.to_string());
   let key_pointer=self.byte_pointer(&entry,&key_offset.to_string());
   self.release_pointer_value(key_shape,&key_pointer)?;
   // The removed value's reference transfers to the Option's managed slot.
   self.line(format!("call void @.cel.map.erase(ptr {target}, i64 {length}, i64 {stride}, i64 {index}, i64 {bucket})"));
   self.line(format!("br label %mapremoved{flow}"));
   self.label(format!("mapremoved{flow}"));
   self.line(format!("{} = load {}, ptr {result}, align 8",reg(dest),ty(option)?));
  }
  self.finish_pointer(updated,&target);
  Ok(())
 }
 fn release_pointer_value(&mut self,shape:&ValueShape,pointer:&str)->Result<()>{
  if shape.contains_heap(){
   let previous=self.temp();
   self.line(format!("{previous} = load {}, ptr {pointer}, align 1",ty(shape)?));
   self.manage_value(shape,&previous,false)?;
  }
  Ok(())
 }
 fn map_binary_operation(&mut self,f:&Function,op:&Op,reuse:bool)->Result<bool>{
  let kind=|r:Reg|f.kinds.get(r.0).ok_or_else(||CodegenError("collection operation register missing".into()));
  match op{
   Op::MapPut{..}|Op::MapRemove{..} if !self.native_profile=>{
    self.indexed_map_mutation(f,op,reuse)?;
   }
   Op::MapNew{dest}|Op::BinaryNew{dest}=>{
    let pointer=self.allocate_heap(kind(*dest)?,"0","0")?;self.finish_pointer(*dest,&pointer);
   }
   Op::MapPut{dest,source,key,value}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let (key_shape,value_shape)=shape.map_parts().map_err(|e|CodegenError(e.0))?;
    let entry=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(entry)?;
    let (key_offset,_)=entry.field_slot(0).map_err(|e|CodegenError(e.0))?;
    let (value_offset,_)=entry.field_slot(1).map_err(|e|CodegenError(e.0))?;
    let (length,index,found)=self.map_lookup(shape,&pointer,*key)?;
    let incremented=self.checked_sum(&length,"1");let newlen=self.temp();
    self.line(format!("{newlen} = select i1 {found}, i64 {length}, i64 {incremented}"));
    let oldcap=self.heap_capacity(shape,&pointer)?;let capacity=self.maximum(&oldcap,&newlen);
    let target=self.allocate_heap(kind(*dest)?,&newlen,&capacity)?;
    let data=self.byte_pointer(&pointer,"24");let output=self.byte_pointer(&target,"24");
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {length}, {stride}"));self.copy_bytes(&output,&data,&bytes);
    let offset=self.temp();self.line(format!("{offset} = mul i64 {index}, {stride}"));
    let entry_pointer=self.byte_pointer(&output,&offset);let id=self.next;self.next+=1;
    // A duplicate keeps its original key object and insertion position.
    // The copied buffer has not acquired child references yet, so the
    // overwritten old value needs no release before the final retain pass.
    self.line(format!("br i1 {found}, label %mapputvalue{id}, label %mapputkey{id}"));self.label(format!("mapputkey{id}"));
    let key_pointer=self.byte_pointer(&entry_pointer,&key_offset.to_string());self.write_pointer(key_shape,&key_pointer,*key)?;
    self.line(format!("br label %mapputvalue{id}"));self.label(format!("mapputvalue{id}"));
    let value_pointer=self.byte_pointer(&entry_pointer,&value_offset.to_string());self.write_pointer(value_shape,&value_pointer,*value)?;
    self.manage_elements(kind(*dest)?,&target,&newlen,true)?;
    self.finish_pointer(*dest,&target);
   }
   Op::MapGet{dest,source,key}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let (_,value_shape)=shape.map_parts().map_err(|e|CodegenError(e.0))?;
    let entry=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(entry)?;
    let (value_offset,_)=entry.field_slot(1).map_err(|e|CodegenError(e.0))?;
    let (_,index,found)=self.map_lookup(shape,&pointer,*key)?;
    let output=kind(*dest)?;let result=self.stack_value(output,"zeroinitializer")?;
    let id=self.next;self.next+=1;
    self.line(format!("br i1 {found}, label %mapgetfound{id}, label %mapgetdone{id}"));self.label(format!("mapgetfound{id}"));
    let slot=output.variant_slot(SumVariant::Some).map_err(|e|CodegenError(e.0))?;
    self.line(format!("store i8 {}, ptr {result}, align 1",slot.tag));
    let data=self.byte_pointer(&pointer,"24");let offset=self.temp();self.line(format!("{offset} = mul i64 {index}, {stride}"));
    let entry_pointer=self.byte_pointer(&data,&offset);let value_pointer=self.byte_pointer(&entry_pointer,&value_offset.to_string());
    let target=self.byte_pointer(&result,&slot.payload_offset.ok_or_else(||CodegenError("Map get requires Option payload storage".into()))?.to_string());
    self.copy_bytes(&target,&value_pointer,&size(value_shape)?.to_string());
    self.line(format!("br label %mapgetdone{id}"));self.label(format!("mapgetdone{id}"));
    self.line(format!("{} = load {}, ptr {result}, align 8",reg(*dest),ty(output)?));
   }
   Op::MapRemove{dest,updated,source,key}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let (_,value_shape)=shape.map_parts().map_err(|e|CodegenError(e.0))?;
    let entry=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(entry)?;
    let (value_offset,_)=entry.field_slot(1).map_err(|e|CodegenError(e.0))?;
    let (length,index,found)=self.map_lookup(shape,&pointer,*key)?;
    let capacity=self.heap_capacity(shape,&pointer)?;
    let removed=self.temp();self.line(format!("{removed} = zext i1 {found} to i64"));
    let newlen=self.temp();self.line(format!("{newlen} = sub i64 {length}, {removed}"));
    let target=self.allocate_heap(kind(*updated)?,&newlen,&capacity)?;
    let option=kind(*dest)?;let result=self.stack_value(option,"zeroinitializer")?;
    let data=self.byte_pointer(&pointer,"24");let output=self.byte_pointer(&target,"24");
    let id=self.next;self.next+=1;
    self.line(format!("br i1 {found}, label %mapremovefound{id}, label %mapremovemissing{id}"));
    self.label(format!("mapremovefound{id}"));
    let prefix=self.temp();self.line(format!("{prefix} = mul i64 {index}, {stride}"));
    self.copy_bytes(&output,&data,&prefix);
    let old_entry=self.byte_pointer(&data,&prefix);
    let value=self.byte_pointer(&old_entry,&value_offset.to_string());
    let slot=option.variant_slot(SumVariant::Some).map_err(|e|CodegenError(e.0))?;
    self.line(format!("store i8 {}, ptr {result}, align 1",slot.tag));
    let payload=self.byte_pointer(&result,&slot.payload_offset.ok_or_else(||CodegenError("MapRemove requires Option payload storage".into()))?.to_string());
    self.copy_bytes(&payload,&value,&size(value_shape)?.to_string());
    let suffix=self.byte_pointer(&old_entry,&stride.to_string());let destination=self.byte_pointer(&output,&prefix);
    let rest=self.temp();self.line(format!("{rest} = sub i64 {newlen}, {index}"));
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {rest}, {stride}"));
    self.copy_bytes(&destination,&suffix,&bytes);
    self.line(format!("br label %mapremovedone{id}"));self.label(format!("mapremovemissing{id}"));
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {length}, {stride}"));
    self.copy_bytes(&output,&data,&bytes);
    self.line(format!("br label %mapremovedone{id}"));self.label(format!("mapremovedone{id}"));
    // Only retained entries belong to the new buffer. The removed payload
    // borrows source until the managed Option result is retained at commit.
    self.manage_elements(kind(*updated)?,&target,&newlen,true)?;
    self.line(format!("{} = load {}, ptr {result}, align 8",reg(*dest),ty(option)?));
    self.finish_pointer(*updated,&target);
   }
   Op::BinaryConcat{dest,left,right}=>{
    let shape=kind(*dest)?;let left=reg(*left);let right=reg(*right);
    let left_len=self.checked_length(shape,&left)?;let right_len=self.checked_length(shape,&right)?;
    let length=self.checked_sum(&left_len,&right_len);
    let target=self.allocate_heap(shape,&length,&length)?;
    let output=self.byte_pointer(&target,"24");let left_data=self.byte_pointer(&left,"24");
    self.copy_bytes(&output,&left_data,&left_len);
    let next=self.byte_pointer(&output,&left_len);let right_data=self.byte_pointer(&right,"24");
    self.copy_bytes(&next,&right_data,&right_len);self.finish_pointer(*dest,&target);
   }
   Op::BinaryPush{dest,source,value}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;
    self.nonnegative(*value,kind(*value)?);
    let valid=self.temp();self.line(format!("{valid} = icmp ule i64 {}, 255",reg(*value)));self.check_false_traps(&valid);
    let newlen=self.checked_sum(&length,"1");
    let target=if reuse{
     self.reuse_or_copy_buffer(shape,*source,&length,Some(&newlen))?
    }else{
     let capacity=self.heap_capacity(shape,&pointer)?;
     let capacity=self.maximum(&capacity,&newlen);
     let target=self.allocate_heap(kind(*dest)?,&newlen,&capacity)?;
     let data=self.byte_pointer(&pointer,"24");let output=self.byte_pointer(&target,"24");
     self.copy_bytes(&output,&data,&length);
     target
    };
    let output=self.byte_pointer(&target,"24");
    let last=self.byte_pointer(&output,&length);let byte=self.temp();self.line(format!("{byte} = trunc i64 {} to i8",reg(*value)));
    self.line(format!("store i8 {byte}, ptr {last}, align 1"));self.finish_pointer(*dest,&target);
   }
   _=>return Ok(false),
  }
  Ok(true)
 }
 fn swap_elements(&mut self,shape:&ValueShape,pointer:&str,left:&str,right:&str)->Result<()>{
  let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;
  let stride=size(child)?.to_string();let id=self.next;self.next+=1;
  let same=self.temp();self.line(format!("{same} = icmp eq i64 {left}, {right}"));
  self.line(format!("br i1 {same}, label %vecswapdone{id}, label %vecswap{id}"));self.label(format!("vecswap{id}"));
  let bytes=self.byte_pointer(pointer,"24");
  let left_offset=self.temp();self.line(format!("{left_offset} = mul i64 {left}, {stride}"));
  let right_offset=self.temp();self.line(format!("{right_offset} = mul i64 {right}, {stride}"));
  let left=self.byte_pointer(&bytes,&left_offset);let right=self.byte_pointer(&bytes,&right_offset);
  let temporary=self.stack_value(child,"zeroinitializer")?;
  // Bitwise permutation transfers existing child ownership. It neither
  // creates nor destroys a reference, and equal slots never reach memcpy.
  self.copy_bytes(&temporary,&left,&stride);self.copy_bytes(&left,&right,&stride);self.copy_bytes(&right,&temporary,&stride);
  self.line(format!("br label %vecswapdone{id}"));self.label(format!("vecswapdone{id}"));Ok(())
 }
 fn vector_operation(&mut self,f:&Function,op:&Op)->Result<bool>{
  let kind=|r:Reg|f.kinds.get(r.0).ok_or_else(||CodegenError("Vec operation register missing".into()));
  match op{
   Op::VecNew{dest,capacity}=>{
    self.nonnegative(*capacity,kind(*capacity)?);
    if let Some(&old)=self.private_resets.get(dest){
     // No observer can see the old length or the retained capacity. The
     // VecNew destination adopts a reference of its own, including on loops.
     let pointer=reg(old);let length=self.byte_pointer(&pointer,"8");
     self.line(format!("call void @.cel.heap.retain(ptr {pointer})"));
     self.line(format!("store i64 0, ptr {length}, align 8"));
     self.finish_pointer(*dest,&pointer);
     return Ok(true);
    }
    let shape=kind(*dest)?;
    let pointer=if let Some(&hint)=self.capacity_hints.get(dest){
     let (stride,limit)=Self::heap_stride(shape)?;
     let n=reg(hint);let storage=self.vector_storage(&n,stride,limit);
     let reserved=self.temp();let fits=self.temp();let id=self.next;self.next+=1;
     self.line(format!("{reserved} = call ptr @.cel.heap.try.storage(i64 0, i64 {n}, i64 {storage}, i64 {stride}, i64 {limit})"));
     self.line(format!("{fits} = icmp ne ptr {reserved}, null"));
     let from=self.current_label.clone();
     self.line(format!("br i1 {fits}, label %vecstart{id}, label %vecfallback{id}"));
     self.label(format!("vecfallback{id}"));
     let empty=self.allocate_heap(shape,"0","0")?;
     self.line(format!("br label %vecstart{id}"));
     self.label(format!("vecstart{id}"));let pointer=self.temp();
     self.line(format!("{pointer} = phi ptr [ {reserved}, %{from} ], [ {empty}, %vecfallback{id} ]"));
     pointer
    }else{self.allocate_heap(shape,"0",&reg(*capacity))?};
    self.finish_pointer(*dest,&pointer);
   }
   Op::VecFrom{dest,source}|Op::VecClone{dest,source}|Op::VecClear{dest,source}=>{
    let source_shape=kind(*source)?;let pointer=self.sequence_pointer(source_shape,*source)?;
    if matches!(op,Op::VecFrom{..})&&!matches!(source_shape,ValueShape::Array(_,_)|ValueShape::Slice(_)){
     return fail("native Vec conversion requires an inline array or slice");
    }
    let length=self.checked_length(source_shape,&pointer)?;
    let capacity=if Self::heap(source_shape){self.heap_capacity(source_shape,&pointer)?}else{length.clone()};
    let length=if matches!(op,Op::VecClear{..}){"0".to_string()}else{length};
    let target=self.snapshot_heap(source_shape,&pointer,kind(*dest)?,&length,&capacity)?;
    self.finish_pointer(*dest,&target);
   }
   Op::Capacity{dest,source}=>{
    let shape=kind(*source)?;let pointer=self.sequence_pointer(shape,*source)?;
    let capacity=self.heap_capacity(shape,&pointer)?;
    self.line(format!("{} = add i64 0, {capacity}",reg(*dest)));
   }
   Op::VecReserve{dest,source,additional}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    self.nonnegative(*additional,kind(*additional)?);
    let required=self.checked_sum(&length,&reg(*additional));let capacity=self.maximum(&capacity,&required);
    let target=self.snapshot_heap(shape,&pointer,kind(*dest)?,&length,&capacity)?;
    self.finish_pointer(*dest,&target);
   }
   Op::VecExtend{dest,source,other}=>{
    let shape=kind(*source)?;let other_shape=kind(*other)?;
    let pointer=reg(*source);let other_pointer=self.sequence_pointer(other_shape,*other)?;
    let length=self.checked_length(shape,&pointer)?;
    let other_length=self.checked_length(other_shape,&other_pointer)?;
    let newlen=self.checked_sum(&length,&other_length);
    let oldcap=self.heap_capacity(shape,&pointer)?;let capacity=self.maximum(&oldcap,&newlen);
    let target=self.allocate_heap(kind(*dest)?,&newlen,&capacity)?;
    let (stride,_)=Self::heap_stride(shape)?;
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {length}, {stride}"));
    let data=self.byte_pointer(&pointer,"24");let destination=self.byte_pointer(&target,"24");
    self.copy_bytes(&destination,&data,&bytes);
    let other_data=self.byte_pointer(&other_pointer,&Self::data_offset(other_shape).to_string());
    let suffix=self.byte_pointer(&destination,&bytes);
    let other_bytes=self.temp();self.line(format!("{other_bytes} = mul i64 {other_length}, {stride}"));
    self.copy_bytes(&suffix,&other_data,&other_bytes);
    self.manage_elements(kind(*dest)?,&target,&newlen,true)?;
    self.finish_pointer(*dest,&target);
   }
   Op::VecTruncate{dest,source,length:requested}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    self.nonnegative(*requested,kind(*requested)?);
    let shorter=self.temp();self.line(format!("{shorter} = icmp ult i64 {}, {length}",reg(*requested)));
    let selected=self.temp();self.line(format!("{selected} = select i1 {shorter}, i64 {}, i64 {length}",reg(*requested)));
    let target=self.snapshot_heap(shape,&pointer,kind(*dest)?,&selected,&capacity)?;
    self.finish_pointer(*dest,&target);
   }
   Op::VecReverse{dest,source}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    let target=self.snapshot_heap(shape,&pointer,kind(*dest)?,&length,&capacity)?;
    let half=self.temp();self.line(format!("{half} = udiv i64 {length}, 2"));
    let entry=self.current_label.clone();let id=self.next;self.next+=1;
    let cursor=self.temp();let next=self.temp();
    self.line(format!("br label %vecreverse{id}"));self.label(format!("vecreverse{id}"));
    self.line(format!("{cursor} = phi i64 [ 0, %{entry} ], [ {next}, %vecreversenext{id} ]"));
    let active=self.temp();self.line(format!("{active} = icmp ult i64 {cursor}, {half}"));
    self.line(format!("br i1 {active}, label %vecreversebody{id}, label %vecreversedone{id}"));self.label(format!("vecreversebody{id}"));
    let last=self.temp();self.line(format!("{last} = sub i64 {length}, 1"));
    let other=self.temp();self.line(format!("{other} = sub i64 {last}, {cursor}"));
    self.swap_elements(shape,&target,&cursor,&other)?;
    self.line(format!("br label %vecreversenext{id}"));self.label(format!("vecreversenext{id}"));
    self.line(format!("{next} = add i64 {cursor}, 1"));self.line(format!("br label %vecreverse{id}"));self.label(format!("vecreversedone{id}"));
    self.finish_pointer(*dest,&target);
   }
   Op::VecSwap{dest,source,left,right}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    for index in [*left,*right]{
     self.nonnegative(index,kind(index)?);
     let valid=self.temp();self.line(format!("{valid} = icmp ult i64 {}, {length}",reg(index)));self.check_false_traps(&valid);
    }
    let target=self.snapshot_heap(shape,&pointer,kind(*dest)?,&length,&capacity)?;
    self.swap_elements(shape,&target,&reg(*left),&reg(*right))?;
    self.finish_pointer(*dest,&target);
   }
   Op::VecPush{dest,source,value}|Op::VecInsert{dest,source,value,..}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(child)?;
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    let index=if let Op::VecInsert{index,..}=op{
     self.nonnegative(*index,kind(*index)?);
     let valid=self.temp();self.line(format!("{valid} = icmp ule i64 {}, {length}",reg(*index)));self.check_false_traps(&valid);
     reg(*index)
    }else{length.clone()};
    let newlen=self.checked_sum(&length,"1");let capacity=self.maximum(&capacity,&newlen);
    let target=self.allocate_heap(kind(*dest)?,&newlen,&capacity)?;
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {index}, {stride}"));
    let data=self.byte_pointer(&pointer,"24");let destination=self.byte_pointer(&target,"24");
    self.copy_bytes(&destination,&data,&bytes);
    let source=self.byte_pointer(&data,&bytes);
    let insertion=self.byte_pointer(&destination,&bytes);self.write_pointer(child,&insertion,*value)?;
    let destination=self.byte_pointer(&insertion,&stride.to_string());
    let rest=self.temp();self.line(format!("{rest} = sub i64 {length}, {index}"));
    let count=self.temp();self.line(format!("{count} = mul i64 {rest}, {stride}"));self.copy_bytes(&destination,&source,&count);
    self.manage_elements(kind(*dest)?,&target,&newlen,true)?;
    self.finish_pointer(*dest,&target);
   }
   Op::VecRemove{dest,updated,source,index}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(child)?;
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    self.nonnegative(*index,kind(*index)?);
    let valid=self.temp();self.line(format!("{valid} = icmp ult i64 {}, {length}",reg(*index)));self.check_false_traps(&valid);
    let newlen=self.temp();self.line(format!("{newlen} = sub i64 {length}, 1"));
    let target=self.allocate_heap(kind(*updated)?,&newlen,&capacity)?;
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {}, {stride}",reg(*index)));
    let data=self.byte_pointer(&pointer,"24");let destination=self.byte_pointer(&target,"24");
    self.copy_bytes(&destination,&data,&bytes);
    let removed=self.byte_pointer(&data,&bytes);self.read_pointer(child,&removed,*dest)?;
    let source=self.byte_pointer(&removed,&stride.to_string());let destination=self.byte_pointer(&destination,&bytes);
    let rest=self.temp();self.line(format!("{rest} = sub i64 {newlen}, {}",reg(*index)));
    let count=self.temp();self.line(format!("{count} = mul i64 {rest}, {stride}"));self.copy_bytes(&destination,&source,&count);
    self.manage_elements(kind(*updated)?,&target,&newlen,true)?;
    self.finish_pointer(*updated,&target);
   }
   Op::VecPop{dest,updated,source}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;let stride=size(child)?;
    let length=self.checked_length(shape,&pointer)?;let capacity=self.heap_capacity(shape,&pointer)?;
    let nonempty=self.temp();self.line(format!("{nonempty} = icmp ugt i64 {length}, 0"));
    let shorter=self.temp();self.line(format!("{shorter} = sub i64 {length}, 1"));
    let newlen=self.temp();self.line(format!("{newlen} = select i1 {nonempty}, i64 {shorter}, i64 0"));
    let target=self.snapshot_heap(shape,&pointer,kind(*updated)?,&newlen,&capacity)?;
    let option=kind(*dest)?;let result=self.stack_value(option,"zeroinitializer")?;
    let id=self.next;self.next+=1;
    self.line(format!("br i1 {nonempty}, label %vecpopped{id}, label %vecpopdone{id}"));self.label(format!("vecpopped{id}"));
    self.line(format!("store i8 1, ptr {result}, align 1"));
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {newlen}, {stride}"));
    let data=self.byte_pointer(&pointer,"24");let source=self.byte_pointer(&data,&bytes);
    let offset=option.variant_slot(SumVariant::Some).map_err(|e|CodegenError(e.0))?.payload_offset.unwrap();
    let destination=self.byte_pointer(&result,&offset.to_string());self.copy_bytes(&destination,&source,&stride.to_string());
    self.line(format!("br label %vecpopdone{id}"));self.label(format!("vecpopdone{id}"));
    self.line(format!("{} = load {}, ptr {result}, align 8",reg(*dest),ty(option)?));
    self.finish_pointer(*updated,&target);
   }
   _=>return Ok(false),
  }
  Ok(true)
 }
 fn heap_capacity(&mut self,shape:&ValueShape,pointer:&str)->Result<String>{
  self.checked_length(shape,pointer)?;
  let address=self.byte_pointer(pointer,"16");let result=self.temp();
  self.line(format!("{result} = load i64, ptr {address}, align 8"));Ok(result)
 }
 // Callers have checked the old length and retired dead aliases. A unique
 // Vec can replace a slot in place. For byte buffers the header records the
 // actual allocation capacity, which has no .cer-visible capacity accessor.
 fn reuse_or_copy_buffer(&mut self,shape:&ValueShape,source:Reg,length:&str,
  append_length:Option<&str>)->Result<String>{
  let pointer=reg(source);
  let cap_address=self.byte_pointer(&pointer,"16");let capacity=self.temp();
  self.line(format!("{capacity} = load i64, ptr {cap_address}, align 8"));
  let refs=self.temp();self.line(format!("{refs} = load i64, ptr {pointer}, align 8"));
  let unique=self.temp();self.line(format!("{unique} = icmp eq i64 {refs}, 1"));
  let reusable=if let Some(new_length)=append_length{
   let room=self.temp();self.line(format!("{room} = icmp ule i64 {new_length}, {capacity}"));
   let reusable=self.temp();self.line(format!("{reusable} = and i1 {unique}, {room}"));reusable
  }else{unique};
  let id=self.next;self.next+=1;
  self.line(format!("br i1 {reusable}, label %bufferreuse{id}, label %buffercopy{id}"));
  self.label(format!("bufferreuse{id}"));
  self.move_managed_pointer(source)?;
  self.line(format!("br label %bufferready{id}"));
  self.label(format!("buffercopy{id}"));
  let target=if let Some(new_length)=append_length{
   let (_,limit)=Self::heap_stride(shape)?;
   let grown=self.vector_storage(new_length,1,limit);
   let target=self.allocate_heap(shape,new_length,&grown)?;
   let data=self.byte_pointer(&pointer,"24");let output=self.byte_pointer(&target,"24");
   self.copy_bytes(&output,&data,length);
   target
  }else{
   self.snapshot_heap(shape,&pointer,shape,length,&capacity)?
  };
  let copied=self.current_label.clone();
  self.line(format!("br label %bufferready{id}"));
  self.label(format!("bufferready{id}"));
  let result=self.temp();
  self.line(format!("{result} = phi ptr [ {pointer}, %bufferreuse{id} ], [ {target}, %{copied} ]"));
  if let Some(new_length)=append_length{
   let len_address=self.byte_pointer(&result,"8");
   self.line(format!("store i64 {new_length}, ptr {len_address}, align 8"));
  }
  Ok(result)
 }
 fn move_managed_pointer(&mut self,source:Reg)->Result<()>{
  let (_,_,slot)=self.managed.iter().find(|(reg,_,_)|*reg==source)
   .ok_or_else(||CodegenError("native buffer source has no owner slot".into()))?;
  self.line(format!("store ptr null, ptr {slot}, align 8"));
  Ok(())
 }
 fn grow_unique_vector(&mut self,f:&Function,op:&Op,dead:&[Reg])->Result<()>{
  let (dest,source,value,index)=match *op{
   Op::VecPush{dest,source,value}=>(dest,source,value,None),
   Op::VecInsert{dest,source,value,index}=>(dest,source,value,Some(index)),
   _=>return fail("native Vec growth requires push or insert"),
  };
  // Loop Phis and completed aliases can leave ownership in stale SSA slots.
  // Clear only slots proven dead before testing for an independently held alias.
  for register in dead{self.release_managed_slot(*register)?;}
  let shape=&f.kinds[source.0];
  let ValueShape::Vector(child)=shape else{return fail("native append requires Vec");};
  let (stride,limit)=Self::heap_stride(shape)?;
  let pointer=reg(source);
  let length=self.checked_length(shape,&pointer)?;
  let at=if let Some(index)=index{
   self.nonnegative(index,&f.kinds[index.0]);
   let valid=self.temp();self.line(format!("{valid} = icmp ule i64 {}, {length}",reg(index)));self.check_false_traps(&valid);
   let at=self.temp();self.line(format!("{at} = mul i64 {}, {stride}",reg(index)));at
  }else{
   let at=self.temp();self.line(format!("{at} = mul i64 {length}, {stride}"));at
  };
  let cap_address=self.byte_pointer(&pointer,"16");
  let capacity=self.temp();
  self.line(format!("{capacity} = load i64, ptr {cap_address}, align 8"));
  let newlen=self.checked_sum(&length,"1");
  let newcap=self.maximum(&capacity,&newlen);
  let refs=self.temp();
  self.line(format!("{refs} = load i64, ptr {pointer}, align 8"));
  let unique=self.temp();self.line(format!("{unique} = icmp eq i64 {refs}, 1"));
  // Physical storage rounds up to the next power of two, capped by the
  // byte/item limit. At logical capacity a non-power of two still has room.
  let max_heap=celc_mir::sum_layout::max_heap_bytes().min((i64::MAX as usize)-24);
  let effective_limit=limit.min(max_heap/stride.max(1));
  let below=self.temp();let previous=self.temp();let bits=self.temp();
  let spare=self.temp();let within=self.temp();let rounded=self.temp();let room=self.temp();
  self.line(format!("{below} = icmp ult i64 {length}, {capacity}"));
  self.line(format!("{previous} = sub i64 {capacity}, 1"));
  self.line(format!("{bits} = and i64 {previous}, {capacity}"));
  self.line(format!("{spare} = icmp ne i64 {bits}, 0"));
  self.line(format!("{within} = icmp ult i64 {capacity}, {effective_limit}"));
  self.line(format!("{rounded} = and i1 {spare}, {within}"));
  self.line(format!("{room} = or i1 {below}, {rounded}"));
  let reusable=self.temp();self.line(format!("{reusable} = and i1 {unique}, {room}"));
  let suffix=if index.is_some(){
   let bytes=self.temp();let count=self.temp();
   self.line(format!("{bytes} = mul i64 {length}, {stride}"));
   self.line(format!("{count} = sub i64 {bytes}, {at}"));Some(count)
  }else{None};
  let data=self.byte_pointer(&pointer,"24");
  let id=self.next;self.next+=1;
  self.line(format!("br i1 {reusable}, label %vecpushreuse{id}, label %vecpushcopy{id}"));
  self.label(format!("vecpushreuse{id}"));
  let insertion=self.byte_pointer(&data,&at);
  if let Some(count)=&suffix{
   let shifted=self.byte_pointer(&insertion,&stride.to_string());
   // Moving the suffix changes its slots, while its child references
   // stay owned by the same buffer.
   self.line(format!("call void @llvm.memmove.p0.p0.i64(ptr align 1 {shifted}, ptr align 1 {insertion}, i64 {count}, i1 false)"));
  }
  self.write_pointer(child,&insertion,value)?;
  self.manage_value(child,&reg(value),true)?;
  let len_address=self.byte_pointer(&pointer,"8");
  self.line(format!("store i64 {newlen}, ptr {len_address}, align 8"));
  self.line(format!("store i64 {newcap}, ptr {cap_address}, align 8"));
  // Move the unique caller-local reference into the new SSA definition.
  self.move_managed_pointer(source)?;
  let reused=self.current_label.clone();
  self.line(format!("br label %vecpushdone{id}"));
  self.label(format!("vecpushcopy{id}"));
  let target=self.allocate_heap(shape,&newlen,&newcap)?;
  let output=self.byte_pointer(&target,"24");
  self.copy_bytes(&output,&data,&at);
  let insertion=self.byte_pointer(&output,&at);
  if let Some(count)=&suffix{
   let old_suffix=self.byte_pointer(&data,&at);
   let new_suffix=self.byte_pointer(&insertion,&stride.to_string());
   self.copy_bytes(&new_suffix,&old_suffix,count);
  }
  self.write_pointer(child,&insertion,value)?;
  self.manage_elements(shape,&target,&newlen,true)?;
  let copied=self.current_label.clone();
  self.line(format!("br label %vecpushdone{id}"));
  self.label(format!("vecpushdone{id}"));
  self.line(format!("{} = phi ptr [ {pointer}, %{reused} ], [ {target}, %{copied} ]",reg(dest)));
  Ok(())
 }
 fn release_managed_slot(&mut self,reg:Reg)->Result<()>{
  let (_,shape,slot)=self.managed.iter().find(|(register,_,_)|*register==reg)
   .ok_or_else(||CodegenError("managed SSA register has no slot".into()))?.clone();
  let old=self.temp();
  self.line(format!("{old} = load {}, ptr {slot}, align 8",ty(&shape)?));
  self.manage_value(&shape,&old,false)?;
  self.line(format!("store {} zeroinitializer, ptr {slot}, align 8",ty(&shape)?));
  Ok(())
 }
 fn finish_pointer(&mut self,dest:Reg,pointer:&str){
  self.line(format!("{} = getelementptr i8, ptr {pointer}, i64 0",reg(dest)));
 }
 /// A buffer owns references only for its active prefix. Capacity bytes
 /// and temporary byte-swaps carry no independent ownership obligation.
 fn manage_elements(&mut self,shape:&ValueShape,pointer:&str,length:&str,retain:bool)->Result<()>{
  let child=match shape{ValueShape::Vector(child)|ValueShape::Slice(child)|ValueShape::Map(child)=>child,_=>return Ok(())};
  if !child.contains_heap(){return Ok(());}
  let stride=size(child)?;let id=self.next;self.next+=1;
  let map=matches!(shape,ValueShape::Map(_))&&!self.native_profile;
  let (end,header)=if map{
   let header=self.temp();let used=self.temp();
   self.line(format!("{header} = call i64 @.cel.map.header(ptr {pointer})"));
   self.line(format!("{used} = call i64 @.cel.map.used(i64 {header}, i64 {length})"));
   (used,header)
  }else{(length.to_string(),String::new())};
  let entry=self.current_label.clone();let cursor=self.temp();let next=self.temp();
  self.line(format!("br label %vecelements{id}"));self.label(format!("vecelements{id}"));
  self.line(format!("{cursor} = phi i64 [ 0, %{entry} ], [ {next}, %vecelementnext{id} ]"));
  let active=self.temp();self.line(format!("{active} = icmp ult i64 {cursor}, {end}"));
  self.line(format!("br i1 {active}, label %vecelement{id}, label %vecelementsdone{id}"));
  self.label(format!("vecelement{id}"));
  if map{
   let occupied=self.temp();
   self.line(format!("{occupied} = call i1 @.cel.map.active(ptr {pointer}, i64 {header}, i64 {stride}, i64 {cursor})"));
   self.line(format!("br i1 {occupied}, label %mapoccupied{id}, label %vecelementnext{id}"));
   self.label(format!("mapoccupied{id}"));
  }
  let relative=self.temp();self.line(format!("{relative} = mul i64 {cursor}, {stride}"));
  let offset=self.temp();self.line(format!("{offset} = add i64 {relative}, 24"));
  let address=self.byte_pointer(pointer,&offset);let value=self.temp();
  self.line(format!("{value} = load {}, ptr {address}, align 1",ty(child)?));
  self.manage_value(child,&value,retain)?;
  self.line(format!("br label %vecelementnext{id}"));self.label(format!("vecelementnext{id}"));
  self.line(format!("{next} = add i64 {cursor}, 1"));self.line(format!("br label %vecelements{id}"));
  self.label(format!("vecelementsdone{id}"));Ok(())
 }
 fn ownership_helper(&mut self,shape:&ValueShape,retain:bool)->Result<String>{
  if let Some((_,_,name))=self.ownership_helpers.iter().find(|(kind,action,_)|kind==shape && *action==retain){
   return Ok(name.clone());
  }
  let name=format!("@.{}.manage{}",self.literal_prefix,self.ownership_helpers.len());
  let mut body=Writer::new();
  body.only_fresh_binaries=self.only_fresh_binaries;
  body.label("entry");
  body.manage_value(shape,"%value",retain)?;
  body.line("ret void");
  body.lines.splice(1..1,body.allocas);
  self.ownership_helper_lines+=body.lines.len()+2;
  self.literals.push(format!("define internal fastcc void {name}({} %value) {{\n{}\n}}",ty(shape)?,body.lines.join("\n")));
  self.ownership_helpers.push((shape.clone(),retain,name.clone()));
  Ok(name)
 }
 fn manage_value(&mut self,shape:&ValueShape,value:&str,retain:bool)->Result<()>{
  if !shape.contains_heap(){return Ok(());}
  // Large functions can repeat a full tag dispatch and element destructor for
  // every managed register at every early return. Share the emitted routine
  // once the caller grows large. Small routines keep their normal inline IR.
  if self.lines.len()>=OUTLINE_OWNERSHIP_AFTER && !self.literal_prefix.is_empty() && !self.native_profile && !self.recoverable && !self.poll{
   let compound=match shape{
    ValueShape::Vector(child)|ValueShape::Slice(child)|ValueShape::Map(child)=>!retain && child.contains_heap(),
    _=>!Self::heap(shape),
   };
   if compound{
    let helper=self.ownership_helper(shape,retain)?;
    self.line(format!("call fastcc void {helper}({} {value})",ty(shape)?));
    return Ok(());
   }
  }
  if let ValueShape::Vector(child)|ValueShape::Slice(child)|ValueShape::Map(child)=shape{
   if !retain && child.contains_heap(){
    // Shared headers share the same child references. Only the final
    // owner destroys elements, immediately before freeing the buffer.
    let id=self.next;self.next+=1;
    let isnull=self.temp();self.line(format!("{isnull} = icmp eq ptr {value}, null"));
    self.line(format!("br i1 {isnull}, label %vecrelease{id}, label %vecrc{id}"));self.label(format!("vecrc{id}"));
    let rc=self.temp();self.line(format!("{rc} = load i64, ptr {value}, align 8"));
    let last=self.temp();self.line(format!("{last} = icmp eq i64 {rc}, 1"));
    self.line(format!("br i1 {last}, label %vecdestroy{id}, label %vecrelease{id}"));self.label(format!("vecdestroy{id}"));
    let length=self.checked_length(shape,value)?;
    self.manage_elements(shape,value,&length,false)?;
    self.line(format!("br label %vecrelease{id}"));self.label(format!("vecrelease{id}"));
    self.line(format!("call void @.cel.heap.release(ptr {value})"));return Ok(());
   }
  }
  if Self::heap(shape){
   if !retain && *shape==ValueShape::Binary && !self.only_fresh_binaries{
    self.line(format!("call void @.cel.binary.release(ptr {value})"));return Ok(());
   }
   let action=if retain{"retain"}else{"release"};
   self.line(format!("call void @.cel.heap.{action}(ptr {value})"));return Ok(());
  }
  let pointer=self.stack_value(shape,value)?;
  match shape{
   ValueShape::Option(_)|ValueShape::Result(_,_)|ValueShape::Enum{..}=>{
    let variants=match shape{
     ValueShape::Option(_)=>vec![SumVariant::None,SumVariant::Some],
     ValueShape::Result(_,_)=>vec![SumVariant::Ok,SumVariant::Err],
     ValueShape::Enum{variants,..}=>(0..variants.len()).map(|n|SumVariant::Named(n as u32)).collect(),
     _=>unreachable!(),
    };
    let tag_ty=if shape.tag_size()==4{"i32"}else{"i8"};
    let tag_align=shape.tag_size().max(1);
    let tag=self.temp();self.line(format!("{tag} = load {tag_ty}, ptr {pointer}, align {tag_align}"));
    for variant in variants{
     let slot=shape.variant_slot(variant).map_err(|e|CodegenError(e.0))?;
     let Some(child)=slot.payload.filter(|child|child.contains_heap())else{continue;};
     let id=self.next;self.next+=1;
     let active=self.temp();self.line(format!("{active} = icmp eq {tag_ty} {tag}, {}",slot.tag));
     self.line(format!("br i1 {active}, label %managedchild{id}, label %managednext{id}"));
     self.label(format!("managedchild{id}"));
     let address=self.byte_pointer(&pointer,&slot.payload_offset.unwrap().to_string());
     let selected=self.temp();self.line(format!("{selected} = load {}, ptr {address}, align 1",ty(child)?));
     self.manage_value(child,&selected,retain)?;
     self.line(format!("br label %managednext{id}"));self.label(format!("managednext{id}"));
    }
   }
   ValueShape::Struct{..}=>{
    for slot in shape.field_slots().map_err(|e|CodegenError(e.0))?{
     let (offset,child,_)=slot.map_err(|e|CodegenError(e.0))?;
     if !child.contains_heap(){continue;}
     let address=self.byte_pointer(&pointer,&offset.to_string());let selected=self.temp();
     self.line(format!("{selected} = load {}, ptr {address}, align 1",ty(child)?));
     self.manage_value(child,&selected,retain)?;
    }
   }
   ValueShape::Array(child,len)=>{
    if child.contains_heap()&&*len>0{
     let stride=size(child)?;
     let child_ty=ty(child)?;
     let id=self.next;self.next+=1;
     let idx_slot=format!("%managed_arr_i{id}");
     self.allocas.push(format!("  {idx_slot} = alloca i64, align 8"));
     self.line(format!("store i64 0, ptr {idx_slot}, align 8"));
     self.line(format!("br label %managedarr{id}.head"));
     self.label(format!("managedarr{id}.head"));
     let idx=self.temp();self.line(format!("{idx} = load i64, ptr {idx_slot}, align 8"));
     let cond=self.temp();self.line(format!("{cond} = icmp ult i64 {idx}, {len}"));
     self.line(format!("br i1 {cond}, label %managedarr{id}.body, label %managedarr{id}.done"));
     self.label(format!("managedarr{id}.body"));
     let byte_off=self.temp();self.line(format!("{byte_off} = mul i64 {idx}, {stride}"));
     let address=self.byte_pointer(&pointer,&byte_off);
     let selected=self.temp();self.line(format!("{selected} = load {child_ty}, ptr {address}, align 1"));
     self.manage_value(child,&selected,retain)?;
     let next_idx=self.temp();self.line(format!("{next_idx} = add i64 {idx}, 1"));
     self.line(format!("store i64 {next_idx}, ptr {idx_slot}, align 8"));
     self.line(format!("br label %managedarr{id}.head"));
     self.label(format!("managedarr{id}.done"));
    }
   }
   _=>return fail("unsupported managed aggregate layout"),
  }
  Ok(())
 }
 fn register_managed(&mut self,definitions:&[celc_mir::heap_ownership::ManagedDefinition])->Result<()>{
  use celc_mir::heap_ownership::DefinitionMode;
  // Phi assignments are parallel: retain every incoming reference before
  // releasing any overwritten slot, including cross-swapped loop values.
  for definition in definitions{
   if matches!(definition.mode,DefinitionMode::Retain){
    let (_,shape,_)=self.managed.iter().find(|(r,_,_)|*r==definition.register)
     .ok_or_else(||CodegenError("managed SSA destination has no slot".into()))?.clone();
    self.manage_value(&shape,&reg(definition.register),true)?;
   }
  }
  for definition in definitions{
   let (_,shape,pointer)=self.managed.iter().find(|(r,_,_)|*r==definition.register)
    .ok_or_else(||CodegenError("managed SSA destination has no slot".into()))?.clone();
   let old=self.temp();self.line(format!("{old} = load {}, ptr {pointer}, align 8",ty(&shape)?));
   self.manage_value(&shape,&old,false)?;
   self.line(format!("store {} {}, ptr {pointer}, align 8",ty(&shape)?,reg(definition.register)));
  }
  Ok(())
 }
 fn cleanup_managed(&mut self)->Result<()>{
  self.cleanup_managed_except(None)
 }
 fn cleanup_managed_except(&mut self,transferred:Option<Reg>)->Result<()>{
  for (register,shape,pointer) in self.managed.clone(){
   if Some(register)==transferred{continue;}
   let old=self.temp();self.line(format!("{old} = load {}, ptr {pointer}, align 8",ty(&shape)?));
   self.manage_value(&shape,&old,false)?;
   self.line(format!("store {} zeroinitializer, ptr {pointer}, align 8",ty(&shape)?));
  }
  Ok(())
 }
 fn checked_length(&mut self,shape:&ValueShape,pointer:&str)->Result<String>{
  if Self::heap(shape){
   let (stride,limit)=Self::heap_stride(shape)?;let result=self.temp();
   if matches!(shape,ValueShape::Map(_))&&!self.native_profile{
    self.line(format!("{result} = call i64 @.cel.map.length(ptr {pointer}, i64 {stride})"));
   }else{
    self.line(format!("{result} = call i64 @.cel.heap.length(ptr {pointer}, i64 {stride}, i64 {limit})"));
   }
   return Ok(result);
  }
  if let ValueShape::Array(_,count)=shape{return Ok(count.to_string());}
  let capacity=shape.sequence_capacity().map_err(|e|CodegenError(e.0))?;
  let length=self.temp();self.line(format!("{length} = load i64, ptr {pointer}, align 8"));
  let valid=self.temp();self.line(format!("{valid} = icmp ule i64 {length}, {capacity}"));
  self.check_false_traps(&valid);Ok(length)
 }
 fn nonnegative(&mut self,index:Reg,shape:&ValueShape){
  if *shape==ValueShape::I64{
   let valid=self.temp();self.line(format!("{valid} = icmp sge i64 {}, 0",reg(index)));
   self.check_false_traps(&valid);
  }
 }
 fn read_pointer(&mut self,shape:&ValueShape,pointer:&str,dest:Reg)->Result<()>{
  if *shape==ValueShape::Bool{
   let byte=self.temp();self.line(format!("{byte} = load i8, ptr {pointer}, align 1"));
   let valid=self.temp();self.line(format!("{valid} = icmp ule i8 {byte}, 1"));
   self.check_false_traps(&valid);
   self.line(format!("{} = icmp eq i8 {byte}, 1",reg(dest)));
  }else{self.line(format!("{} = load {}, ptr {pointer}, align 1",reg(dest),ty(shape)?));}
  Ok(())
 }
 fn write_pointer(&mut self,shape:&ValueShape,pointer:&str,value:Reg)->Result<()>{
  if *shape==ValueShape::Bool{
   let byte=self.temp();self.line(format!("{byte} = zext i1 {} to i8",reg(value)));
   self.line(format!("store i8 {byte}, ptr {pointer}, align 1"));
  }else{self.line(format!("store {} {}, ptr {pointer}, align 1",ty(shape)?,reg(value)));}
  Ok(())
 }
 fn copy_bytes(&mut self,dest:&str,source:&str,length:&str){
  if self.native_profile{let cost=self.temp();self.line(format!("{cost} = udiv i64 {length}, 64"));self.native_tick(&cost);}
  self.line(format!("call void @llvm.memcpy.p0.p0.i64(ptr align 1 {dest}, ptr align 1 {source}, i64 {length}, i1 false)"));
 }
 fn text_boundary(&mut self,pointer:&str,length:&str,index:&str,data_offset:usize){
  let at_end=self.temp();self.line(format!("{at_end} = icmp eq i64 {index}, {length}"));
  let id=self.next;self.next+=1;
  self.line(format!("br i1 {at_end}, label %textboundary{id}, label %textcheck{id}"));
  self.label(format!("textcheck{id}"));
  let offset=self.temp();self.line(format!("{offset} = add i64 {index}, {data_offset}"));
  let address=self.byte_pointer(pointer,&offset);
  let byte=self.temp();self.line(format!("{byte} = load i8, ptr {address}, align 1"));
  let bits=self.temp();self.line(format!("{bits} = and i8 {byte}, 192"));
  let valid=self.temp();self.line(format!("{valid} = icmp ne i8 {bits}, 128"));
  self.check_false_traps(&valid);
  self.line(format!("br label %textboundary{id}"));self.label(format!("textboundary{id}"));
 }
 fn text_equal(&mut self,shape:&ValueShape,left:Reg,right:Reg,dest:Reg,negated:bool)->Result<()>{
  let lhs=self.sequence_pointer(shape,left)?;let rhs=self.sequence_pointer(shape,right)?;
  let llen=self.checked_length(shape,&lhs)?;let rlen=self.checked_length(shape,&rhs)?;
  let offset=Self::data_offset(shape).to_string();
  let lbytes=self.byte_pointer(&lhs,&offset);let rbytes=self.byte_pointer(&rhs,&offset);
  let samelen=self.temp();self.line(format!("{samelen} = icmp eq i64 {llen}, {rlen}"));
  // Heap buffers have independent capacities. Never read the left length
  // from a shorter right allocation when lengths differ.
  let compared_len=self.temp();self.line(format!("{compared_len} = select i1 {samelen}, i64 {llen}, i64 0"));
  let compared=self.temp();self.line(format!("{compared} = call i32 @memcmp(ptr {lbytes}, ptr {rbytes}, i64 {compared_len})"));
  let samebytes=self.temp();self.line(format!("{samebytes} = icmp eq i32 {compared}, 0"));
  let equal=if negated{self.temp()}else{reg(dest)};
  self.line(format!("{equal} = and i1 {samebytes}, {samelen}"));
  if negated{self.line(format!("{} = xor i1 {equal}, true",reg(dest)));}Ok(())
 }
 fn print_text(&mut self,shape:&ValueShape,source:Reg)->Result<()>{
  let pointer=self.sequence_pointer(shape,source)?;
  let length=self.checked_length(shape,&pointer)?;
  let entry=self.current_label.clone();let id=self.next;self.next+=1;
  let cursor=self.temp();let next=self.temp();
  self.line(format!("br label %textprint{id}"));self.label(format!("textprint{id}"));
  self.line(format!("{cursor} = phi i64 [ 0, %{entry} ], [ {next}, %textbyte{id} ]"));
  let more=self.temp();self.line(format!("{more} = icmp ult i64 {cursor}, {length}"));
  self.line(format!("br i1 {more}, label %textbyte{id}, label %textprinted{id}"));
  self.label(format!("textbyte{id}"));
  let offset=self.temp();self.line(format!("{offset} = add i64 {cursor}, {}",Self::data_offset(shape)));
  let address=self.byte_pointer(&pointer,&offset);
  let byte=self.temp();self.line(format!("{byte} = load i8, ptr {address}, align 1"));
  let wide=self.temp();self.line(format!("{wide} = zext i8 {byte} to i32"));
  self.line(format!("call i32 @putchar(i32 {wide})"));
  self.line(format!("{next} = add i64 {cursor}, 1"));
  self.line(format!("br label %textprint{id}"));self.label(format!("textprinted{id}"));Ok(())
 }
 fn text_query(&mut self,output:&ValueShape,dest:Reg,source:Reg,needle:Reg,
  query:&nested::TextQuery)->Result<()>{
  use nested::TextQuery;
  let source=reg(source);let needle=reg(needle);
  let length=self.checked_length(&ValueShape::HeapText,&source)?;
  let needle_length=self.checked_length(&ValueShape::HeapText,&needle)?;
  let data=self.byte_pointer(&source,"24");let pattern=self.byte_pointer(&needle,"24");
  let result=self.stack_value(output,"zeroinitializer")?;
  let id=self.next;self.next+=1;
  let enough=self.temp();self.line(format!("{enough} = icmp ule i64 {needle_length}, {length}"));
  self.line(format!("br i1 {enough}, label %textqueryentry{id}, label %textquerydone{id}"));
  self.label(format!("textqueryentry{id}"));
  let position=match query{
   TextQuery::StartsWith|TextQuery::EndsWith=>{
    let offset=if matches!(query,TextQuery::EndsWith){
     let offset=self.temp();self.line(format!("{offset} = sub i64 {length}, {needle_length}"));offset
    }else{"0".to_string()};
    let candidate=self.byte_pointer(&data,&offset);
    let compared=self.temp();self.line(format!("{compared} = call i32 @memcmp(ptr {candidate}, ptr {pattern}, i64 {needle_length})"));
    let matches=self.temp();self.line(format!("{matches} = icmp eq i32 {compared}, 0"));
    self.line(format!("br i1 {matches}, label %textqueryfound{id}, label %textquerydone{id}"));
    offset
   }
   TextQuery::Contains|TextQuery::Find=>{
    let position=self.temp();
    self.line(format!("{position} = call i64 @.cel.text.find(ptr {data}, i64 {length}, ptr {pattern}, i64 {needle_length})"));
    let matches=self.temp();self.line(format!("{matches} = icmp ne i64 {position}, -1"));
    self.line(format!("br i1 {matches}, label %textqueryfound{id}, label %textquerydone{id}"));
    position
   }
  };
  self.label(format!("textqueryfound{id}"));
  if matches!(query,TextQuery::Find){
   let slot=output.variant_slot(SumVariant::Some).map_err(|e|CodegenError(e.0))?;
   self.line(format!("store i8 {}, ptr {result}, align 1",slot.tag));
   let payload=self.byte_pointer(&result,&slot.payload_offset.ok_or_else(||CodegenError("String find requires Option<u64>".into()))?.to_string());
   self.line(format!("store i64 {position}, ptr {payload}, align 1"));
  }else{self.line(format!("store i1 true, ptr {result}, align 1"));}
  self.line(format!("br label %textquerydone{id}"));self.label(format!("textquerydone{id}"));
  self.line(format!("{} = load {}, ptr {result}, align 8",reg(dest),ty(output)?));Ok(())
 }
 fn check_false_traps(&mut self,condition:&str){
  let id=self.next;self.next+=1;
  if self.recoverable{
   self.line(format!(
    "br i1 {condition}, label %nestedok{id}, label %actor_failure"
   ));
  }else{
   self.line(format!(
    "br i1 {condition}, label %nestedok{id}, label %nestedtrap{id}"
   ));
   self.label(format!("nestedtrap{id}"));
   self.line("call void @llvm.trap()");
   self.line("unreachable");
  }
  self.label(format!("nestedok{id}"));
 }
 /// Cooperative Actor execution budget. Every entered MIR basic block
 /// consumes one fuel unit, including loop headers and short-circuit
 /// subexpressions. Exhaustion returns failure; it never traps or
 /// publishes state. Phi instructions must remain before this tick.
 fn budget_tick(&mut self){
  if self.native_profile{self.native_tick("1");return;}
  let current=self.temp();
  self.line(format!("{current} = load i64, ptr %fuel, align 8"));
  let positive=self.temp();
  self.line(format!("{positive} = icmp ne i64 {current}, 0"));
  self.check_false_traps(&positive);
  let next=self.temp();
  self.line(format!("{next} = sub i64 {current}, 1"));
  self.line(format!("store i64 {next}, ptr %fuel, align 8"));
 }
 fn native_tick(&mut self,cost:&str){
  let valid=self.temp();
  self.line(format!("{valid} = call i1 @cel_native_tick_v1(i64 {cost})"));
  if self.poll&&!self.native_profile{
   // Cost probe only: `run_jit` never opens a meter scope, so `charge()`
   // cannot fail. Do not emit an unrecoverable trap for a diagnostic call.
   // If a meter scope is attached later, `charge()` still records `m.error`
   // and `cel_native_end_v1` reports it to the host instead of crashing.
   return;
  }
  self.check_false_traps(&valid);
 }
 fn tag_type(shape:&ValueShape)->&'static str{
  if shape.tag_size()==4{"i32"}else{"i8"}
 }
 fn tag(&mut self,shape:&ValueShape,source:Reg)->Result<String>{
  let max=match shape{
   ValueShape::Option(_)|ValueShape::Result(_,_)=>1,
   ValueShape::Enum{variants,..} if !variants.is_empty()=>variants.len()-1,
   _=>return fail("native tag test requires a nonempty enum or sum"),
  };
  let aggregate=ty(shape)?;
  let tag_ty=Self::tag_type(shape);
  let tag=if shape.tag_size()==4{
   let mut combined="0".to_string();
   for byte in 0..4{
    let raw=self.temp();self.line(format!("{raw} = extractvalue {aggregate} {}, {byte}",reg(source)));
    let wide=self.temp();self.line(format!("{wide} = zext i8 {raw} to i32"));
    let part=if byte==0{wide}else{
     let shifted=self.temp();self.line(format!("{shifted} = shl i32 {wide}, {}",byte*8));shifted
    };
    let next=self.temp();self.line(format!("{next} = or i32 {combined}, {part}"));combined=next;
   }
   combined
  }else{
   let tag=self.temp();
   self.line(format!("{tag} = extractvalue {aggregate} {}, 0",reg(source)));
   tag
  };
  let valid=self.temp();
  self.line(format!("{valid} = icmp ule {tag_ty} {tag}, {max}"));
  self.check_false_traps(&valid);
  Ok(tag)
 }
 fn value_byte(&mut self,shape:&ValueShape,source:Reg,byte:usize)->Result<String>{
  Ok(match shape{
   ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_)|ValueShape::Float(_)|ValueShape::Char=>{
    let (integer,bits)=if let ValueShape::Float(width)=shape{
     let integer=format!("i{}",width.bits());let bits=self.temp();
     self.line(format!("{bits} = bitcast {} {} to {integer}",ty(shape)?,reg(source)));
     (integer,bits)
    }else{(ty(shape)?,reg(source))};
    if integer=="i8"{return Ok(bits);}
    let part=if byte==0{bits}else{
     let shifted=self.temp();
     self.line(format!("{shifted} = lshr {integer} {bits}, {}",byte*8));
     shifted
    };
    let narrow=self.temp();
    self.line(format!("{narrow} = trunc {integer} {part} to i8"));narrow
   }
   ValueShape::Bool=>{
    let narrow=self.temp();
    self.line(format!("{narrow} = zext i1 {} to i8",reg(source)));narrow
   }
   ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>{
    let bits=self.temp();self.line(format!("{bits} = ptrtoint ptr {} to i64",reg(source)));
    let shifted=if byte==0{bits}else{
     let shifted=self.temp();self.line(format!("{shifted} = lshr i64 {bits}, {}",byte*8));shifted
    };
    let narrow=self.temp();self.line(format!("{narrow} = trunc i64 {shifted} to i8"));narrow
   }
   _=>{
    let narrow=self.temp();
    self.line(format!("{narrow} = extractvalue {} {}, {byte}",ty(shape)?,reg(source)));
    narrow
   }
  })
 }
 fn make(&mut self,shape:&ValueShape,dest:Reg,variant:SumVariant,
  payload:Option<Reg>,kinds:&[ValueShape])->Result<()>{
  let slot=shape.variant_slot(variant).map_err(|e|CodegenError(e.0))?;
  let aggregate=ty(shape)?;
  let first=if shape.tag_size()==4{
   let mut cur="zeroinitializer".to_string();
   let tag_bytes=slot.tag.to_le_bytes();
   for (idx,&b) in tag_bytes.iter().enumerate(){
    let next=if idx==3&&payload.is_none(){reg(dest)}else{self.temp()};
    self.line(format!("{next} = insertvalue {aggregate} {cur}, i8 {b}, {idx}"));
    cur=next;
   }
   cur
  }else{
   let first=if payload.is_some(){self.temp()}else{reg(dest)};
   self.line(format!(
    "{first} = insertvalue {aggregate} zeroinitializer, i8 {}, 0",slot.tag
   ));
   first
  };
  let Some(child)=slot.payload else{return Ok(());};
  let payload=payload.ok_or_else(||CodegenError("missing native nested payload".into()))?;
  if kinds.get(payload.0)!=Some(child){
   return fail("native recursive constructor payload shape mismatch");
  }
  let offset=slot.payload_offset.ok_or_else(||
   CodegenError("native recursive constructor has no payload offset".into())
  )?;
  let bytes=size(child)?;
  if bytes>64{
   let pointer=self.stack_value(shape,&first)?;
   let target=self.byte_pointer(&pointer,&offset.to_string());
   self.write_pointer(child,&target,payload)?;
   self.line(format!("{} = load {aggregate}, ptr {pointer}, align 8",reg(dest)));
   return Ok(());
  }
  if bytes==0{
   let pointer=self.stack_value(shape,&first)?;
   self.line(format!("{} = load {aggregate}, ptr {pointer}, align 8",reg(dest)));
   return Ok(());
  }
  let mut aggregate_value=first;
  for byte in 0..bytes{
   let encoded=self.value_byte(child,payload,byte)?;
   let target=if byte+1==bytes{reg(dest)}else{self.temp()};
   self.line(format!(
    "{target} = insertvalue {aggregate} {aggregate_value}, i8 {encoded}, {}",
    offset+byte
   ));
   aggregate_value=target;
  }
  Ok(())
 }
 fn extract(&mut self,shape:&ValueShape,dest:Reg,source:Reg,
  variant:SumVariant,kinds:&[ValueShape])->Result<()>{
  let slot=shape.variant_slot(variant).map_err(|e|CodegenError(e.0))?;
  let child=slot.payload.ok_or_else(||
   CodegenError("cannot extract payload from None".into())
  )?;
  if kinds.get(dest.0)!=Some(child){
   return fail("nested extraction target has the wrong type");
  }
  let tag=self.tag(shape,source)?;
  let selected=self.temp();
  self.line(format!("{selected} = icmp eq {} {tag}, {}",Self::tag_type(shape),slot.tag));
  self.check_false_traps(&selected);
  let offset=slot.payload_offset.ok_or_else(||
   CodegenError("nested extraction has no offset".into())
  )?;
  self.read_value(shape,source,child,offset,dest)
 }
 fn read_value(&mut self,shape:&ValueShape,source:Reg,child:&ValueShape,
  offset:usize,dest:Reg)->Result<()>{
  let outer=ty(shape)?;
  match child{
   ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>{
    let mut combined="0".to_string();
    for byte in 0..8{
     let raw=self.temp();self.line(format!("{raw} = extractvalue {outer} {}, {}",reg(source),offset+byte));
     let wide=self.temp();self.line(format!("{wide} = zext i8 {raw} to i64"));
     let part=if byte==0{wide}else{
      let shifted=self.temp();self.line(format!("{shifted} = shl i64 {wide}, {}",byte*8));shifted
     };
     let next=self.temp();self.line(format!("{next} = or i64 {combined}, {part}"));combined=next;
    }
    self.line(format!("{} = inttoptr i64 {combined} to ptr",reg(dest)));
   }
   ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_)|ValueShape::Float(_)|ValueShape::Char=>{
    let width=child.layout().map_err(|error|CodegenError(error.0))?.size;
    let float=matches!(child,ValueShape::Float(_));
    let integer=if float{format!("i{}",width*8)}else{ty(child)?};
    if width==1{
     self.line(format!("{} = extractvalue {outer} {}, {offset}",reg(dest),reg(source)));
     return Ok(());
    }
    let mut combined="0".to_string();
    for byte in 0..width{
     let raw=self.temp();
     self.line(format!(
      "{raw} = extractvalue {outer} {}, {}",reg(source),offset+byte
     ));
     let wide=self.temp();
     self.line(format!("{wide} = zext i8 {raw} to {integer}"));
     let part=if byte==0{wide}else{
      let shifted=self.temp();
      self.line(format!("{shifted} = shl {integer} {wide}, {}",byte*8));
      shifted
     };
     let output=if byte+1==width&&!float{reg(dest)}else{self.temp()};
     self.line(format!("{output} = or {integer} {combined}, {part}"));
     combined=output;
    }
    if float{self.line(format!("{} = bitcast {integer} {combined} to {}",reg(dest),ty(child)?));}
   }
   ValueShape::Bool=>{
    let raw=self.temp();
    self.line(format!(
     "{raw} = extractvalue {outer} {}, {offset}",reg(source)
    ));
    let valid=self.temp();
    self.line(format!("{valid} = icmp ule i8 {raw}, 1"));
    self.check_false_traps(&valid);
    self.line(format!("{} = icmp eq i8 {raw}, 1",reg(dest)));
   }
   ValueShape::Option(_)|ValueShape::Result(_,_)|
   ValueShape::Struct{..}|ValueShape::Enum{..}|ValueShape::Text|
   ValueShape::Array(_,_)=>{
    let inner=ty(child)?;
    let length=size(child)?;
    if length==0{
     let pointer=self.stack_value(child,"zeroinitializer")?;
     self.line(format!("{} = load {inner}, ptr {pointer}, align 8",reg(dest)));
     return Ok(());
    }
    if length>64{
     let pointer=self.stack_value(shape,&reg(source))?;
     let address=self.byte_pointer(&pointer,&offset.to_string());
     self.read_pointer(child,&address,dest)?;
     return Ok(());
    }
    let mut combined="zeroinitializer".to_string();
    for byte in 0..length{
     let part=self.temp();
     self.line(format!(
      "{part} = extractvalue {outer} {}, {}",reg(source),offset+byte
     ));
     let output=if byte+1==length{reg(dest)}else{self.temp()};
     self.line(format!(
      "{output} = insertvalue {inner} {combined}, i8 {part}, {byte}"
     ));
     combined=output;
    }
   }
  }
  Ok(())
 }
 /// Checked integer arithmetic produces exactly one SSA value and
 /// traps on signed/unsigned overflow, without exposing poison.
 fn checked_arithmetic(&mut self,operation:&str,integer:&str,dest:Reg,
  left:&str,right:&str){
  let pair=self.temp();
  self.line(format!(
   "{pair} = call {{ {integer}, i1 }} @llvm.{operation}.with.overflow.{integer}({integer} {left}, {integer} {right})"
  ));
  self.line(format!(
   "{} = extractvalue {{ {integer}, i1 }} {pair}, 0",reg(dest)
  ));
  let overflow=self.temp();
  self.line(format!("{overflow} = extractvalue {{ {integer}, i1 }} {pair}, 1"));
  let safe=self.temp();
  self.line(format!("{safe} = xor i1 {overflow}, true"));
  self.check_false_traps(&safe);
 }
 fn integer_division(&mut self,dest:Reg,left:Reg,right:Reg,
  shape:&ValueShape,remainder:bool)->Result<()>{
  let signed=shape.signed_integer();let integer=ty(shape)?;
  let nonzero=self.temp();
  self.line(format!("{nonzero} = icmp ne {integer} {}, 0",reg(right)));
  self.check_false_traps(&nonzero);
  if signed{
   let min=self.temp();
   let bits=match shape{ValueShape::Narrow(kind)=>kind.bits(),ValueShape::Wide(_)=>128,_=>64};
   let minimum=i128::MIN>>(128-bits);
   self.line(format!(
    "{min} = icmp eq {integer} {}, {minimum}",reg(left)
   ));
   let minus_one=self.temp();
   self.line(format!(
    "{minus_one} = icmp eq {integer} {}, -1",reg(right)
   ));
   let overflow=self.temp();
   self.line(format!("{overflow} = and i1 {min}, {minus_one}"));
   let safe=self.temp();
   self.line(format!("{safe} = xor i1 {overflow}, true"));
   self.check_false_traps(&safe);
  }
  if matches!(shape,ValueShape::Wide(_)){
   let (numerator,denominator)=(reg(left),reg(right));
   let (a,b,sign)=if signed{
    let (a,negative_a)=self.wide_magnitude(&numerator);
    let (b,negative_b)=self.wide_magnitude(&denominator);
    let negative=if remainder{negative_a}else{
     let opposite=self.temp();
     self.line(format!("{opposite} = xor i1 {negative_a}, {negative_b}"));
     opposite
    };
    (a,b,Some(negative))
   }else{(numerator,denominator,None)};
   let pair=self.temp();
   self.line(format!("{pair} = call {{ i128, i128 }} @cel_divrem_u128(i128 {a}, i128 {b})"));
   let result=if sign.is_some(){self.temp()}else{reg(dest)};
   self.line(format!("{result} = extractvalue {{ i128, i128 }} {pair}, {}",usize::from(remainder)));
   if let Some(negative)=sign{
    let inverted=self.temp();
    self.line(format!("{inverted} = sub i128 0, {result}"));
    self.line(format!("{} = select i1 {negative}, i128 {inverted}, i128 {result}",reg(dest)));
   }
   return Ok(());
  }
  let opcode=match (signed,remainder){
   (true,false)=>"sdiv",(false,false)=>"udiv",
   (true,true)=>"srem",(false,true)=>"urem",
  };
  self.line(format!(
   "{} = {opcode} {integer} {}, {}",reg(dest),reg(left),reg(right)
  ));
  Ok(())
 }
 fn wide_magnitude(&mut self,value:&str)->(String,String){
  let negative=self.temp();
  let negated=self.temp();
  let magnitude=self.temp();
  self.line(format!("{negative} = icmp slt i128 {value}, 0"));
  self.line(format!("{negated} = sub i128 0, {value}"));
  self.line(format!("{magnitude} = select i1 {negative}, i128 {negated}, i128 {value}"));
  (magnitude,negative)
 }
 pub(super) fn operation(&mut self,f:&Function,op:&Op,all:&HashMap<String,Signature>)
 ->Result<()>{
  self.operation_with_update(f,op,all,false)
 }
 fn operation_with_update(&mut self,f:&Function,op:&Op,all:&HashMap<String,Signature>,reuse:bool)
 ->Result<()>{
  if self.map_binary_operation(f,op,reuse)?{return Ok(());}
  if self.vector_operation(f,op)?{return Ok(());}
  let kind=|r:Reg|f.kinds.get(r.0).ok_or_else(||
   CodegenError("nested LLVM missing register type".into())
  );
  match op{
   Op::Const{dest,value}=>{
    let shape=kind(*dest)?;
    let text=match (shape,value){
     (ValueShape::HeapText,Value::Text(text))=>Some(text.as_str()),
     (ValueShape::Atom,Value::Atom(name))=>Some(name.as_ref()),
     _=>None,
    };
    if let Some(text)=text{
     let length=text.len().to_string();
     let literal=format!("@.{}.{}",self.literal_prefix,self.literals.len());
     let bytes=format!("[{} x i8]",text.len()+1);let contents=super::llvm_c_string(text);
     if self.borrowed_text.contains(dest){
      self.literals.push(format!("{literal} = private unnamed_addr constant {{ i64, i64, i64, {bytes} }} {{ i64 1, i64 {length}, i64 {length}, {bytes} {contents} }}, align 8"));
      self.finish_pointer(*dest,&literal);return Ok(());
     }
     let pointer=self.allocate_heap(shape,&length,&length)?;
     self.literals.push(format!("{literal} = private unnamed_addr constant {bytes} {contents}"));
     let destination=self.byte_pointer(&pointer,"24");self.copy_bytes(&destination,&literal,&length);
     self.finish_pointer(*dest,&pointer);return Ok(());
    }
    if let (ValueShape::Binary,Value::Bytes(raw_bytes))=(shape,value){
     let length=raw_bytes.len().to_string();
     let pointer=self.allocate_heap(shape,&length,&length)?;
     if !raw_bytes.is_empty(){
      let literal=format!("@.{}.{}",self.literal_prefix,self.literals.len());
      let arr_ty=format!("[{} x i8]",raw_bytes.len());
      let mut contents=String::with_capacity(raw_bytes.len()*3+4);
      contents.push_str("c\"");
      for &b in raw_bytes.as_slice(){
       use std::fmt::Write;
       let _=write!(contents,"\\{:02X}",b);
      }
      contents.push('"');
      self.literals.push(format!("{literal} = private unnamed_addr constant {arr_ty} {contents}"));
      let destination=self.byte_pointer(&pointer,"24");
      self.copy_bytes(&destination,&literal,&length);
     }
     self.finish_pointer(*dest,&pointer);return Ok(());
    }
    match value{
     Value::I64(n)=>self.line(format!(
      "{} = add {} 0, {n}",reg(*dest),ty(kind(*dest)?)?
     )),
     Value::U64(n)=>self.line(format!(
      "{} = add {} 0, {n}",reg(*dest),ty(kind(*dest)?)?
     )),
     Value::Float(FloatValue::F32(bits))=>self.line(format!("{} = bitcast i32 {bits} to float",reg(*dest))),
     Value::Float(FloatValue::F64(bits))=>self.line(format!("{} = bitcast i64 {bits} to double",reg(*dest))),
     Value::Wide(value)=>self.line(format!("{} = add i128 0, {value}",reg(*dest))),
     Value::Char(value)=>self.line(format!("{} = add i32 0, {}",reg(*dest),u32::from(*value))),
     Value::Bool(n)=>self.line(format!(
      "{} = icmp eq i1 {}, true",reg(*dest),n
     )),
     Value::Text(text)=>{
      let encoded=ValueShape::Text.encode(&Value::Text(text.clone())).map_err(|e|CodegenError(e.0))?;
      let mut bytes=encoded.iter().enumerate().filter(|(_,byte)|**byte!=0).collect::<Vec<_>>();
      if bytes.is_empty(){bytes.push((0,&encoded[0]));}
      let mut prior="zeroinitializer".to_string();
      for (index,(offset,byte)) in bytes.iter().enumerate(){
       let target=if index+1==bytes.len(){reg(*dest)}else{self.temp()};
       self.line(format!("{target} = insertvalue {} {prior}, i8 {byte}, {offset}",ty(&ValueShape::Text)?));
       prior=target;
      }
     }
     _=>return fail("native nested Const expects scalar value"),
    }
   }
   Op::Array{dest,elements}=>{
    let shape=kind(*dest)?;let pointer=self.stack_value(shape,"zeroinitializer")?;
    let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;
    let stride=size(child)?;
    for (index,value) in elements.iter().enumerate(){
     let offset=index.checked_mul(stride).ok_or_else(||CodegenError("array offset overflow".into()))?;
     let address=self.byte_pointer(&pointer,&offset.to_string());
     self.write_pointer(child,&address,*value)?;
    }
    self.line(format!("{} = load {}, ptr {pointer}, align 8",reg(*dest),ty(shape)?));
   }
   Op::Clone{dest,source}=>{
    // Bitwise value copy; the ownership plan retains its managed fields
    // after definition. Vec buffers remain shared until a snapshot write.
    let shape=kind(*source)?;let pointer=self.stack_value(shape,&reg(*source))?;
    self.line(format!("{} = load {}, ptr {pointer}, align 8",reg(*dest),ty(shape)?));
   }
   Op::Index{dest,source,index}|Op::WithIndex{dest,source,index,..}=>{
    let shape=kind(*source)?;
    if matches!(op,Op::WithIndex{..})&&matches!(shape,ValueShape::Map(_)|ValueShape::Binary){
     return fail("native Map/Binary index assignment is not supported");
    }
    let child=shape.sequence_element().map_err(|e|CodegenError(e.0))?;
    let pointer=self.sequence_pointer(shape,*source)?;
    let length=if let Some(len)=self.guarded_indices.get(dest){reg(*len)}else{
     let length=self.checked_length(shape,&pointer)?;
     self.nonnegative(*index,kind(*index)?);
     let valid=self.temp();self.line(format!("{valid} = icmp ult i64 {}, {length}",reg(*index)));
     self.check_false_traps(&valid);
     length
    };
    let stride=if *shape==ValueShape::Binary{1}else{size(child)?};
    let ordinal=if matches!(shape,ValueShape::Map(_))&&!self.native_profile{
     let position=self.temp();
     self.line(format!("{position} = call i64 @.cel.map.position(ptr {pointer}, i64 {length}, i64 {stride}, i64 {})",reg(*index)));
     position
    }else{reg(*index)};
    let offset=self.temp();self.line(format!("{offset} = mul i64 {ordinal}, {stride}"));
    let offset=if Self::data_offset(shape)!=0{
     let result=self.temp();self.line(format!("{result} = add i64 {offset}, {}",Self::data_offset(shape)));result
    }else{offset};
    if let Op::WithIndex{value,..}=op{
     let pointer=if reuse{
      self.reuse_or_copy_buffer(shape,*source,&length,None)?
     }else if matches!(shape,ValueShape::Vector(_)){
      let capacity=self.heap_capacity(shape,&pointer)?;
      self.snapshot_heap(shape,&pointer,shape,&length,&capacity)?
     }else{pointer};
     let address=self.byte_pointer(&pointer,&offset);
     if matches!(shape,ValueShape::Vector(_)) && child.contains_heap(){
      // The selected buffer already owns its current element. Protect the
      // replacement before dropping that reference, even for aliases.
      self.manage_value(child,&reg(*value),true)?;
      let previous=self.temp();self.line(format!("{previous} = load {}, ptr {address}, align 1",ty(child)?));
      self.manage_value(child,&previous,false)?;
     }
     self.write_pointer(child,&address,*value)?;
     if Self::heap(shape){self.finish_pointer(*dest,&pointer);}else{
      self.line(format!("{} = load {}, ptr {pointer}, align 8",reg(*dest),ty(shape)?));
     }
    }else{
     let address=self.byte_pointer(&pointer,&offset);
     if *shape==ValueShape::Binary{
      let byte=self.temp();self.line(format!("{byte} = load i8, ptr {address}, align 1"));
      self.line(format!("{} = zext i8 {byte} to i64",reg(*dest)));
     }else{self.read_pointer(child,&address,*dest)?;}
    }
   }
   Op::Len{dest,source}=>{
    let shape=kind(*source)?;let pointer=self.sequence_pointer(shape,*source)?;
    let length=self.checked_length(shape,&pointer)?;
    self.line(format!("{} = add i64 0, {length}",reg(*dest)));
   }
   Op::Slice{dest,source,start,end}=>{
    let shape=kind(*source)?;let output=kind(*dest)?;
    if matches!(shape,ValueShape::Map(_)){return fail("native Map slicing is not supported");}
    let pointer=self.sequence_pointer(shape,*source)?;
    let length=self.checked_length(shape,&pointer)?;
    self.nonnegative(*start,kind(*start)?);self.nonnegative(*end,kind(*end)?);
    let ordered=self.temp();self.line(format!("{ordered} = icmp ule i64 {}, {}",reg(*start),reg(*end)));
    self.check_false_traps(&ordered);
    let within=self.temp();self.line(format!("{within} = icmp ule i64 {}, {length}",reg(*end)));
    self.check_false_traps(&within);
    let stride=if matches!(shape,ValueShape::Text|ValueShape::HeapText){
     self.text_boundary(&pointer,&length,&reg(*start),Self::data_offset(shape));
     self.text_boundary(&pointer,&length,&reg(*end),Self::data_offset(shape));1
    }else if *shape==ValueShape::Binary{1}else{size(shape.sequence_element().map_err(|e|CodegenError(e.0))?)?};
    let count=self.temp();self.line(format!("{count} = sub i64 {}, {}",reg(*end),reg(*start)));
    if !Self::heap(output){
     // A large fixed array may be sliced into a smaller legacy snapshot.
     // Check the destination capacity before storing/copying its payload.
     let capacity=output.sequence_capacity().map_err(|e|CodegenError(e.0))?;
     let fits=self.temp();self.line(format!("{fits} = icmp ule i64 {count}, {capacity}"));
     self.check_false_traps(&fits);
    }
    let destination=if Self::heap(output){self.allocate_heap(output,&count,&count)?}else{
     let destination=self.stack_value(output,"zeroinitializer")?;
     self.line(format!("store i64 {count}, ptr {destination}, align 8"));destination
    };
    let offset=self.temp();self.line(format!("{offset} = mul i64 {}, {stride}",reg(*start)));
    let offset=if Self::data_offset(shape)!=0{
     let next=self.temp();self.line(format!("{next} = add i64 {offset}, {}",Self::data_offset(shape)));next
    }else{offset};
    let bytes=self.temp();self.line(format!("{bytes} = mul i64 {count}, {stride}"));
    let source=self.byte_pointer(&pointer,&offset);let target=self.byte_pointer(&destination,&Self::data_offset(output).to_string());
    self.copy_bytes(&target,&source,&bytes);
    self.manage_elements(output,&destination,&count,true)?;
    if Self::heap(output){self.finish_pointer(*dest,&destination);}else{
     self.line(format!("{} = load {}, ptr {destination}, align 8",reg(*dest),ty(output)?));
    }
   }
   Op::TextClone{dest,source}=>{
    let shape=kind(*source)?;let pointer=self.sequence_pointer(shape,*source)?;
    let length=self.checked_length(shape,&pointer)?;
    if Self::heap(shape){
     let target=self.snapshot_heap(shape,&pointer,kind(*dest)?,&length,&length)?;
     self.finish_pointer(*dest,&target);
    }else{
     self.line(format!("{} = load {}, ptr {pointer}, align 8",reg(*dest),ty(shape)?));
    }
   }
   Op::TextSplice{dest,source,start,end,replacement}=>{
    let shape=kind(*source)?;let pointer=reg(*source);let replacement=reg(*replacement);
    let length=self.checked_length(shape,&pointer)?;
    let replacement_length=self.checked_length(shape,&replacement)?;
    self.nonnegative(*start,kind(*start)?);self.nonnegative(*end,kind(*end)?);
    let ordered=self.temp();self.line(format!("{ordered} = icmp ule i64 {}, {}",reg(*start),reg(*end)));
    self.check_false_traps(&ordered);
    let within=self.temp();self.line(format!("{within} = icmp ule i64 {}, {length}",reg(*end)));
    self.check_false_traps(&within);
    self.text_boundary(&pointer,&length,&reg(*start),24);
    self.text_boundary(&pointer,&length,&reg(*end),24);
    let removed=self.temp();self.line(format!("{removed} = sub i64 {}, {}",reg(*end),reg(*start)));
    let kept=self.temp();self.line(format!("{kept} = sub i64 {length}, {removed}"));
    let newlen=self.checked_sum(&kept,&replacement_length);
    let destination=self.allocate_heap(kind(*dest)?,&newlen,&newlen)?;
    let data=self.byte_pointer(&pointer,"24");let output=self.byte_pointer(&destination,"24");
    self.copy_bytes(&output,&data,&reg(*start));
    let middle=self.byte_pointer(&output,&reg(*start));let replacement_data=self.byte_pointer(&replacement,"24");
    self.copy_bytes(&middle,&replacement_data,&replacement_length);
    let suffix_source=self.byte_pointer(&data,&reg(*end));
    let suffix_offset=self.checked_sum(&reg(*start),&replacement_length);
    let suffix_destination=self.byte_pointer(&output,&suffix_offset);
    let suffix_length=self.temp();self.line(format!("{suffix_length} = sub i64 {length}, {}",reg(*end)));
    self.copy_bytes(&suffix_destination,&suffix_source,&suffix_length);
    self.finish_pointer(*dest,&destination);
   }
   Op::TextTruncate{dest,source,length:requested}=>{
    let shape=kind(*source)?;let pointer=reg(*source);
    let length=self.checked_length(shape,&pointer)?;
    self.nonnegative(*requested,kind(*requested)?);
    let shorter=self.temp();self.line(format!("{shorter} = icmp ult i64 {}, {length}",reg(*requested)));
    let selected=self.temp();self.line(format!("{selected} = select i1 {shorter}, i64 {}, i64 {length}",reg(*requested)));
    self.text_boundary(&pointer,&length,&selected,24);
    let destination=self.snapshot_heap(shape,&pointer,kind(*dest)?,&selected,&selected)?;
    self.finish_pointer(*dest,&destination);
   }
   Op::TextQuery{dest,source,needle,query}=>{
    self.text_query(kind(*dest)?,*dest,*source,*needle,query)?;
   }
   Op::TextConcat{dest,left,right}=>{
    let shape=kind(*dest)?;
    let lhs=self.sequence_pointer(shape,*left)?;let rhs=self.sequence_pointer(shape,*right)?;
    let llen=self.checked_length(shape,&lhs)?;let rlen=self.checked_length(shape,&rhs)?;
    let total=self.checked_sum(&llen,&rlen);
    let destination=if reuse{
     self.reuse_or_copy_buffer(shape,*left,&llen,Some(&total))?
    }else if Self::heap(shape){self.allocate_heap(shape,&total,&total)?}else{
     let valid=self.temp();self.line(format!("{valid} = icmp ule i64 {total}, 240"));self.check_false_traps(&valid);
     let destination=self.stack_value(shape,"zeroinitializer")?;
     self.line(format!("store i64 {total}, ptr {destination}, align 8"));destination
    };
    let data_offset=Self::data_offset(shape).to_string();
    if !reuse{
     let target=self.byte_pointer(&destination,&data_offset);let source=self.byte_pointer(&lhs,&data_offset);
     self.copy_bytes(&target,&source,&llen);
    }
    let offset=self.temp();self.line(format!("{offset} = add i64 {llen}, {data_offset}"));
    let target=self.byte_pointer(&destination,&offset);let source=self.byte_pointer(&rhs,&data_offset);
    self.copy_bytes(&target,&source,&rlen);
    if Self::heap(shape){self.finish_pointer(*dest,&destination);}else{
     self.line(format!("{} = load {}, ptr {destination}, align 8",reg(*dest),ty(shape)?));
    }
   }
   Op::Record{dest,fields}=>{
    let shape=kind(*dest)?;
    let aggregate=ty(shape)?;
    let pointer=self.stack_value(shape,"zeroinitializer")?;
    for (source,slot) in fields.iter().zip(shape.field_slots().map_err(|e|CodegenError(e.0))?){
     let (offset,child,_)=slot.map_err(|e|CodegenError(e.0))?;
     let address=self.byte_pointer(&pointer,&offset.to_string());
     self.write_pointer(child,&address,*source)?;
    }
    self.line(format!("{} = load {aggregate}, ptr {pointer}, align 8",reg(*dest)));
   }
   Op::Field{dest,source,index}=>{
    let shape=kind(*source)?;
    let (offset,child)=shape.field_slot(*index).map_err(|e|CodegenError(e.0))?;
    self.read_value(shape,*source,child,offset,*dest)?;
   }
   Op::WithField{dest,source,index,value}=>{
    let shape=kind(*source)?;
    let (offset,child)=shape.field_slot(*index).map_err(|e|CodegenError(e.0))?;
    let aggregate=ty(shape)?;
    let bytes=size(child)?;
    if bytes==0{
     let pointer=self.stack_value(shape,&reg(*source))?;
     self.line(format!("{} = load {aggregate}, ptr {pointer}, align 8",reg(*dest)));
     return Ok(());
    }
    if bytes>64{
     let pointer=self.stack_value(shape,&reg(*source))?;
     let address=self.byte_pointer(&pointer,&offset.to_string());
     self.write_pointer(child,&address,*value)?;
     self.line(format!("{} = load {aggregate}, ptr {pointer}, align 8",reg(*dest)));
     return Ok(());
    }
    let mut combined=reg(*source);
    for byte in 0..bytes{
     let encoded=self.value_byte(child,*value,byte)?;
     let output=if byte+1==bytes{reg(*dest)}else{self.temp()};
     self.line(format!(
      "{output} = insertvalue {aggregate} {combined}, i8 {encoded}, {}",offset+byte
     ));
     combined=output;
    }
   }
   Op::Make{dest,variant,payload}=>{
    self.make(kind(*dest)?,*dest,*variant,*payload,&f.kinds)?;
   }
   Op::Test{dest,source,variant}=>{
    let shape=kind(*source)?;
    let tag=self.tag(shape,*source)?;
    let tag_value=shape.variant_slot(*variant)
     .map_err(|e|CodegenError(e.0))?.tag;
    self.line(format!(
     "{} = icmp eq {} {tag}, {tag_value}",reg(*dest),Self::tag_type(shape)
    ));
   }
   Op::Extract{dest,source,variant}=>{
    self.extract(kind(*source)?,*dest,*source,*variant,&f.kinds)?;
   }
   Op::Equal{dest,left,right}=>{
    if matches!(kind(*left)?,ValueShape::Text|ValueShape::HeapText|ValueShape::Atom){return self.text_equal(kind(*left)?,*left,*right,*dest,false);}
    let shape=kind(*left)?;
    let lhs=ty(shape)?;
    let opcode=if matches!(shape,ValueShape::Float(_)){"fcmp oeq"}else{"icmp eq"};
    self.line(format!(
     "{} = {opcode} {lhs} {}, {}",reg(*dest),reg(*left),reg(*right)
    ));
   }
   Op::Binary{dest,op,left,right}=>{
    let source=kind(*left)?;
    if matches!(source,ValueShape::Float(_)){
     let opcode=match op{
      Binary::Add=>"fadd",Binary::Subtract=>"fsub",Binary::Multiply=>"fmul",
      Binary::Divide=>"fdiv",Binary::Remainder=>"frem",
      Binary::Bits(_)=>return fail("bitwise operations require integers"),
      Binary::Less=>"fcmp olt",Binary::LessEqual=>"fcmp ole",
      Binary::Greater=>"fcmp ogt",Binary::GreaterEqual=>"fcmp oge",Binary::NotEqual=>"fcmp une",
     };
     self.line(format!("{} = {opcode} {} {}, {}",reg(*dest),ty(source)?,reg(*left),reg(*right)));
     return Ok(());
    }
    let signed=source.signed_integer();let integer=ty(source)?;
    let prefix=if signed{"s"}else{"u"};
    match op{
     Binary::Add|Binary::Subtract|Binary::Multiply=>{
      let operation=match op{
       Binary::Add=>"add",Binary::Subtract=>"sub",
       Binary::Multiply=>"mul",_=>unreachable!()
      };
      self.checked_arithmetic(&format!("{prefix}{operation}"),&integer,
       *dest,&reg(*left),&reg(*right));
     }
     Binary::Divide|Binary::Remainder=>{
      self.integer_division(*dest,*left,*right,source,*op==Binary::Remainder)?;
     }
     Binary::Bits(operator)=>{
      if operator.is_shift(){
       let width=size(source)?*8;
       let valid=self.temp();
       self.line(format!("{valid} = icmp ult {integer} {}, {width}",reg(*right)));
       self.check_false_traps(&valid);
      }
      let instruction=super::bitwise_opcode(*operator,signed);
      self.line(format!("{} = {instruction} {integer} {}, {}",reg(*dest),reg(*left),reg(*right)));
     }
     Binary::Less|Binary::LessEqual|Binary::Greater|Binary::GreaterEqual=>{
      let compare=match op{
       Binary::Less=>"lt",Binary::LessEqual=>"le",
       Binary::Greater=>"gt",Binary::GreaterEqual=>"ge",
       _=>unreachable!()
      };
      self.line(format!(
       "{} = icmp {prefix}{compare} {integer} {}, {}",
       reg(*dest),reg(*left),reg(*right)
      ));
     }
     Binary::NotEqual=>{
      if matches!(source,ValueShape::Text|ValueShape::HeapText|ValueShape::Atom){return self.text_equal(source,*left,*right,*dest,true);}
      self.line(format!(
       "{} = icmp ne {} {}, {}",reg(*dest),ty(source)?,
       reg(*left),reg(*right)
      ));
     }
    }
   }
   Op::Unary{dest,op,value}=>match op{
    Unary::Neg if matches!(kind(*value)?,ValueShape::Float(_))=>
     self.line(format!("{} = fneg {} {}",reg(*dest),ty(kind(*value)?)?,reg(*value))),
    Unary::Neg=>self.checked_arithmetic(
     "ssub",&ty(kind(*value)?)?,*dest,"0",&reg(*value)
    ),
    Unary::Not=>self.line(format!(
     "{} = xor i1 {}, true",reg(*dest),reg(*value)
    )),
    Unary::BitNot=>self.line(format!(
     "{} = xor {} {}, -1",reg(*dest),ty(kind(*value)?)?,reg(*value)
    )),
    Unary::IntCast=>{
     let src_shape=kind(*value)?;
     let dst_shape=kind(*dest)?;
     let src_bits=match src_shape{ValueShape::Narrow(k)=>k.bits(),ValueShape::Wide(_)=>128,_=>64};
     let dst_bits=match dst_shape{ValueShape::Narrow(k)=>k.bits(),ValueShape::Wide(_)=>128,_=>64};
     let src_signed=matches!(src_shape,ValueShape::I64|ValueShape::Wide(celc_parser::wide::WideInt::I128))||matches!(src_shape,ValueShape::Narrow(k) if k.signed());
     let src_ty=ty(src_shape)?;
     let dst_ty=ty(dst_shape)?;
     if src_bits>dst_bits{
      self.line(format!("{} = trunc {src_ty} {} to {dst_ty}",reg(*dest),reg(*value)));
     }else if src_bits<dst_bits{
      let inst=if src_signed{"sext"}else{"zext"};
      self.line(format!("{} = {inst} {src_ty} {} to {dst_ty}",reg(*dest),reg(*value)));
     }else{
      self.line(format!("{} = add {dst_ty} {}, 0",reg(*dest),reg(*value)));
     }
    }
   },
   Op::Call{name,args,..}|Op::CallUnit{name,args}=>{
    if let Some(table)=f.const_table(name){
     let Op::Call{dest,..}=op else{return fail("constant table must return a value");};
     let [key]=args.as_slice()else{return fail("constant table requires one key");};
     return self.const_table_lookup(name,table,*key,*dest);
    }
    if celc_mir::codecs::is_builtin(name){
     let Op::Call{dest,..}=op else{return fail("native value intrinsic requires a result");};
     return self.value_codec(f,*dest,name,args);
    }
    let sig=all.get(name).ok_or_else(||
     CodegenError("missing native recursive call signature".into())
    )?;
    if self.native_profile{
     if matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"){
      let [arg]=args.as_slice()else{return fail("native print requires one argument");};let valid=self.temp();
      if name=="print"{
       let shape=kind(*arg)?;let pointer=self.sequence_pointer(shape,*arg)?;let length=self.checked_length(shape,&pointer)?;let data=self.byte_pointer(&pointer,&Self::data_offset(shape).to_string());
       self.line(format!("{valid} = call i1 @cel_native_output_v1(ptr {data}, i64 {length})"));
      }else{
       let(value,tag)=match name.as_str(){"print_i64"=>(reg(*arg),0),"print_u64"=>(reg(*arg),1),_=>{let value=self.temp();self.line(format!("{value} = zext i1 {} to i64",reg(*arg)));(value,2)}};
       self.line(format!("{valid} = call i1 @cel_native_number_v1(i32 {tag}, i64 {value})"));
      }
      self.check_false_traps(&valid);return Ok(());
     }
     let arguments=args.iter().zip(&sig.parameters).map(|(arg,shape)|Ok(format!("{} {}",ty(shape)?,reg(*arg)))).collect::<Result<Vec<_>>>()?.join(", ");
     let result=match &sig.result{Some(shape)=>format!("{{ i1, {} }}",ty(shape)?),None=>"{ i1 }".into()};
     let answer=self.temp();self.line(format!("{answer} = call {result} @{}({}ptr %fuel)",symbol(name)?,if arguments.is_empty(){String::new()}else{format!("{arguments}, ")}));
     let valid=self.temp();self.line(format!("{valid} = extractvalue {result} {answer}, 0"));self.check_false_traps(&valid);
     if let Op::Call{dest,..}=op{self.line(format!("{} = extractvalue {result} {answer}, 1",reg(*dest)));}return Ok(());
    }
    if let Op::CallUnit{..}=op{
     if name=="print"{return self.print_text(kind(args[0])?,args[0]);}
     match name.as_str(){
      "print_i64"=>{self.line(format!("call void @.cel.print.i64(i64 {})",reg(args[0])));return Ok(());}
      "print_u64"=>{self.line(format!("call void @.cel.print.u64(i64 {})",reg(args[0])));return Ok(());}
      "print_bool"=>{self.line(format!("call void @.cel.print.bool(i1 {})",reg(args[0])));return Ok(());}
      _=>{}
     }
    }
    if name==&f.name && !self.poll && !f.recoverable{
     if let (Op::Call{dest,..},Some((_,limit)))=(op,celc_mir::nested::unsigned_identity_base(f)){
      let input=reg(args[0]);let stop=self.temp();let answer=self.temp();let id=self.next;self.next+=1;
      let from=self.current_label.clone();
      self.line(format!("{stop} = icmp ult i64 {input}, {limit}"));
      self.line(format!("br i1 {stop}, label %basejoin{id}, label %recurse{id}"));
      self.label(format!("recurse{id}"));
      self.line(format!("{answer} = call i64 @{}(i64 {input})",symbol(name)?));
      self.line(format!("br label %basejoin{id}"));
      self.label(format!("basejoin{id}"));
      self.line(format!("{} = phi i64 [ {input}, %{from} ], [ {answer}, %recurse{id} ]",reg(*dest)));
      return Ok(());
     }
    }
    let args=args.iter().zip(&sig.parameters).map(|(arg,kind)|
     Ok(format!("{} {}",ty(kind)?,reg(*arg)))
    ).collect::<Result<Vec<_>>>()?.join(", ");
    let name=symbol(name)?;
    if let Op::Call{dest,..}=op{
     let output=ty(kind(*dest)?)?;
     self.line(format!("{} = call {output} @{name}({args})",reg(*dest)));
    }else{self.line(format!("call void @{name}({args})"));}
   }
   Op::Phi{dest,sources}=>{
    let incoming=sources.iter().map(|(pred,r)|format!(
     "[ {}, %__nested_tail_{}__ ]",reg(*r),pred.0
    )).collect::<Vec<_>>().join(", ");
    self.line(format!(
     "{} = phi {} {incoming}",reg(*dest),ty(kind(*dest)?)?
    ));
   }
   _=>return fail("unsupported native MIR operation"),
  }
  Ok(())
 }
 fn function(&mut self,f:&Function,all:&HashMap<String,Signature>)
 ->Result<String>{
  self.lines.clear();self.next=0;self.tails.clear();self.allocas.clear();self.stack_bytes=0;self.managed.clear();self.literals.clear();
  self.ownership_helpers.clear();self.ownership_helper_lines=0;
  self.recoverable=f.recoverable;
  self.only_fresh_binaries=heap_snapshots::only_fresh_binaries(f);
  self.guarded_indices=if self.native_profile||self.poll||f.recoverable{HashMap::new()}else{celc_mir::vector_liveness::guarded_indices(f)};
  self.capacity_hints=if self.native_profile||self.poll||f.recoverable{HashMap::new()}else{counted_vectors::capacity_hints(f)};
  self.private_resets=if !self.native_profile && !self.poll && !f.recoverable &&
   !f.blocks.iter().flat_map(|b|&b.operations).any(|op|matches!(op,Op::Capacity{..})){
   celc_mir::vector_liveness::private_vec_resets(f).unwrap_or_default()
  }else{HashMap::new()};
  if f.recoverable && !self.native_profile && f.kinds.iter().chain(&f.captures).any(ValueShape::contains_heap){
   return fail("native Actor frames cannot contain heap String or Vec values");
  }
  let mut ownership=celc_mir::heap_ownership::plan(f).map_err(|e|CodegenError(e.0))?;
  let borrow_projections=!self.native_profile && !ownership.managed.is_empty() && borrows_until_return(f);
  if borrow_projections{
   let mut adopted=HashSet::new();
   ownership.parameters.clear();
   for op in &mut ownership.operations{
    op.definitions.retain(|def|matches!(def.mode,celc_mir::heap_ownership::DefinitionMode::Adopt));
    adopted.extend(op.definitions.iter().map(|def|def.register));
   }
   ownership.managed.retain(|r|adopted.contains(r));
  }
  self.borrowed_text=if self.native_profile{HashSet::new()}else{borrowed_text_literals(f)};
  let updates=celc_mir::vector_liveness::VectorPlan::for_native(f,!self.native_profile);
  // Transfer vector owners on the incoming edge. A self Phi keeps its slot
  // and a dead source gives up its reference without a retain/release pair.
  let mut vector_edges=std::collections::BTreeMap::new();
  if !self.native_profile && !self.poll && !borrow_projections && !f.recoverable {
   if let Some(plan)=&updates {
    for (to,block) in f.blocks.iter().enumerate(){
     let Some(Op::Phi{sources,..})=block.operations.first() else{continue};
     for (from,_) in sources{
      if let Some(edge)=plan.phi_edge(to,from.0){
       let phis=edge.assignments.iter().filter(|phi|matches!(f.kinds[phi.dest.0],ValueShape::Vector(_))).copied().collect::<Vec<_>>();
       if !phis.is_empty(){vector_edges.insert((from.0,to),phis);}
      }
     }
    }
   }
  }
  let edge_target=|from,to|if vector_edges.contains_key(&(from,to)){format!("vecedge{from}_{to}")}else{format!("bb{to}")};
  let obligations=ownership.operations.iter().map(|op|{
   let mut definitions=op.definitions.clone();
   definitions.retain(|definition|!self.borrowed_text.contains(&definition.register));
   if !self.native_profile&&matches!(f.blocks[op.block.0].operations[op.operation],Op::MapRemove{..}){
    for definition in &mut definitions{
     definition.mode=celc_mir::heap_ownership::DefinitionMode::Adopt;
    }
   }
   ((op.block.0,op.operation),definitions)
  }).collect::<HashMap<_,_>>();
  for &register in &ownership.managed{
   if self.borrowed_text.contains(&register){continue;}
   let shape=f.kinds[register.0].clone();let pointer=format!("%managed_r{}",register.0);
   let native_ty=ty(&shape)?;
   self.reserve_stack(size(&shape)?)?;
   self.allocas.push(format!("  {pointer} = alloca {native_ty}, align 8"));
   self.allocas.push(format!("  store {native_ty} zeroinitializer, ptr {pointer}, align 8"));
   self.managed.push((register,shape,pointer));
  }
  let name=symbol(&f.name)?;
  self.literal_prefix=format!("{name}.heapliteral");
  let output=return_ty(f)?;
  let mut args=f.signature.parameters.iter().zip(&f.parameters)
   .map(|(k,r)|Ok(format!("{} {}",ty(k)?,reg(*r))))
   .collect::<Result<Vec<_>>>()?;
  if f.recoverable{args.push("ptr %fuel".into());}
  // These generated Heap adapters only wrap the private codec result. Folding
  // them into the caller avoids passing byte-array aggregates across the ABI.
  let heap_adapter=!self.native_profile && !self.poll && !f.recoverable &&
   (f.name.starts_with("__cel_heap_new_") || f.name.starts_with("__cel_heap_unbox_")) &&
   f.blocks.iter().flat_map(|b|&b.operations).any(|op|matches!(op,Op::Call{name,..} if heap_snapshots::is_snapshot_codec(name)));
  // Fixed-size records and sums use byte arrays in the private ABI. Keep
  // small leaf transformations with their caller so LLVM can promote fields.
  let aggregate_leaf=!self.native_profile && !self.poll && celc_mir::nested::small_aggregate_leaf(f);
  // Keep hot recursive calls and their inlined base checks at a stable
  // cache-line offset as unrelated functions change size.
  let guarded_recursion=!self.native_profile && !self.poll && !f.recoverable &&
   celc_mir::nested::unsigned_identity_base(f).is_some() &&
   f.blocks.iter().flat_map(|b|&b.operations).any(|op|matches!(op,Op::Call{name,..} if name==&f.name));
  let attr=if heap_adapter||aggregate_leaf{" alwaysinline"}else if guarded_recursion{" align 64"}else{""};
  self.lines.push(format!("define {output} @{name}({}){attr} {{",args.join(", ")));
  for (i,block) in f.blocks.iter().enumerate(){
   self.label(format!("bb{i}"));
   let phi_count=block.operations.iter().take_while(|op|matches!(op,Op::Phi{..})).count();
   let mut phi_definitions=Vec::new();
   for (index,op) in block.operations.iter().take(phi_count).enumerate(){
    let Op::Phi{dest,sources}=op else{unreachable!()};
    if sources.iter().any(|(from,_)|vector_edges.contains_key(&(from.0,i))){
     let incoming=sources.iter().map(|(from,r)|{
      let label=if vector_edges.contains_key(&(from.0,i)){format!("{}.done",edge_target(from.0,i))}else{format!("__nested_tail_{}__",from.0)};
      format!("[ {}, %{label} ]",reg(*r))
     }).collect::<Vec<_>>().join(", ");
     self.line(format!("{} = phi {} {incoming}",reg(*dest),ty(&f.kinds[dest.0])?));
     if matches!(f.kinds[dest.0],ValueShape::Vector(_)){continue;}
    }else{self.operation(f,op,all)?;}
    if let Some(definitions)=obligations.get(&(i,index)){phi_definitions.extend(definitions.iter().cloned());}
   }
   if i==0{
    if self.native_profile{
     let entered=self.temp();self.line(format!("{entered} = call i1 @cel_native_enter_v1()"));self.line(format!("br i1 {entered}, label %native_entered, label %native_entry_failure"));self.label("native_entered");
    }
    let parameters=ownership.parameters.iter().map(|register|
     celc_mir::heap_ownership::ManagedDefinition{
      register:*register,mode:celc_mir::heap_ownership::DefinitionMode::Retain,
     }
    ).collect::<Vec<_>>();
    self.register_managed(&parameters)?;
   }
   self.register_managed(&phi_definitions)?;
   if self.native_profile||self.poll{self.native_tick(&(block.operations.len()+1).to_string());}else if f.recoverable{self.budget_tick();}
   for (index,op) in block.operations.iter().enumerate().skip(phi_count){
    let dead=updates.as_ref().and_then(|plan|plan.dead_slots_for_native_update(i,index));
    if let (Op::VecPush{..}|Op::VecInsert{..},Some(dead))=(op,dead){
     self.grow_unique_vector(f,op,dead)?;
    }else{
     if let Some(dead)=dead{
      for register in dead{
       if !self.borrowed_text.contains(register){self.release_managed_slot(*register)?;}
      }
     }
     self.operation_with_update(f,op,all,dead.is_some())?;
    }
    if let Some(definitions)=obligations.get(&(i,index)){self.register_managed(definitions)?;}
    if self.lines.len()+self.ownership_helper_lines>MAX_NATIVE_IR_LINES{
     return fail(format!("native recursive LLVM instruction expansion budget exceeded in {}",f.name));
    }
   }
   self.tails.insert(i,self.current_label.clone());
   match block.exit.as_ref().ok_or_else(||
    CodegenError("nested LLVM block has no terminator".into())
   )?{
    Exit::Return(r)=>{
     let transfer=borrow_projections && self.managed.iter().any(|(owned,_,_)|owned==r);
     if !transfer{self.manage_value(&f.kinds[r.0],&reg(*r),true)?;}
     self.cleanup_managed_except(transfer.then_some(*r))?;
     self.line(format!("ret {} {}",ty(&f.kinds[r.0])?,reg(*r)));
    }
    Exit::ReturnUnit=>{self.cleanup_managed()?;self.line("ret void");},
    Exit::ReturnCaptured{reply,values}=>{
     if self.native_profile{
      for value in reply.iter().chain(values){self.manage_value(&f.kinds[value.0],&reg(*value),true)?;}
      self.cleanup_managed()?;self.line("call void @cel_native_leave_v1()");
     }
     let result_ty=return_ty(f)?;
     let status=self.temp();
     self.line(format!(
      "{status} = insertvalue {result_ty} zeroinitializer, i1 true, 0"
     ));
     let mut assembled=status;
     for (at, value) in (1usize..).zip(reply.iter().chain(values.iter())){
      let kind=f.kinds.get(value.0)
       .ok_or_else(||CodegenError("Actor native return has invalid register".into()))?;
      let target=self.temp();
      self.line(format!(
       "{target} = insertvalue {result_ty} {assembled}, {} {}, {at}",
       ty(kind)?,reg(*value)
      ));
      assembled=target;
     }
     self.line(format!("ret {result_ty} {assembled}"));
    }
    Exit::Jump(b)=>self.line(format!("br label %{}",edge_target(i,b.0))),
    Exit::Branch{condition,yes,no}=>self.line(format!(
     "br i1 {}, label %{}, label %{}",reg(*condition),edge_target(i,yes.0),edge_target(i,no.0)
    )),
    Exit::Trap=>{
     self.cleanup_managed()?;
     if f.recoverable{
      self.line("br label %actor_failure");
     }else{
      self.line("call void @llvm.trap()");
      self.line("unreachable");
     }
    }
   }
  }
  for ((from,to),phis) in vector_edges{
   use celc_mir::vector_liveness::Transfer;
   self.label(format!("vecedge{from}_{to}"));
   for phi in phis.iter().filter(|p|p.source!=p.dest){
    match phi.transfer{
     Transfer::Copy=>self.manage_value(&f.kinds[phi.source.0],&reg(phi.source),true)?,
     Transfer::Move=>self.move_managed_pointer(phi.source)?,
    }
   }
   for phi in phis.iter().filter(|p|p.source!=p.dest){
    self.release_managed_slot(phi.dest)?;
    self.line(format!("store ptr {}, ptr %managed_r{}, align 8",reg(phi.source),phi.dest.0));
   }
   // Releasing a vector with owned children emits its own control flow.
   // Give the target's value Phis a stable, actual predecessor.
   self.line(format!("br label %vecedge{from}_{to}.done"));
   self.label(format!("vecedge{from}_{to}.done"));
   self.line(format!("br label %bb{to}"));
  }
  if f.recoverable{
   self.label("actor_failure");
   if self.native_profile{self.cleanup_managed()?;self.line("call void @cel_native_leave_v1()");}
   self.line(format!("ret {output} zeroinitializer"));
   if self.native_profile{self.label("native_entry_failure");self.line(format!("ret {output} zeroinitializer"));}
  }
  self.lines.push("}".into());
  // Allocate each scratch object once per invocation. Placing alloca at
  // the source operation would grow the stack on every loop iteration.
  let entry=self.lines.iter().position(|line|line=="bb0:")
   .ok_or_else(||CodegenError("native function has no entry block".into()))?+1;
  self.lines.splice(entry..entry,self.allocas.iter().cloned());
  if !self.tails.is_empty(){
   const MARKER:&str="__nested_tail_";
   for line in &mut self.lines{
    if !line.contains(MARKER){continue;}
    let mut rebuilt=String::with_capacity(line.len());
    let mut rest=line.as_str();
    while let Some(pos)=rest.find(MARKER){
     rebuilt.push_str(&rest[..pos]);
     let after=&rest[pos+MARKER.len()..];
     let Some(end)=after.find("__") else{
      return fail("unresolved native nested phi predecessor label");
     };
     let block:usize=after[..end].parse()
      .map_err(|_|CodegenError("unresolved native nested phi predecessor label".into()))?;
     let Some(tail)=self.tails.get(&block) else{
      return fail("unresolved native nested phi predecessor label");
     };
     rebuilt.push_str(tail);
     rest=&after[end+2..];
    }
    rebuilt.push_str(rest);
    *line=rebuilt;
   }
  }
  if self.lines.iter().any(|line|line.contains("__nested_tail_")){
   return fail("unresolved native nested phi predecessor label");
  }
  let content=self.lines.join("\n");
  if self.lines.len()+self.ownership_helper_lines>MAX_NATIVE_IR_LINES{return fail("managed LLVM expansion budget exceeded");}
  Ok(if self.literals.is_empty(){content}else{format!("{}\n{content}",self.literals.join("\n"))})
 }
}
/// Emit a native library module without the executable main() shim.
/// This entrypoint is for same-CodeImage callers such as typed Actor
/// bridges. The recursive array calling convention remains private.
pub fn emit_library_ir(program:&Program)->Result<String>{
 emit_library_ir_captured(program,&HashMap::new())
}
/// Emit the same private library IR as `emit_library_ir`, but from an
/// already-lowered MIR function list. This lets an in-process JIT compile the
/// exact plan the VM verified instead of re-parsing the source text.
pub fn emit_library_ir_from_functions(functions:&[Function])->Result<String>{
 emit_functions(functions)
}
/// Emit a private multi-output Actor module. Each captured state field
/// is a distinct SSA value in the return aggregate; the C bridge writes
/// the fields only to scratch buffers, never to committed Host state.
pub fn emit_library_ir_captured(
 program:&Program,captures:&HashMap<String,Vec<String>>
)->Result<String>{
 let functions=nested::lower_with_captures(program,captures)
  .map_err(|e|CodegenError(e.0))?;
 emit_functions(&functions)
}
/// Parse a boolean environment switch (`CEL_JIT_POLL`, etc.).
/// Unset, empty, `0`, `off`, `false`, `no` disable the flag; `1`, `on`, `true`, `yes` enable it.
/// Any other value fails closed so typos never silently toggle codegen.
pub fn parse_env_flag(name:&str,value:Option<&std::ffi::OsStr>)->Result<bool>{
 let Some(raw)=value else{return Ok(false);};
 let Some(text)=raw.to_str() else{return Err(CodegenError(format!("invalid non-UTF-8 {name} value")));};
 match text.trim().to_ascii_lowercase().as_str(){
  ""|"0"|"off"|"false"|"no"=>Ok(false),
  "1"|"on"|"true"|"yes"=>Ok(true),
  other=>Err(CodegenError(format!("invalid {name} value `{other}`; expected 0/1/off/on/false/true"))),
 }
}
fn emit_functions(functions:&[Function])->Result<String>{
 let poll=parse_env_flag("CEL_JIT_POLL",std::env::var_os("CEL_JIT_POLL").as_deref())?;
 emit_functions_profile(functions,false,poll)
}
/// `poll` is a parameter so the diagnostic profile can be checked without
/// mutating process-wide environment variables inside a test.
fn emit_functions_profile(functions:&[Function],native_profile:bool,poll:bool)->Result<String>{
 // Opt-in block-level polling for the in-process JIT. This is a COST PROBE,
 // not a budget check: `run_jit` calls the kernel directly and never opens a
 // `cel_native_begin_v2` meter scope, so `charge()` has no active meter and
 // always returns true. The extra calls only measure what an out-of-line tick
 // would cost (1.5-8x slower on tight loops). A production checkpoint needs
 // an inlined reduction counter that only calls out when its quantum is
 // exhausted (BEAM style); it can reuse the same insertion point.
 let poll=poll&&!native_profile;
 // The native Actor ABI has an implicit per-invocation fuel pointer.
 // Calls crossing this boundary without forwarding that pointer would
 // produce incorrect LLVM signatures and evade execution accounting.
 // Until fuel-aware private helper calls are implemented, reject them.
 let fallible=functions.iter().filter(|f|f.recoverable)
  .map(|f|f.name.as_str()).collect::<std::collections::HashSet<_>>();
 for f in functions{
  for op in f.blocks.iter().flat_map(|block|&block.operations){
   match op{
    Op::Call{name,..}|Op::CallUnit{name,..}
      if !native_profile&&(f.recoverable||fallible.contains(name.as_str()))&&f.const_table(name).is_none()=>
       return fail("native Actor calls require explicit fuel-aware helper ABI"),
    _=>{}
   }
  }
 }
 let mut all=nested::intrinsic_signatures();
 for f in functions{
  symbol(&f.name)?;
  for k in f.kinds.iter().chain(f.signature.parameters.iter())
   .chain(f.signature.result.iter()){
   size(k)?;
  }
  all.insert(f.name.clone(),f.signature.clone());
 }
 let mut out=vec![
  "; cel recursive tagged value AOT, private intra-image byte-array ABI".into(),
  "declare void @llvm.trap()".into(),
  "declare i32 @putchar(i32)".into(),
  "declare i32 @memcmp(ptr, ptr, i64)".into(),
  "declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1 immarg)".into(),
  "declare { i64, i1 } @llvm.sadd.with.overflow.i64(i64,i64)".into(),
  "declare { i64, i1 } @llvm.uadd.with.overflow.i64(i64,i64)".into(),
  "declare { i64, i1 } @llvm.ssub.with.overflow.i64(i64,i64)".into(),
  "declare { i64, i1 } @llvm.usub.with.overflow.i64(i64,i64)".into(),
  "declare { i64, i1 } @llvm.smul.with.overflow.i64(i64,i64)".into(),
  "declare { i64, i1 } @llvm.umul.with.overflow.i64(i64,i64)".into(),
 ];
 if functions.iter().any(|f|f.blocks.iter().flat_map(|b|&b.operations).any(|op|
  matches!(op,Op::CallUnit{name,..} if matches!(name.as_str(),"print_i64"|"print_u64"|"print_bool")))){
  out.push(crate::NUMERIC_PRINT_HELPERS.into());
 }
 for bits in [8,16,32,128]{
  if functions.iter().any(|f|f.kinds.iter().any(|kind|
   matches!(kind,ValueShape::Narrow(width) if width.bits()==bits)||bits==128&&matches!(kind,ValueShape::Wide(_)))){
   for op in ["sadd","uadd","ssub","usub","smul","umul"]{
    out.push(format!("declare {{ i{bits}, i1 }} @llvm.{op}.with.overflow.i{bits}(i{bits},i{bits})"));
   }
  }
 }
 if functions.iter().any(|f|f.blocks.iter().flat_map(|b|&b.operations).any(|op|
  matches!(op,Op::Binary{op:Binary::Divide|Binary::Remainder,left,..}
   if matches!(f.kinds[left.0],ValueShape::Wide(_))))){
  // Windows clang lowers i128 division to optional compiler-rt symbols.
  // Compute one quotient bit per step using the numerator's leading prefix.
  out.push(r#"define internal { i128, i128 } @cel_divrem_u128(i128 %numerator, i128 %denominator) {
entry:
  br label %loop
loop:
  %count = phi i32 [128, %entry], [%next_count, %loop]
  %remaining = phi i128 [%numerator, %entry], [%next_remaining, %loop]
  %quotient = phi i128 [0, %entry], [%next_quotient, %loop]
  %remainder = phi i128 [0, %entry], [%next_remainder, %loop]
  %bit = lshr i128 %remaining, 127
  %next_remaining = shl i128 %remaining, 1
  %shifted_remainder = shl i128 %remainder, 1
  %prefix = or i128 %shifted_remainder, %bit
  %fits = icmp uge i128 %prefix, %denominator
  %difference = sub i128 %prefix, %denominator
  %next_remainder = select i1 %fits, i128 %difference, i128 %prefix
  %quotient_bit = zext i1 %fits to i128
  %shifted_quotient = shl i128 %quotient, 1
  %next_quotient = or i128 %shifted_quotient, %quotient_bit
  %next_count = sub i32 %count, 1
  %done = icmp eq i32 %next_count, 0
  br i1 %done, label %exit, label %loop
exit:
  %pair = insertvalue { i128, i128 } poison, i128 %next_quotient, 0
  %result = insertvalue { i128, i128 } %pair, i128 %next_remainder, 1
  ret { i128, i128 } %result
}"#.into());
 }
 if native_profile{out.extend(["declare i1 @cel_native_tick_v1(i64)","declare i1 @cel_native_enter_v1()","declare void @cel_native_leave_v1()","declare ptr @cel_native_alloc_v1(i64)","declare void @cel_native_free_v1(ptr)","declare i1 @cel_native_output_v1(ptr, i64)","declare i1 @cel_native_number_v1(i32, i64)"].map(str::to_owned));}
 else if poll{out.push("declare i1 @cel_native_tick_v1(i64)".into());}
 if functions.iter().flat_map(|f|&f.blocks).flat_map(|b|&b.operations)
  .any(|op|matches!(op,Op::Call{name,..} if celc_mir::codecs::is_builtin(name))){
  out.push("declare i32 @cel_value_codec_v1(i32, i32, ptr, ptr)".into());
  out.push("declare i32 @cel_heap_codec_v1(ptr, i64, i32, ptr, ptr)".into());
  if !native_profile && !poll && functions.iter().filter(|f|!f.recoverable).flat_map(|f|&f.blocks).flat_map(|b|&b.operations)
   .any(|op|matches!(op,Op::Call{name,..} if heap_snapshots::is_snapshot_codec(name))){
   out.push("declare ptr @cel_heap_alloc_site_v1(ptr, ptr, i64)".into());
   out.push("declare zeroext i1 @cel_heap_snapshot_enabled_v1()".into());
  }
 }
 // Copy-only modules never call the heap helpers. Keep their output
 // small and their recoverable Actor ABI free of unrelated fatal traps.
 let uses_owned=functions.iter().flat_map(|f|&f.blocks).flat_map(|b|&b.operations)
  .any(|op|matches!(op,Op::Call{name,..}|Op::CallUnit{name,..} if celc_mir::heap_codec::is_owned(name)));
 if uses_owned||functions.iter().any(|f|f.kinds.iter().any(ValueShape::contains_heap)){
  let heap=if native_profile{heap_runtime().replace("call ptr @malloc(i64 %total)","call ptr @cel_native_alloc_v1(i64 %total)").replace("call void @free(ptr %memory)","call void @cel_native_free_v1(ptr %memory)").replacen("bad:\n  call void @llvm.trap()\n  unreachable\n}","bad:\n  ret ptr null\n}",1)}else{heap_runtime()};out.push(heap);
 }
 if uses_owned{
  // One bump arena per compiled image. `Owned<T>` nodes are never freed
  // individually in Stage 0, so a whole chain costs one system allocation.
  // This is single-threaded by design; COW ownership will add a real GC.
  out.push(r#"
@.cel.owned.cursor = internal global ptr null
@.cel.owned.end = internal global ptr null
define internal ptr @.cel.owned.alloc(i64 %size) {
entry:
  %bad_size = icmp slt i64 %size, 0
  br i1 %bad_size, label %oom, label %align
align:
  %padded = add i64 %size, 7
  %aligned = and i64 %padded, -8
  %overflow = icmp slt i64 %aligned, %size
  br i1 %overflow, label %oom, label %check
check:
  %cursor = load ptr, ptr @.cel.owned.cursor, align 8
  %end = load ptr, ptr @.cel.owned.end, align 8
  %has_slab = icmp ne ptr %cursor, null
  br i1 %has_slab, label %try_bump, label %grow
try_bump:
  %c_int = ptrtoint ptr %cursor to i64
  %e_int = ptrtoint ptr %end to i64
  %avail = sub i64 %e_int, %c_int
  %fits = icmp ule i64 %aligned, %avail
  br i1 %fits, label %bump, label %grow
bump:
  %next = getelementptr i8, ptr %cursor, i64 %aligned
  store ptr %next, ptr @.cel.owned.cursor, align 8
  ret ptr %cursor
grow:
  %big = icmp ugt i64 %aligned, 1048576
  %chunk = select i1 %big, i64 %aligned, i64 1048576
  %block = call ptr @malloc(i64 %chunk)
  %is_null = icmp eq ptr %block, null
  br i1 %is_null, label %oom, label %init
init:
  %bounded = getelementptr i8, ptr %block, i64 %chunk
  store ptr %bounded, ptr @.cel.owned.end, align 8
  %used = getelementptr i8, ptr %block, i64 %aligned
  store ptr %used, ptr @.cel.owned.cursor, align 8
  ret ptr %block
oom:
  call void @llvm.trap()
  unreachable
}
"#.into());
 }
 if !native_profile&&functions.iter().any(|f|f.kinds.iter().any(contains_map)){
  let max_heap=celc_mir::sum_layout::max_heap_bytes().min((i64::MAX as usize)-24);
  let max_map_items=celc_mir::sum_layout::max_container_items().min(1<<29);
  out.push(include_str!("map_runtime.ll")
   .replace("__SMALL_MAP_LIMIT__",&celc_mir::ordered_map::SMALL_MAP_LIMIT.to_string())
   .replace("__MAX_HEAP_BYTES__",&max_heap.to_string())
   .replace("__MAX_MAP_ITEMS__",&max_map_items.to_string()));
 }
 if functions.iter().flat_map(|f|&f.blocks).flat_map(|block|&block.operations).any(|op|
  matches!(op,Op::TextQuery{query:nested::TextQuery::Find|nested::TextQuery::Contains,..})){
  out.push(include_str!("text_search.ll").into());
 }
 let mut emitted_tables=HashSet::new();
 for f in functions{
  for (name,table) in &f.const_tables{
   if emitted_tables.insert(name.as_str()){out.push(const_tables::emit(name,table)?);}
  }
 }
 for f in functions{
  let mut writer=Writer::new();writer.native_profile=native_profile;writer.poll=poll;out.push(writer.function(f,&all)?);
 }
 Ok(out.join("\n")+"\n")
}
pub fn emit_ir(program:&Program)->Result<String>{
 celc_parser::native_entry::validate_main_return(program).map_err(|error|CodegenError(error.message.into()))?;
 let functions=nested::lower(program).map_err(|e|CodegenError(e.0))?;
 // Reuse the same verified MIR for the library and executable wrapper.
 let mut output=emit_functions(&functions)?;
 let main=functions.iter().find(|f|f.name=="main").ok_or_else(||
  CodegenError("nested program has no main".into())
 )?;
 if !main.parameters.is_empty(){
  return fail("nested main must not accept parameters");
 }
 let mut out=vec!["define i32 @main() {".into()];
 out.push("entry:".into());
 match &main.signature.result{
  None=>{
   out.push("  call void @cel_main()".into());
   out.push("  ret i32 0".into());
  }
  Some(ValueShape::Bool)=>{
   out.push("  %exit = call i1 @cel_main()".into());
   out.push("  %status = zext i1 %exit to i32".into());
   out.push("  ret i32 %status".into());
  }
  Some(ValueShape::I64|ValueShape::U64)=>{
   out.push("  %exit = call i64 @cel_main()".into());
   out.push("  %status = trunc i64 %exit to i32".into());
   out.push("  ret i32 %status".into());
  }
  Some(ValueShape::Narrow(kind))=>{
   let bits=kind.bits();
   out.push(format!("  %exit = call i{bits} @cel_main()"));
   if bits==32{out.push("  ret i32 %exit".into());}
   else{
    let extend=if kind.signed(){"sext"}else{"zext"};
    out.push(format!("  %status = {extend} i{bits} %exit to i32"));
    out.push("  ret i32 %status".into());
   }
  }
  Some(shape @ (ValueShape::Option(_)|ValueShape::Result(_,_)))=>{
   let result=ty(shape)?;
   out.push(format!("  %exit = call {result} @cel_main()"));
   out.push(format!("  %exittag = extractvalue {result} %exit, 0"));
   out.push("  %valid = icmp ule i8 %exittag, 1".into());
   out.push("  br i1 %valid, label %exit_ok, label %exit_bad".into());
   out.push("exit_bad:".into());
   out.push("  call void @llvm.trap()".into());
   out.push("  unreachable".into());
   out.push("exit_ok:".into());
   let ok=if matches!(shape,ValueShape::Option(_)){1}else{0};
   out.push(format!("  %success = icmp eq i8 %exittag, {ok}"));
   out.push("  %status = select i1 %success, i32 0, i32 1".into());
   if shape.contains_heap(){
    // cel_main returns one owned aggregate reference to this C shim.
    // Consume it even though the shim only uses its success tag.
    let mut dropper=Writer::new();dropper.current_label="exit_ok".into();
    dropper.manage_value(shape,"%exit",false)?;
    out.extend(dropper.lines);
    out.splice(2..2,dropper.allocas);
   }
   out.push("  ret i32 %status".into());
  }
  Some(ValueShape::Wide(_))=>{
   out.push("  %exit = call i128 @cel_main()".into());
   out.push("  %status = trunc i128 %exit to i32".into());
   out.push("  ret i32 %status".into());
  }
  Some(_)=>return fail("validated native main return type has no process status lowering"),
 }
 out.push("}".into());
 output.push_str(&out.join("\n"));
 output.push('\n');
 Ok(output)
}

/// Compile ordinary Owned MIR segments to recoverable native entries. The host
/// supplies validated native buffers and a bounded metering context; every
/// entry consumes/produces logical values before it can suspend again.
pub fn emit_owned_segments(functions:&[Function],entries:&[String])->Result<String>{
 let mut converted=functions.to_vec();
 let names=functions.iter().map(|f|f.name.as_str()).collect::<std::collections::HashSet<_>>();
 if names.len()!=functions.len(){return fail("duplicate native segment/helper name");}
 for function in &mut converted{
  if function.recoverable||!function.captures.is_empty(){return fail("native segment input must be ordinary MIR");}
  for operation in function.blocks.iter().flat_map(|b|&b.operations){if let Op::Call{name,..}|Op::CallUnit{name,..}=operation{
   if !names.contains(name.as_str())&&!celc_mir::codecs::is_builtin(name)&&!matches!(name.as_str(),"print"|"print_i64"|"print_u64"|"print_bool"){return fail(format!("native segment unsupported external call: {name}"));}
  }}
  function.recoverable=true;
  for block in &mut function.blocks{block.exit=block.exit.take().map(|exit|match exit{Exit::Return(value)=>Exit::ReturnCaptured{reply:Some(value),values:vec![]},Exit::ReturnUnit=>Exit::ReturnCaptured{reply:None,values:vec![]},other=>other});}
 }
 let mut output=emit_functions_profile(&converted,true,false)?;
 for(index,name)in entries.iter().enumerate(){
  let function=converted.iter().find(|f|&f.name==name).ok_or_else(||CodegenError("missing native segment entry".into()))?;
  let mut lines=vec![format!("define {}i32 @cel_native_segment_{index}(ptr %inputs, ptr %output, ptr %fuel) {{",if cfg!(windows){"dllexport "}else{""}.to_owned()),"entry:".into()];
  let mut args=Vec::new();
  for(i,shape)in function.signature.parameters.iter().enumerate(){let t=ty(shape)?;
   lines.extend([format!("  %slot{i} = getelementptr ptr, ptr %inputs, i64 {i}"),format!("  %input{i} = load ptr, ptr %slot{i}, align 8")]);
   if matches!(shape,ValueShape::Bool){
    lines.extend([
     format!("  %raw{i} = load i8, ptr %input{i}, align 1"),
     format!("  %valid_bool{i} = icmp ule i8 %raw{i}, 1"),
     format!("  br i1 %valid_bool{i}, label %bool_ok{i}, label %failure"),
     format!("bool_ok{i}:"),
     format!("  %value{i} = trunc i8 %raw{i} to i1"),
    ]);
   }else{
    lines.push(format!("  %value{i} = load {t}, ptr %input{i}, align 1"));
   }
   args.push(format!("{t} %value{i}"));
  }
  args.push("ptr %fuel".into());let result=return_ty(function)?;
  lines.push(format!("  %result = call {result} @{}({})",symbol(name)?,args.join(", ")));
  lines.extend([format!("  %ok = extractvalue {result} %result, 0"),"  br i1 %ok, label %success, label %failure".into(),"success:".into()]);
  if let Some(shape)=&function.signature.result{let t=ty(shape)?;
   lines.push(format!("  %reply = extractvalue {result} %result, 1"));
   if matches!(shape,ValueShape::Bool){
    lines.extend([
     "  %reply_b = zext i1 %reply to i8".into(),
     "  store i8 %reply_b, ptr %output, align 1".into(),
    ]);
   }else{
    lines.push(format!("  store {t} %reply, ptr %output, align 1"));
   }
  }
  lines.extend(["  ret i32 0".into(),"failure:".into(),"  ret i32 1".into(),"}".into()]);output.push_str(&lines.join("\n"));output.push('\n');
 }
 Ok(output)
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn heap_helpers_are_emitted_only_for_modules_with_heap_values(){
  let copy=parse("fn forward(value:Option<i64>)->Option<i64>{return value;}").unwrap();
  let copy_ir=emit_library_ir(&copy).unwrap();
  assert!(!copy_ir.contains("@.cel.heap."),"{copy_ir}");
  let owned=parse("fn forward(value:String)->String{return value;}").unwrap();
  let owned_ir=emit_library_ir(&owned).unwrap();
  assert!(owned_ir.contains("define internal ptr @.cel.heap.alloc"),"{owned_ir}");
  assert!(owned_ir.contains("define ptr @cel_forward(ptr %r0)"),"{owned_ir}");
 }
 #[test]
 fn heap_snapshots_are_local_to_plain_aot_and_fresh_bytes_use_normal_release(){
  let ast=parse(r#"
   fn read(n:u64)->Result<u64,String>{p:Heap<u64>=heap_new(n)?;return heap_unbox(p);}
   fn bytes(n:u64)->u64{b:Binary=<<>>;binary_push(b,n);return len(b);}
  "#).unwrap();
  let functions=nested::lower(&ast).unwrap();
  let plain=emit_functions_profile(&functions,false,false).unwrap();
  assert!(plain.contains("call ptr @cel_heap_alloc_site_v1("));
  assert!(plain.contains("call zeroext i1 @cel_heap_snapshot_enabled_v1()"));
  let bytes=plain.split("define i64 @cel_bytes(").nth(1).unwrap().split("\n}").next().unwrap();
  assert!(bytes.contains("call void @.cel.heap.release("));
  assert!(!bytes.contains("call void @.cel.binary.release("));
  let polled=emit_functions_profile(&functions,false,true).unwrap();
  assert!(!polled.contains("call ptr @cel_heap_alloc_site_v1("));
  assert!(polled.contains("call i32 @cel_heap_codec_v1("));
 }
 #[test]
 fn recursive_base_only_skips_an_effect_free_identity_return(){
  for (stop,expected) in [("return n;",true),("return 1;",false),("print_u64(n); return n;",false)]{
   let src=format!("fn count(n:u64)->u64{{if n<3 -> begin {stop} end end return count(n-1)+1;}}");
   let ir=emit_library_ir(&parse(&src).unwrap()).unwrap();
   assert_eq!(ir.contains("basejoin"),expected);
  }
 }
 #[test]
 fn counted_build_hints_require_a_private_vec_and_a_unit_step(){
  let loop_body="v:Vec<u64>=vec_new();i:u64=0;while i<n{vec_push(v,i);i+=1;}";
  for (tail,body,expected) in [
   ("return len(v);",loop_body.to_owned(),true),
   ("return vec_capacity(v);",loop_body.to_owned(),false),
   ("return len(v);",loop_body.replace("i+=1","i+=2"),false),
   ("return len(v);",loop_body.replace("vec_push(v,i);","if i%2==0 -> begin vec_push(v,i); end end "),false),
  ]{
   let source=format!("fn build(n:u64)->u64{{{body}{tail}}}");
   let ir=emit_library_ir(&parse(&source).unwrap()).unwrap();
   assert_eq!(ir.split("define i64 @cel_build(").nth(1).unwrap().contains("vecfallback"),expected);
  }
 }
 #[test]
 fn append_reuses_only_at_the_source_last_use(){
  let program=parse(r#"
   fn last(input: Vec<u64>) -> Vec<u64> {
    vec_push(input, 7);
    return input;
   }
   fn still_live(input: Vec<u64>) -> u64 {
    changed = input;
    vec_push(changed, 7);
    return len(input) + len(changed);
   }
  "#).unwrap();
  let ir=emit_library_ir(&program).unwrap();
  let (_,functions)=ir.split_once("define ptr @cel_last(").unwrap();
  let (last,still_live)=functions.split_once("define i64 @cel_still_live(").unwrap();
  assert!(last.contains("vecpushreuse"),"{last}");
  assert!(!still_live.contains("vecpushreuse"),"{still_live}");
 }
 #[test]
 fn sequences_and_strings_return_inline_snapshots_with_checked_dynamic_access(){
  let program=parse(r#"
   fn returned()->[u64]{values:[u64;3]=[7,8,9];return values[1..];}
   fn text(value:String)->String{return str_concat(value,"\0中");}
   fn main(){
    values:[u64]=returned();index:i64=0;
    while index<2{print_u64(values[index]);index+=1;}
    message:String=text("你");
    print(message);
    print_bool(str_eq(str_slice(message,0,3),"你"));
    print_bool(message!="");
   }
  "#).unwrap();
  let ir=super::super::emit_ir(&program).unwrap();
  assert!(ir.contains("define ptr @cel_returned()"),"{ir}");
  assert!(ir.contains("define ptr @cel_text(ptr %r0)"),"{ir}");
  for opcode in ["icmp sge i64","icmp ult i64","getelementptr i8",
   "call void @llvm.memcpy.p0.p0.i64","call i32 @putchar","call i32 @memcmp",
   "textboundary"," = and i8 "]{
   assert!(ir.contains(opcode),"missing {opcode}: {ir}");
  }
  for function in ir.split("define ").skip(1){
   if let Some(branch)=function.find("  br "){
    assert!(function.match_indices(" = alloca ").all(|(at,_)|at<branch),
     "scratch arrays must be allocated before loop/control-flow entry: {function}");
   }
  }
 }
 #[test]
 fn empty_arrays_and_zero_sized_record_fields_define_real_native_ssa_values(){
  let program=parse(r#"
   struct Empty{array:[u64;0]}
   enum EmptyChoice{Nothing,Value([u64;0])}
   fn empty()->[u64;0]{value:[u64;0]=[];return value;}
   fn record()->Empty{value:Empty=Empty{array:empty()};value.array=empty();return value;}
   fn main()->u64{
    value:Empty=record();choice:EmptyChoice=EmptyChoice::Value(value.array);
    case choice of EmptyChoice::Nothing -> begin return 0; end; EmptyChoice::Value(array) -> begin return len(array); end end
   }
  "#).unwrap();
  let ir=super::super::emit_ir(&program).unwrap();
  assert!(ir.contains("define [0 x i8] @cel_empty()"),"{ir}");
  assert!(ir.contains(" = load [0 x i8]"),"{ir}");
 }
 #[test]
 fn text_bytes_preserve_embedded_nul_and_main_rejects_sequence_returns(){
  let ir=super::super::emit_ir(&parse(r#"fn main(){print("a\0b");print("");}"#).unwrap()).unwrap();
  assert!(ir.contains("@.cel.heap.alloc(i64 3, i64 3,"),"String length includes embedded NUL: {ir}");
  assert!(ir.contains("[4 x i8] c\"a\\00b\\00\""),"{ir}");
  assert!(ir.contains("call i32 @putchar"),"{ir}");
  for source in [
   "fn main()->[i64;1]{return [1];}",
   "fn main()->[i64]{value:[i64;1]=[1];return value[..];}",
   "fn main()->String{return \"abc\";}",
  ]{assert!(super::super::emit_ir(&parse(source).unwrap()).unwrap_err().0.contains("main cannot return"));}
 }
 #[test]
 fn named_structs_and_three_variant_enum_emit_canonical_byte_abi(){
  let program=parse(r#"
   struct Point{x:u64,active:bool}
   struct Boxed{point:Point,label:u64}
   enum Choice{Empty,Point(Boxed),Count(u64)}
   fn build(value:u64)->Choice{
    item:Boxed=Boxed{label:9,point:Point{active:true,x:value}};
    item.point.x+=2;
    return Choice::Point(item);
   }
   fn empty()->Choice{return Choice::Empty;}
   fn number()->Choice{return Choice::Count(5);}
   fn inspect(value:Choice)->u64{
    case value of
     Choice::Empty -> begin return 0; end;
     Choice::Point(item) -> begin return item.point.x; end;
     Choice::Count(n) -> begin return n; end
    end
   }
   fn main()->u64{return inspect(build(7));}
  "#).unwrap();
  let ir=super::super::emit_ir(&program).unwrap();
  assert!(ir.contains("define [32 x i8] @cel_build(i64 %r0)"),"{ir}");
  assert!(ir.contains("define i64 @cel_inspect([32 x i8] %r0)"),"{ir}");
  assert!(ir.lines().any(|line|line.contains("icmp ule i8")&&line.ends_with(", 2")),"{ir}");
  assert!(ir.contains("insertvalue [32 x i8] zeroinitializer, i8 0, 0"),"{ir}");
  assert!(ir.contains("extractvalue [24 x i8]"),"{ir}");
  assert!(ir.contains("llvm.uadd.with.overflow.i64"),"{ir}");
 }
 #[test]
 fn user_defined_aggregates_keep_native_size_and_main_return_limits(){
  for source in [
   "struct Point{x:u64} fn main()->Point{return Point{x:1};}",
   "enum Choice{Empty,Value(u64)} fn main()->Choice{return Choice::Empty;}",
  ]{
   assert!(super::super::emit_ir(&parse(source).unwrap()).unwrap_err().0
    .contains("main cannot return"));
  }
  let fields=(0..33).map(|n|format!("x{n}:u64")).collect::<Vec<_>>().join(",");
  let source=format!("struct Large{{{fields}}} fn use_large(value:Large)->u64{{return value.x0;}} fn main()->u64{{return 0;}}");
  let ir=super::super::emit_ir(&parse(&source).unwrap()).unwrap();
  assert!(ir.contains("[264 x i8]"),"{ir}");
 }
 #[test]
 fn enum_match_joins_use_real_llvm_tails_and_numeric_output_uses_printf(){
  let program=parse(r#"
   struct Point{x:i64,flag:bool}
   enum Choice{Empty,Value(i64)}
   fn show(choice:Choice){
    point:Point=Point{x:0,flag:false};
    case choice of
     Choice::Empty -> begin point.x=-3; end;
     Choice::Value(number) -> begin point.x=number;point.flag=true; end
    end
    print_i64(point.x);
    print_bool(point.flag);
    print_u64(18446744073709551615);
   }
   fn main(){show(Choice::Value(9));}
  "#).unwrap();
  let ir=super::super::emit_ir(&program).unwrap();
  assert!(ir.contains("phi [16 x i8]"),"{ir}");
  assert!(!ir.contains("__nested_tail_"),"{ir}");
  for name in ["i64","u64","bool"]{
   assert!(ir.contains(&format!("@.cel.print.{name}(")),"{ir}");
  }
  assert!(!ir.contains("@printf"),"{ir}");
  assert!(!ir.contains("@cel_print_"),"{ir}");
 }
 #[test]
 fn nested_sum_native_ir_exposes_typed_calls_tag_checks_and_payload_extraction(){
  let source=r#"
   fn inspect(value:Option<Result<u64,bool>>)->u64{
    case value of
     Some(inner) -> begin
      case inner of
       Ok(number) -> begin return number; end;
       Err(reason) -> begin return 0; end
      end
     end;
     None -> begin return 0; end
    end
   }
   fn main()->Option<Result<u64,bool>>{
    value:Option<Result<u64,bool>>=Some(Ok(18446744073709551615));
    n:u64=inspect(value);
    return Some(Ok(n));
   }
  "#;
  let ir=emit_ir(&parse(source).unwrap()).unwrap();
  assert!(ir.contains("define i64 @cel_inspect([24 x i8] %r0)"),"{ir}");
  assert!(ir.contains("define [24 x i8] @cel_main()"),"{ir}");
  assert!(ir.contains("call i64 @cel_inspect([24 x i8]"),"{ir}");
  assert!(ir.contains("extractvalue [24 x i8]"),"{ir}");
  assert!(ir.contains("extractvalue [16 x i8]"),"{ir}");
  assert!(ir.contains("icmp ule i8"),"{ir}");
  assert!(ir.contains("call void @llvm.trap()"),"{ir}");
  assert!(ir.contains("insertvalue [24 x i8]"),"{ir}");
  assert!(ir.contains("insertvalue [16 x i8]"),"{ir}");
  assert!(ir.contains("18446744073709551615"),"{ir}");
 }
 #[test]
 fn recursive_native_phi_preserves_nested_sum_type_and_predecessor_labels(){
  let source=r#"
   fn build_result(flag:bool)->Option<Result<u64,bool>>{
    result:Option<Result<u64,bool>>=None();
    if flag -> begin result=Some(Ok(7)); end;
     _ -> begin result=Some(Err(true)); end end
    return result;
   }
   fn main()->Option<Result<u64,bool>>{return build_result(true);}
  "#;
  let ir=emit_ir(&parse(source).unwrap()).unwrap();
  assert!(ir.contains("phi [24 x i8]"),"{ir}");
  assert!(ir.contains("call [24 x i8] @cel_build_result(i1"),"{ir}");
  assert!(!ir.contains("__nested_tail_"),"{ir}");
  assert!(ir.contains("ret [24 x i8]"),"{ir}");
 }
 #[test]
 fn nested_sum_return_and_unit_main_share_private_native_module(){
  let source=r#"
   fn value()->Result<Option<u64>,bool>{return Ok(Some(7));}
   fn touch(n:Result<Option<u64>,bool>){return;}
   fn main(){touch(value());}
  "#;
  let ir=emit_ir(&parse(source).unwrap()).unwrap();
  assert!(ir.contains("define [24 x i8] @cel_value()"),"{ir}");
  assert!(ir.contains("define void @cel_touch([24 x i8]"),"{ir}");
  assert!(ir.contains("call void @cel_touch([24 x i8]"),"{ir}");
  assert!(ir.contains("define i32 @main()"),"{ir}");
  assert!(ir.contains("call void @cel_main()"),"{ir}");
 }
 /// `CEL_JIT_POLL` is a cost probe on the in-process JIT: `run_jit` never
 /// opens a meter scope, so `cel_native_tick_v1` cannot fail. Emitting an
 /// unrecoverable `llvm.trap()` for that impossible failure is worse than
 /// useless - it would crash the process the first time a meter scope is
 /// attached (and `charge()` records `m.error` for the host to recover).
 #[test]
 fn poll_ticks_do_not_add_unrecoverable_traps(){
  let ast=parse("fn loop_sum(n:u64,seed:u64)->u64{ i:u64=0; total:u64=seed; while i<n{total+=i;i+=1;} return total; }").unwrap();
  let functions=nested::lower(&ast).unwrap();
  let plain=emit_functions_profile(&functions,false,false).unwrap();
  let polled=emit_functions_profile(&functions,false,true).unwrap();
  let traps=|ir:&str|ir.matches("call void @llvm.trap()").count();
  assert!(polled.contains("declare i1 @cel_native_tick_v1(i64)"),"poll ticks were not emitted");
  assert_eq!(traps(&plain),traps(&polled),
   "a cost probe added {} unrecoverable traps",traps(&polled)-traps(&plain));
 }
 #[test]
 fn private_actor_native_abi_returns_reply_and_state_atomically(){
  let program=parse(
   "fn save(value:Option<Result<u64,bool>>,enabled:bool,     next:Option<Result<u64,bool>>)->Option<Result<u64,bool>>{     value=next; if enabled -> begin return value; end;      _ -> begin return Some(Err(true)); end end }"
  ).unwrap();
  let capture=HashMap::from([(
   "save".to_owned(),vec!["value".to_owned(),"enabled".to_owned()]
  )]);
  let ir=emit_library_ir_captured(&program,&capture).unwrap();
  assert!(ir.contains(
   "define { i1, [24 x i8], [24 x i8], i1 } @cel_save("
  ),"{ir}");
  assert!(ir.contains(
   "insertvalue { i1, [24 x i8], [24 x i8], i1 } zeroinitializer, i1 true, 0"
  ),"{ir}");
  assert!(ir.contains("ret { i1, [24 x i8], [24 x i8], i1 }"),"{ir}");
  assert!(ir.contains("ptr %fuel"),"{ir}");
  assert!(ir.contains("actor_failure:"),"{ir}");
  assert!(ir.contains("ret { i1, [24 x i8], [24 x i8], i1 } zeroinitializer"),"{ir}");
  assert!(!ir.contains("call void @llvm.trap()"),"{ir}");
  assert!(!ir.contains("define i32 @main()"),"{ir}");
  let plain=emit_library_ir(&program).unwrap();
  assert!(plain.contains("define [24 x i8] @cel_save("),"{plain}");
 }
 #[test]
 fn recoverable_native_math_failure_returns_status_instead_of_trapping(){
  let ast=parse(
   "fn calculate(n:u64,scale:u64)->Option<Result<u64,bool>>{ \
    value:u64=n*scale; result:u64=value/scale; \
    return Some(Ok(result)); }"
  ).unwrap();
  let captured=HashMap::from([(
   "calculate".to_owned(),vec!["n".to_owned()]
  )]);
  let ir=emit_library_ir_captured(&ast,&captured).unwrap();
  assert!(ir.contains("@llvm.umul.with.overflow.i64"),"{ir}");
  assert!(ir.contains("udiv i64"),"{ir}");
  assert!(ir.contains("icmp ne i64"),"{ir}");
  assert!(ir.contains("label %actor_failure"),"{ir}");
  assert!(!ir.contains("call void @llvm.trap()"),"{ir}");
  assert!(ir.contains("ret { i1, [24 x i8], i64 } zeroinitializer"),"{ir}");
 }
 #[test]
 fn actor_budget_check_follows_phi_and_runs_at_every_cfg_block_entry(){
  let ast=parse(
   "fn loop(n:u64)->Option<u64>{step:u64=0; \
    while step<n{step+=1;if step==5 -> begin break; end end }return Some(step);}"
  ).unwrap();
  let captured=HashMap::from([(
   "loop".to_owned(),vec!["n".to_owned()]
  )]);
  let ir=emit_library_ir_captured(&ast,&captured).unwrap();
  assert!(ir.contains("ptr %fuel"),"{ir}");
  assert!(ir.contains("load i64, ptr %fuel, align 8"),"{ir}");
  assert!(ir.contains("store i64"),"{ir}");
  assert!(ir.contains("ptr %fuel, align 8"),"{ir}");
  assert!(ir.contains("phi i64"),"{ir}");
  let lines=ir.lines().collect::<Vec<_>>();
  let mut blocks=0;
  for (index,line) in lines.iter().enumerate(){
   if !line.starts_with("bb")||!line.ends_with(':'){continue;}
   blocks+=1;
   let entry=&lines[index+1..];
   let phis=entry.iter().take_while(|line|line.contains(" = phi ")).count();
   assert!(entry[phis].contains(" = load i64, ptr %fuel, align 8"),
    "every block must tick immediately after its Phi nodes: {line}\n{ir}");
  }
  assert!(blocks>=4,"expected loop and break CFG blocks: {ir}");
  assert!(!ir.contains("call void @llvm.trap()"),"{ir}");
 }
 #[test]
 fn native_actor_rejects_unaccounted_calls_across_fuel_abi(){
  let ast=parse(
   "fn helper(v:u64)->u64{return v;} \
    fn main(v:u64)->u64{return helper(v);}"
  ).unwrap();
  let only_main=HashMap::from([("main".into(),vec!["v".into()])]);
  assert!(emit_library_ir_captured(&ast,&only_main).is_err());
  let only_helper=HashMap::from([("helper".into(),vec!["v".into()])]);
  assert!(emit_library_ir_captured(&ast,&only_helper).is_err());
  assert!(emit_library_ir(&ast).is_ok());
 }
 #[test]
 fn actor_profile_without_state_fields_still_returns_recoverable_status(){
  let ast=parse("fn echo(v:bool)->bool{return v;}").unwrap();
  let captured=HashMap::from([("echo".into(),vec![])]);
  let ir=emit_library_ir_captured(&ast,&captured).unwrap();
  assert!(ir.contains("define { i1, i1 } @cel_echo(i1 %r0, ptr %fuel)"),"{ir}");
  assert!(ir.contains("ret { i1, i1 } zeroinitializer"),"{ir}");
 }
 #[test]
 fn recursive_library_profile_emits_callable_functions_without_main_shim(){
  let ir=emit_library_ir(&parse(
   "fn echo(value:Option<Result<u64,bool>>)->Option<Result<u64,bool>>{return value;}"
  ).unwrap()).unwrap();
  assert!(ir.contains("define [24 x i8] @cel_echo([24 x i8] %r0)"));
  assert!(!ir.contains("define i32 @main()"));
  assert!(ir.contains("declare void @llvm.trap()"));
 }
 #[test]
 fn native_numeric_profile_emits_signed_unsigned_overflow_and_division_guards(){
  let src=r#"
   fn signed(a:i64,b:i64)->Option<Result<i64,bool>>{
    n:i64=a+b*2;
    if n>=0 -> begin return Some(Ok(n/b)); end;
     _ -> begin return Some(Err(true)); end end
   }
   fn unsigned(a:u64,b:u64)->Option<Result<u64,bool>>{
    n:u64=a*b;
    if n<b -> begin return Some(Err(false)); end;
     _ -> begin return Some(Ok(n%b)); end end
   }
   fn main()->Option<Result<u64,bool>>{return unsigned(9,2);}
  "#;
  let ir=emit_ir(&parse(src).unwrap()).unwrap();
  assert!(ir.contains("@llvm.sadd.with.overflow.i64"),"{ir}");
  assert!(ir.contains("@llvm.smul.with.overflow.i64"),"{ir}");
  assert!(ir.contains("@llvm.umul.with.overflow.i64"),"{ir}");
  assert!(ir.contains("sdiv i64"),"{ir}");
  assert!(ir.contains("urem i64"),"{ir}");
  assert!(ir.contains("icmp ne i64"),"{ir}");
  assert!(ir.contains("icmp sge i64"),"{ir}");
  assert!(ir.contains("icmp ult i64"),"{ir}");
  assert!(ir.contains("icmp eq i64"),"{ir}");
  assert!(ir.contains("call void @llvm.trap()"),"{ir}");
 }
 #[test]
 fn native_nested_while_produces_header_and_exit_phi_and_dynamic_byte_payload(){
  let src=r#"
   fn accumulate(limit:u64)->Option<Result<u64,bool>>{
    n:u64=0;
    result:Option<Result<u64,bool>>=None();
    while n<limit{
     n+=1;
     if n==3 -> begin continue; end end
     result=Some(Ok(n));
     if n==6 -> begin break; end end
    }
    return result;
   }
   fn main()->Option<Result<u64,bool>>{return accumulate(8);}
  "#;
  let ir=emit_ir(&parse(src).unwrap()).unwrap();
  assert!(ir.contains("phi i64"),"{ir}");
  assert!(ir.contains("phi [24 x i8]"),"{ir}");
  assert!(ir.contains("icmp ult i64"),"{ir}");
  assert!(ir.contains("@llvm.uadd.with.overflow.i64"),"{ir}");
  assert!(ir.contains("insertvalue [24 x i8]"),"{ir}");
  assert!(ir.contains("br label %bb"),"{ir}");
  assert!(!ir.contains("__nested_tail_"),"{ir}");
 }
 #[test]
 fn boolean_short_circuit_uses_branch_and_phi_instead_of_eager_and(){
  let src=r#"
   fn both(a:bool,b:bool)->Option<Result<u64,bool>>{
    if a andalso b -> begin return Some(Ok(7)); end;
     _ -> begin return Some(Err(false)); end end
   }
   fn main()->Option<Result<u64,bool>>{return both(true,false);}
  "#;
  let ir=emit_ir(&parse(src).unwrap()).unwrap();
  assert!(ir.contains("phi i1"),"{ir}");
  assert!(ir.contains("br i1"),"{ir}");
  assert!(!ir.contains("and i1 %r0, %r1"),"{ir}");
 }
 #[test]
 fn native_phi_uses_actual_predecessor_tail_after_tag_safety_split(){
  use celc_mir::nested::{BasicBlock,Block,Reg};
  let sum=ValueShape::Option(Box::new(ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  )));
  let signature=Signature{
   parameters:vec![sum.clone(),ValueShape::Bool],
   result:Some(ValueShape::U64),
  };
  let f=Function{
   name:"phi_tail".into(),signature:signature.clone(),file:None,locations:vec![],const_tables:Vec::new(),
   captures:Vec::new(),recoverable:false,
   parameters:vec![Reg(0),Reg(1)],
   kinds:vec![sum,ValueShape::Bool,ValueShape::Bool,
     ValueShape::U64,ValueShape::U64,ValueShape::U64,ValueShape::Bool],
   blocks:vec![
    BasicBlock{operations:vec![Op::Test{
     dest:Reg(2),source:Reg(0),variant:SumVariant::Some,
    }],exit:Some(Exit::Branch{condition:Reg(1),yes:Block(1),no:Block(2)})},
    BasicBlock{operations:vec![
     Op::Test{dest:Reg(6),source:Reg(0),variant:SumVariant::Some},
     Op::Const{dest:Reg(3),value:Value::U64(11)},
    ],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{operations:vec![
     Op::Const{dest:Reg(4),value:Value::U64(22)},
    ],exit:Some(Exit::Jump(Block(3)))},
    BasicBlock{operations:vec![
     Op::Phi{dest:Reg(5),sources:vec![
      (Block(1),Reg(3)),(Block(2),Reg(4))
     ]},
    ],exit:Some(Exit::Return(Reg(5)))},
   ]
  };
  let mut all=HashMap::new();
  all.insert("phi_tail".into(),signature);
  nested::verify(&f,&all).unwrap();
  let ir=Writer::new().function(&f,&all).unwrap();
  assert!(ir.contains("phi i64 [ %r3, %nestedok"),"{ir}");
  assert!(ir.contains("[ %r4, %bb2 ]"),"{ir}");
  assert!(!ir.contains("__nested_tail_"),"{ir}");
 }
 #[test]
 fn same_size_but_different_sum_shapes_cannot_cross_typed_calls(){
  let source=
   "fn accept(x:Option<u64>)->Option<u64>{return x;} \
    fn main()->Option<Result<u64,bool>>{ \
     mismatched:Result<u64,bool>=Ok(7); \
     result:Option<u64>=accept(mismatched);return None();}";
  let parsed=parse(source).unwrap();
  let result=emit_ir(&parsed);
  assert!(result.is_err(),"semantic type equality must survive array ABI erasure");
 }
 #[test]
 fn native_codegen_rejects_nonexhaustive_nested_match_and_wrong_payloads(){
  for source in [
   "fn main()->Option<Result<u64,bool>>{return Some(Ok(false));}",
   "fn main()->Option<Result<u64,bool>>{return Some(Some(7));}",
   "fn f(v:Option<Result<u64,bool>>)->u64{case v of Some(x) -> begin return 7; end end} fn main()->u64{return 1;}",
  ]{
   assert!(emit_ir(&parse(source).unwrap()).is_err(),"{source}");
  }
 }
 #[test]
 fn parse_env_flag_distinguishes_off_on_and_invalid_values(){
  use std::ffi::OsStr;
  assert!(!parse_env_flag("CEL_JIT_POLL",None).unwrap());
  for off in [""," ","0","off","OFF","false","No"]{
   assert!(!parse_env_flag("CEL_JIT_POLL",Some(OsStr::new(off))).unwrap(),"{off}");
  }
  for on in ["1"," 1 ","on","ON","true","YES"]{
   assert!(parse_env_flag("CEL_JIT_POLL",Some(OsStr::new(on))).unwrap(),"{on}");
  }
  for bad in ["2","flase","enabled","jit"]{
   assert!(parse_env_flag("CEL_JIT_POLL",Some(OsStr::new(bad))).is_err(),"{bad}");
  }
 }

 #[test]
 fn checked_int_cast_emits_native_trunc_zext_and_sext_ir(){
  let source="fn main()->i64{    b:Option<u8>=200 as? u8;    s:Option<i8>=-120 as? i8;    u_wide:i64=((b ?? 0) as? i64) ?? -1;    s_wide:i64=((s ?? 0) as? i64) ?? -1;    return u_wide+s_wide;}";
  let ir=emit_ir(&parse(source).unwrap()).expect("emit checked cast llvm ir");
  assert!(ir.contains("trunc i64"),"expected trunc i64 in IR:
{ir}");
  assert!(ir.contains("zext i8"),"expected zext i8 in IR:
{ir}");
  assert!(ir.contains("sext i8"),"expected sext i8 in IR:
{ir}");
 }
}

#[cfg(test)]
mod large_aggregate_codegen_tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn larger_array_and_struct_lower_without_per_byte_sum_expansion(){
  let fields=(0..128).map(|i|format!("f{i}:u64")).collect::<Vec<_>>().join(",");
  let source=format!("struct Large{{{fields}}} fn wrap(x:Large)->Option<Large>{{return Some(x);}} fn get(x:Large)->u64{{return x.f127;}} fn last(x:[u64;1024])->u64{{return x[1023];}} fn main()->u64{{return 0;}}");
  let ir=super::super::emit_ir(&parse(&source).unwrap()).unwrap();
  assert!(ir.contains("[1024 x i8]"));
  assert!(ir.contains("[8192 x i8]"));
  assert!(ir.lines().count()<10_000);
 }
 #[test]
 fn large_array_slice_allocates_dynamic_heap_storage(){
  let p=parse("fn slice(x:[u64;1024],n:u64)->[u64]{return x[..n];} fn main()->u64{return 0;}").unwrap();
  let ir=super::super::emit_ir(&p).unwrap();
  assert!(ir.contains("define ptr @cel_slice([8192 x i8] %r0, i64 %r1)"),"{ir}");
  assert!(ir.contains("@.cel.heap.alloc("),"{ir}");
  assert!(!ir.lines().any(|l|l.contains("icmp ule i64")&&l.ends_with(", 32")));
 }
 #[test]
 fn large_enum_over_256_variants_lowers_with_32bit_tag(){
  let variants=(0..300).map(|i|if i==299{format!("V{i}(u64)")}else{format!("V{i}")}).collect::<Vec<_>>().join(",");
  let p=parse(&format!("enum Big{{{variants}}} fn main()->u64{{x=Big::V299(42);return case x of Big::V0 -> 1; Big::V299(n) -> n; _ -> 0 end;}}")).unwrap();
  let ir=super::super::emit_ir(&p).unwrap();
  assert!(ir.contains("icmp ule i32"),"{ir}");
  assert!(ir.contains("icmp eq i32"),"{ir}");
 }
 #[test]
 fn native_scratch_budget_counts_multiple_allocations(){
  let limit=celc_parser::value_limits::max_native_stack_bytes().unwrap();
  let mut writer=Writer::new();
  writer.reserve_stack(limit/8*8).unwrap();
  assert!(writer.reserve_stack(8).is_err());
 }
}

#[cfg(test)]
mod large_collection_stride_tests {
 use celc_parser::parse;
 #[test]
 fn native_heap_uses_verified_large_element_stride(){
  let p=parse("struct Large{data:[u64;64]} fn main()->u64{r=Large{data:[7;64]};v:Vec<Large>=vec_new();vec_push(v,r);m:Map<u64,Large>=map_new();map_put(m,1,r);x=v[0];return x.data[63]+len(m);}").unwrap();
  let ir=super::super::emit_ir(&p).unwrap();
  assert!(!ir.contains("%stridesmall"));
  assert!(ir.contains("i64 512"),"{ir}");
  assert!(ir.contains("i64 520"),"{ir}");
  // D-05: map buckets must always round to a power of two independent of __MAX_MAP_ITEMS__,
  // and sidecar allocation must check overflow before malloc.
  assert!(ir.contains("call i64 @.cel.heap.vec.storage(i64 %cap, i64 536870912)"),"{ir}");
  assert!(ir.contains("llvm.uadd.with.overflow.i64(i64 %bytes, i64 %sidecar)"),"{ir}");
 }
}
