//! Runtime value primitives shared by explicit MIR evaluation and native resumable code.
//! Binding an instruction specializes its operands once when the body is compiled.
use super::*;

pub(super) type Primitive = Box<dyn Fn(&mut Machine) -> Result<(), Fault> + Send + Sync>;

/// Keep construction and its observable allocation footprint identical in
/// managed code and when the kernel reuses an initialized result slot.
pub(super) fn record_fields(fields: &[Reg], mut read: impl FnMut(Reg) -> Result<Value, Fault>) -> Result<Vec<Value>, Fault> {
    fields.iter().map(|r| read(*r)).collect()
}

impl Machine {
    // Extracting a nested sum preserves the outer register. On a repeated
    // projection, reuse the destination box and clone just its child. Charge
    // the cloned child: cloning a Vec or String can discard spare capacity.
    fn extract_payload(&mut self, dest: Reg, source: Reg, variant: SumVariant, move_src: bool) -> Result<(), Fault> {
        let (matches, payload) = self.variant(source, variant)?;
        if !matches { return Err(Fault::WrongVariant); }
        if move_src {
            if payload.is_none() { return Err(Fault::WrongVariant); }
            let moved = match self.take_return(source)? {
                Value::Some(v) | Value::Ok(v) | Value::Err(v) | Value::Variant { payload: Some(v), .. } => crate::unbox_value(v),
                _ => return Err(Fault::WrongVariant),
            };
            return self.write_built(dest, moved);
        }
        let payload = payload.ok_or(Fault::WrongVariant)?;
        if let Some((tag, Some(child))) = Self::sum_parts(payload) {
            let old = self.registers.get(dest.0).and_then(Option::as_ref).and_then(Self::sum_parts);
            if old.is_some_and(|(old_tag, old_child)| old_tag == tag && old_child.is_some()) {
                self.kind(dest)?.validate_built_value(payload).map_err(|e| Fault::InvalidValue(e.0))?;
                let child = child.clone();
                if let Some(memory) = &mut self.memory {
                    let bytes = crate::eval::logical_value_bytes(&child)?.checked_add(std::mem::size_of::<Value>())
                        .ok_or(Fault::MemoryExceeded)?;
                    memory.replace_cost(dest, bytes, self.calls.as_ref().map_or(0, |calls| calls.bytes()))?;
                    if let Some(cache) = &mut memory.views { cache.invalidate(dest); }
                }
                let target = match self.registers[dest.0].as_mut() {
                    Some(Value::Some(v) | Value::Ok(v) | Value::Err(v) | Value::Variant { payload: Some(v), .. }) => v,
                    _ => unreachable!("destination sum was checked before the projection"),
                };
                **target = child;
                return Ok(());
            }
        }
        let value = payload.clone();
        self.write_built(dest, value)
    }
}

macro_rules! primitives {
 ($machine:ident,$moved:ident; $( $kind:ident { $($field:ident),* } => $operation:expr, )*) => {
  impl Machine {
   pub(crate) fn operation_moving(&mut self, op: &Op, $moved: bool) -> Result<(), Fault> {
    let $machine = self;
    match op {
     $(Op::$kind { $($field),* } => $operation,)*
     Op::Phi { .. } => Err(Fault::InvalidPlan("Phi executed outside block entry".into())),
     Op::Call { .. } | Op::CallUnit { .. } => Err(Fault::InvalidPlan("unhandled call in resumable MIR".into())),
    }
   }
   pub(super) fn bind_primitive(op: Op, $moved: bool) -> Option<Primitive> {
    match op {
     $(Op::$kind { $($field),* } => Some(Box::new(move |$machine| {
       $(let $field = &$field;)*
       $operation
     })),)*
     Op::Phi { .. } | Op::Call { .. } | Op::CallUnit { .. } => None,
    }
   }
  }
 }
}
primitives!(machine,moved;
 Const{dest,value} => {
    // In an ordinary frame the loop may revisit the same literal SSA
    // definition. Its existing buffer has exactly the freshly cloned cost.
    if machine.memory.is_none()&&matches!((value,machine.registers.get(dest.0).and_then(Option::as_ref)),
     (Value::Text(literal),Some(Value::Text(current))) if current.capacity()==literal.len()&&current==literal){
     return Ok(());
    }
    let known=match value{
     Value::I64(_)|Value::U64(_)|Value::Bool(_)|Value::Char(_)|Value::Float(_)|Value::Wide(_)|Value::None=>
      Some(std::mem::size_of::<Value>()),
     Value::Atom(name)=>Some(std::mem::size_of::<Value>()+name.len()),
     Value::Text(text)=>Some(std::mem::size_of::<Value>()+text.len()),
     _=>None,
    };
    let cloned=value.clone();
    if known.is_some()&&!matches!(machine.kind(*dest)?,ValueShape::Narrow(_)|ValueShape::Text){
     machine.store_with_cost(*dest,cloned,known)
    }else{
     machine.write(*dest,cloned)
    }
   },
 Array{dest,elements} => {
    let mask=machine.vectors.as_ref()
     .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
    let mut i=0usize;
    let values=record_fields(elements,|r|{
     let idx=i; i+=1;
     if idx<64&&(mask&(1u64<<idx))!=0{machine.take_return(r)}else{machine.read(r)}
    })?;
    machine.write_built(*dest,Value::Array(values))
   },
 Len{dest,source} => {
    let len=match machine.read_ref(*source)?{
     Value::Array(v)|Value::Slice(v)=>v.len(),Value::Vector{elements,..}=>elements.len(),Value::Text(v)=>v.len(),
     Value::Map(entries)=>entries.len(),Value::Bytes(bytes)=>bytes.len(),
     _=>return Err(Fault::InvalidPlan("length requires a sequence".into())),
    };
    machine.store_with_cost(*dest,Value::U64(len as u64),Some(std::mem::size_of::<Value>()))
   },
 Capacity{dest,source} => {
    let Value::Vector{capacity,..}=machine.read_ref(*source)? else{
     return Err(Fault::InvalidPlan("capacity requires Vec".into()));
    };
    machine.store_with_cost(*dest,Value::U64(*capacity as u64),Some(std::mem::size_of::<Value>()))
   },
 VecNew{dest,capacity} => {
    let capacity=machine.sequence_index(*capacity)?;
    machine.write(*dest,Value::Vector{elements:Default::default(),capacity})
   },
 VecFrom{dest,source} => {
    let elements=match machine.operand(*source,moved)?{
     Value::Array(values)|Value::Slice(values)=>values,
     _=>return Err(Fault::InvalidPlan("vec_from requires an array or slice".into())),
    };
    let capacity=elements.len();machine.write_built(*dest,Value::Vector{elements:elements.into(),capacity})
   },
 Clone{dest,source} => {
    let value=machine.operand(*source,moved)?;machine.write_built(*dest,value)
   },
 VecClone{dest,source} => {
    let value=machine.operand(*source,moved)?;machine.write_built(*dest,value)
   },
 MapNew{dest} => machine.store_with_cost(*dest,Value::Map(Default::default()),Some(std::mem::size_of::<Value>())),
 MapPut{dest,source,key,value} => machine.put_map(*dest,*source,*key,*value,moved),
 MapGet{dest,source,key} => {
    let move_src=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let value=if move_src{
     let Value::Map(mut entries)=machine.take_return(*source)? else{
      return Err(Fault::InvalidPlan("map lookup requires Map".into()));
     };
     let key=machine.read_ref(*key)?;
     let found=if entries.is_unique(){
      entries.remove(key)
     }else{
      entries.get(key).cloned()
     };
     found.map(|value|Value::Some(Box::new(value))).unwrap_or(Value::None)
    }else{
     let Value::Map(entries)=machine.read_ref(*source)? else{
      return Err(Fault::InvalidPlan("map lookup requires Map".into()));
     };
     let key=machine.read_ref(*key)?;
     entries.get(key).map(|value|Value::Some(Box::new(value.clone()))).unwrap_or(Value::None)
    };
    machine.write_built(*dest,value)
   },
 MapRemove{dest,updated,source,key} => {
    let key=machine.read(*key)?;
    let Value::Map(mut entries)=machine.operand(*source,moved)? else{
     return Err(Fault::InvalidPlan("map removal requires Map".into()));
    };
    let removed=entries.remove(&key).map(|value|Value::Some(Box::new(value))).unwrap_or(Value::None);
    machine.write_built(*dest,removed)?;machine.write_built(*updated,Value::Map(entries))
   },
 BinaryNew{dest} => machine.write(*dest,Value::Bytes(Vec::new().into())),
 BinaryConcat{dest,left,right} => {
    // The move plan leaves the left operand in place when both refer to it.
    let (Value::Bytes(mut left),Value::Bytes(right))=(machine.operand(*left,moved)?,machine.read_ref(*right)?) else{
     return Err(Fault::InvalidPlan("binary concatenation requires Binary operands".into()));
    };
    if left.len().checked_add(right.len()).is_none_or(|length|length>celc_mir::sum_layout::max_heap_bytes()){
     return Err(Fault::InvalidValue("Binary concatenation exceeds its allocation quota".into()));
    }
    left.extend_from_slice(right);machine.write(*dest,Value::Bytes(left))
   },
 BinaryPush{dest,source,value} => machine.push_binary(*dest,*source,*value,moved),
 VecPush{dest,source,value} => machine.push_vector(*dest,*source,*value,moved),
 VecInsert{dest,source,index,value} => {
    let move_val=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    let index=machine.sequence_index(*index)?;
    if index>elements.len(){return Err(Fault::InvalidValue("Vec insertion index out of bounds".into()));}
    let capacity=machine.grown_capacity(*source,capacity,elements.len()+1)?;
    let item=if move_val{machine.take_return(*value)?}else{machine.read(*value)?};
    elements.insert(index,item);
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecReserve{dest,source,additional} => {
    let (elements,capacity)=machine.vector(*source,moved)?;
    let needed=elements.len().checked_add(machine.sequence_index(*additional)?)
     .ok_or_else(||Fault::InvalidValue("Vec reservation overflow".into()))?;
    let capacity=machine.grown_capacity(*source,capacity,needed)?;
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecClear{dest,source} => {
    let (_,capacity)=machine.vector(*source,moved)?;
    machine.write(*dest,Value::Vector{elements:Default::default(),capacity})
   },
 VecExtend{dest,source,other} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    let added: Vec<Value>=match machine.read(*other)?{
     Value::Array(values)|Value::Slice(values)=>values,
     Value::Vector{elements,..}=>elements.into_vec(),
     _=>return Err(Fault::InvalidPlan("Vec extension requires a sequence".into())),
    };
    let needed=elements.len().checked_add(added.len())
     .ok_or_else(||Fault::InvalidValue("Vec extension overflow".into()))?;
    let capacity=machine.grown_capacity(*source,capacity,needed)?;
    elements.extend(added);
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecTruncate{dest,source,length} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    elements.truncate(machine.sequence_index(*length)?);
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecReverse{dest,source} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;elements.reverse();
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecSwap{dest,source,left,right} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    let left=machine.sequence_index(*left)?;let right=machine.sequence_index(*right)?;
    if left>=elements.len()||right>=elements.len(){
     return Err(Fault::InvalidValue("Vec swap index out of bounds".into()));
    }
    elements.swap(left,right);
    machine.write_built(*dest,Value::Vector{elements,capacity})
   },
 VecPop{dest,updated,source} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    let value=elements.pop().map(|v|Value::Some(Box::new(v))).unwrap_or(Value::None);
    machine.write_built(*updated,Value::Vector{elements,capacity})?;
    machine.write(*dest,value)
   },
 VecRemove{dest,updated,source,index} => {
    let (mut elements,capacity)=machine.vector(*source,moved)?;
    let index=machine.sequence_index(*index)?;
    if index>=elements.len(){return Err(Fault::InvalidValue("Vec removal index out of bounds".into()));}
    let value=elements.remove(index);
    machine.write_built(*updated,Value::Vector{elements,capacity})?;
    machine.write(*dest,value)
   },
 Index{dest,source,index} => {
    let index=machine.sequence_index(*index)?;
    // The verified register type already names the container, so each branch
    // reads the value once instead of probing it and then re-reading it.
    if matches!(machine.function.kinds[source.0],ValueShape::Binary){
     let Value::Bytes(bytes)=machine.read_ref(*source)? else{
      return Err(Fault::InvalidPlan("binary index requires Binary".into()));
     };
     let byte=*bytes.get(index)
      .ok_or_else(||Fault::InvalidValue("binary index out of bounds".into()))?;
     return machine.write(*dest,Value::U64(u64::from(byte)));
    }
    if matches!(machine.function.kinds[source.0],ValueShape::Map(_)){
     let Value::Map(entries)=machine.read_ref(*source)? else{
      return Err(Fault::InvalidPlan("map index requires Map".into()));
     };
     let (key,value)=entries.at(index).cloned()
      .ok_or_else(||Fault::InvalidValue("map generator index out of bounds".into()))?;
     return machine.write(*dest,Value::Record(vec![key,value]));
    }
    let move_src=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let value=if move_src{
     match machine.take_return(*source)?{
      Value::Array(mut v)|Value::Slice(mut v)=>{
       if index>=v.len(){return Err(Fault::InvalidValue("sequence index out of bounds".into()));}
       v.swap_remove(index)
      }
      Value::Vector{mut elements,..}=>{
       if index>=elements.len(){return Err(Fault::InvalidValue("sequence index out of bounds".into()));}
       if elements.is_unique(){
        elements.remove(index)
       }else{
        elements[index].clone()
       }
      }
      _=>return Err(Fault::InvalidPlan("index requires an array or slice".into())),
     }
    }else{
     let values: &[Value]=match machine.read_ref(*source)?{
      Value::Array(v)|Value::Slice(v)=>v.as_slice(),
      Value::Vector{elements,..}=>elements.as_slice(),
      _=>return Err(Fault::InvalidPlan("index requires an array or slice".into())),
     };
     values.get(index).cloned().ok_or_else(||Fault::InvalidValue("sequence index out of bounds".into()))?
    };
    machine.write_built(*dest,value)
   },
 WithIndex{dest,source,index,value} => {
    let index=machine.sequence_index(*index)?;
    let element=machine.read(*value)?;
    let value=match machine.operand(*source,moved)?{
     Value::Array(mut v)=>{
      let target=v.get_mut(index).ok_or_else(||Fault::InvalidValue("sequence index out of bounds".into()))?;
      *target=element;
      Value::Array(v)
     }
     Value::Slice(mut v)=>{
      let target=v.get_mut(index).ok_or_else(||Fault::InvalidValue("sequence index out of bounds".into()))?;
      *target=element;
      Value::Slice(v)
     }
     Value::Vector{mut elements,capacity}=>{
      let target=elements.get_mut(index).ok_or_else(||Fault::InvalidValue("sequence index out of bounds".into()))?;
      *target=element;
      Value::Vector{elements,capacity}
     }
     _=>return Err(Fault::InvalidPlan("index update requires an array or slice".into())),
    };
    machine.write_built(*dest,value)
   },
 Slice{dest,source,start,end} => {
    let start=machine.sequence_index(*start)?;let end=machine.sequence_index(*end)?;
    let value=match machine.read_ref(*source)?{
     Value::Array(v)|Value::Slice(v)=>Value::Slice(v.get(start..end)
      .ok_or_else(||Fault::InvalidValue("slice range out of bounds".into()))?.to_vec()),
     Value::Text(v)=>Value::Text(v.get(start..end)
      .ok_or_else(||Fault::InvalidValue("String range exceeds bounds or UTF-8 boundaries".into()))?.to_owned()),
     Value::Bytes(v)=>Value::Bytes(v.get(start..end)
      .ok_or_else(||Fault::InvalidValue("Binary range out of bounds".into()))?.to_vec().into()),
     Value::Vector{elements,..}=>{
      let elements=elements.get(start..end).ok_or_else(||Fault::InvalidValue("Vec range out of bounds".into()))?.to_vec();
      let capacity=elements.len();Value::Vector{elements:elements.into(),capacity}
     },
     _=>return Err(Fault::InvalidPlan("slice requires a sequence".into())),
    };
    machine.write(*dest,value)
   },
 TextConcat{dest,left,right} => {
    let Value::Text(mut left)=machine.operand(*left,moved)? else{
     return Err(Fault::InvalidPlan("String concatenation requires String operands".into()));
    };
    let right=machine.text(*right)?;
    let limit=if *machine.kind(*dest)?==ValueShape::Text{celc_mir::sum_layout::MAX_TEXT_BYTES}else{celc_mir::sum_layout::max_heap_bytes()};
    if left.len()+right.len()>limit{
     return Err(Fault::InvalidValue("String concatenation exceeds its allocation quota".into()));
    }
    left.push_str(right);
    machine.write(*dest,Value::Text(left))
   },
 TextClone{dest,source} => {let value=machine.operand(*source,moved)?;machine.write(*dest,value)},
 TextSplice{dest,source,start,end,replacement} => {
    let text=machine.text(*source)?;let replacement=machine.text(*replacement)?;
    let start=machine.sequence_index(*start)?;let end=machine.sequence_index(*end)?;
    if text.get(start..end).is_none(){
     return Err(Fault::InvalidValue("String edit exceeds bounds or UTF-8 boundaries".into()));
    }
    let length=text.len().checked_sub(end-start).and_then(|n|n.checked_add(replacement.len()))
     .filter(|n|*n<=celc_mir::sum_layout::max_heap_bytes())
     .ok_or_else(||Fault::InvalidValue("String edit exceeds its allocation quota".into()))?;
    let mut result=String::with_capacity(length);
    result.push_str(&text[..start]);result.push_str(replacement);result.push_str(&text[end..]);
    machine.write(*dest,Value::Text(result))
   },
 TextTruncate{dest,source,length} => {
    let text=machine.text(*source)?;
    let length=machine.sequence_index(*length)?.min(text.len());
    let prefix=text.get(..length)
     .ok_or_else(||Fault::InvalidValue("String truncation splits a UTF-8 character".into()))?;
    machine.write(*dest,Value::Text(prefix.to_owned()))
   },
 TextQuery{dest,source,needle,query} => {
    let text=machine.text(*source)?;let needle=machine.text(*needle)?;
    let result=match query{
     TextQuery::Contains=>Value::Bool(text.contains(needle)),
     TextQuery::StartsWith=>Value::Bool(text.starts_with(needle)),
     TextQuery::EndsWith=>Value::Bool(text.ends_with(needle)),
     TextQuery::Find=>text.find(needle).map(|at|Value::Some(Box::new(Value::U64(at as u64))))
      .unwrap_or(Value::None),
    };
    machine.write(*dest,result)
   },
 Record{dest,fields} => {
    let mask=machine.vectors.as_ref()
     .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
    let metered=machine.memory.is_some();
    let slot=std::mem::size_of::<Value>();
    let mut extra_bytes=0usize;
    let mut all_known=metered;
    let mut i=0usize;
    let values=record_fields(fields,|r|{
     let idx=i; i+=1;
     if idx<64&&(mask&(1u64<<idx))!=0{
      if all_known{
       extra_bytes=extra_bytes.checked_add(machine.register_bytes(r)?-slot).ok_or(Fault::MemoryExceeded)?;
      }
      machine.take_return(r)
     }else{
      let v=machine.read(r)?;
      if all_known&&!is_scalar_value(&v){all_known=false;}
      Ok(v)
     }
    })?;
    let cost=if all_known{
     Some(slot.checked_add(values.capacity().checked_mul(slot).ok_or(Fault::MemoryExceeded)?)
      .and_then(|n|n.checked_add(extra_bytes)).ok_or(Fault::MemoryExceeded)?)
    }else{None};
    machine.write_built_with_cost(*dest,Value::Record(values),cost)
   },
 Field{dest,source,index} => {
    let move_src=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let stolen=if move_src{
     let Value::Record(mut values)=machine.take_return(*source)? else{
      return Err(Fault::InvalidPlan("field read requires a struct".into()));
     };
     if *index>=values.len(){
      return Err(Fault::InvalidPlan("struct field index out of bounds".into()));
     }
     values.swap_remove(*index)
    }else if machine.vectors.as_ref().is_some_and(|v|v.steals_field(machine.cursor.block,machine.cursor.next_op)){
     machine.steal_field(*source,*index)?
    }else{
     let Value::Record(values)=machine.read_ref(*source)? else{
      return Err(Fault::InvalidPlan("field read requires a struct".into()));
     };
     values.get(*index).cloned().ok_or_else(||
      Fault::InvalidPlan("struct field index out of bounds".into())
     )?
    };
    machine.write_built(*dest,stolen)
   },
 WithField{dest,source,index,value} => {
    let move_val=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let field=if move_val{machine.take_return(*value)?}else{machine.read(*value)?};
    let Value::Record(mut values)=machine.operand(*source,moved)? else{
     return Err(Fault::InvalidPlan("field update requires a struct".into()));
    };
    let target=values.get_mut(*index).ok_or_else(||
     Fault::InvalidPlan("struct field index out of bounds".into())
    )?;
    *target=field;
    machine.write_built(*dest,Value::Record(values))
   },
 Make{dest,variant,payload} => {
    let move_payload=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    let metered=machine.memory.is_some();
    let slot=std::mem::size_of::<Value>();
    let (inner,cost)=match payload{
     Some(r)=>{
      if move_payload{
       let child_bytes=if metered{Some(machine.register_bytes(*r)?)}else{None};
       let v=machine.take_return(*r)?;
       let cost=child_bytes.map(|b|slot.checked_add(b).ok_or(Fault::MemoryExceeded)).transpose()?;
       (Some(Box::new(v)),cost)
      }else{
       let v=machine.read(*r)?;
       let cost=if metered&&is_scalar_value(&v){Some(slot*2)}else{None};
       (Some(Box::new(v)),cost)
      }
     },
     None=>(None,if metered{Some(slot)}else{None}),
    };
    let value=match (variant,inner){
     (SumVariant::None,None)=>Value::None,
     (SumVariant::Some,Some(v))=>Value::Some(v),
     (SumVariant::Ok,Some(v))=>Value::Ok(v),
     (SumVariant::Err,Some(v))=>Value::Err(v),
     (SumVariant::Named(tag),payload)=>Value::Variant{tag:*tag,payload},
     _=>return Err(Fault::InvalidPlan("constructor arity mismatch".into())),
    };
    machine.write_built_with_cost(*dest,value,cost)
   },
 Test{dest,source,variant} => {
    let (matches,_)=machine.variant(*source,*variant)?;
    machine.store_with_cost(*dest,Value::Bool(matches),Some(std::mem::size_of::<Value>()))
   },
 Extract{dest,source,variant} => {
    let move_src=machine.vectors.as_ref()
     .is_some_and(|v|(v.call_move_mask(machine.cursor.block,machine.cursor.next_op)&1)!=0);
    machine.extract_payload(*dest,*source,*variant,move_src)
   },
 Equal{dest,left,right} => {
    let left=machine.read_ref(*left)?;let right=machine.read_ref(*right)?;
    let equal=match (left,right){
     (Value::Float(left),Value::Float(right))=>left.equal(*right),
     _=>left==right,
    };
    machine.store_with_cost(*dest,Value::Bool(equal),Some(std::mem::size_of::<Value>()))
   },
 Unary{dest,op,value} => {
    use celc_mir::sum_layout::WideValue;
    let output=match (op,machine.read(*value)?){
     (Unary::Neg,Value::I64(n))=>
      Value::I64(n.checked_neg().ok_or(Fault::Arithmetic)?),
     (Unary::Neg,Value::Float(value))=>Value::Float(value.negated()),
     (Unary::Neg,Value::Wide(WideValue::I128(value)))=>
      Value::Wide(WideValue::I128(value.checked_neg().ok_or(Fault::Arithmetic)?)),
     (Unary::Not,Value::Bool(b))=>Value::Bool(!b),
     (Unary::BitNot,Value::I64(value))=>Value::I64(!value),
     (Unary::BitNot,Value::U64(value))=>{
      let width=match machine.kind(*dest)?{ValueShape::Narrow(kind)=>kind.bits(),_=>64};
      Value::U64(celc_parser::bitwise::complement(u128::from(value),width) as u64)
     }
     (Unary::BitNot,Value::Wide(WideValue::I128(value)))=>Value::Wide(WideValue::I128(!value)),
     (Unary::BitNot,Value::Wide(WideValue::U128(value)))=>Value::Wide(WideValue::U128(!value)),
     (Unary::IntCast,Value::I64(n))=>match machine.kind(*dest)?{
      ValueShape::I64=>Value::I64(n),
      ValueShape::Narrow(kind) if kind.signed()=>Value::I64(n),
      ValueShape::U64|ValueShape::Narrow(_)=>Value::U64(u64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Wide(celc_parser::wide::WideInt::I128)=>Value::Wide(WideValue::I128(i128::from(n))),
      ValueShape::Wide(celc_parser::wide::WideInt::U128)=>Value::Wide(WideValue::U128(u128::try_from(n).map_err(|_|Fault::Arithmetic)?)),
      _=>return Err(Fault::InvalidPlan("wrong int cast target".into())),
     },
     (Unary::IntCast,Value::U64(n))=>match machine.kind(*dest)?{
      ValueShape::U64=>Value::U64(n),
      ValueShape::Narrow(kind) if !kind.signed()=>Value::U64(n),
      ValueShape::I64|ValueShape::Narrow(_)=>Value::I64(i64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Wide(celc_parser::wide::WideInt::I128)=>Value::Wide(WideValue::I128(i128::from(n))),
      ValueShape::Wide(celc_parser::wide::WideInt::U128)=>Value::Wide(WideValue::U128(u128::from(n))),
      _=>return Err(Fault::InvalidPlan("wrong int cast target".into())),
     },
     (Unary::IntCast,Value::Wide(WideValue::I128(n)))=>match machine.kind(*dest)?{
      ValueShape::I64=>Value::I64(i64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Narrow(kind) if kind.signed()=>Value::I64(i64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::U64|ValueShape::Narrow(_)=>Value::U64(u64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Wide(celc_parser::wide::WideInt::I128)=>Value::Wide(WideValue::I128(n)),
      ValueShape::Wide(celc_parser::wide::WideInt::U128)=>Value::Wide(WideValue::U128(u128::try_from(n).map_err(|_|Fault::Arithmetic)?)),
      _=>return Err(Fault::InvalidPlan("wrong int cast target".into())),
     },
     (Unary::IntCast,Value::Wide(WideValue::U128(n)))=>match machine.kind(*dest)?{
      ValueShape::U64=>Value::U64(u64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Narrow(kind) if !kind.signed()=>Value::U64(u64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::I64|ValueShape::Narrow(_)=>Value::I64(i64::try_from(n).map_err(|_|Fault::Arithmetic)?),
      ValueShape::Wide(celc_parser::wide::WideInt::I128)=>Value::Wide(WideValue::I128(i128::try_from(n).map_err(|_|Fault::Arithmetic)?)),
      ValueShape::Wide(celc_parser::wide::WideInt::U128)=>Value::Wide(WideValue::U128(n)),
      _=>return Err(Fault::InvalidPlan("wrong int cast target".into())),
     },
     (Unary::ToU64Bits,Value::I64(n))=>Value::U64(n as u64),
     (Unary::ToU64Bits,Value::U64(n))=>Value::U64(n),
     (Unary::ToU64Bits,Value::Wide(WideValue::I128(n)))=>Value::U64(n as u64),
     (Unary::ToU64Bits,Value::Wide(WideValue::U128(n)))=>Value::U64(n as u64),
     _=>return Err(Fault::InvalidPlan("wrong unary operand".into())),
    };
    if matches!(machine.kind(*dest)?,ValueShape::Narrow(_))&&machine.kind(*dest)?.validate_value(&output).is_err(){
     return Err(Fault::Arithmetic);
    }
    machine.write(*dest,output)
   },
 Binary{dest,op,left,right} => {
    let left=machine.read_ref(*left)?;let right=machine.read_ref(*right)?;
    if let (Binary::Bits(operator),ValueShape::Narrow(kind))=(op,machine.kind(*dest)?){
     use celc_parser::bitwise::Bitwise;
     let out=match (left,right){
      (Value::I64(a),Value::I64(b))=>operator.eval(*a as u128,*b as u128,kind.bits(),true)
       .map(|bits|Value::I64(Bitwise::sign_extend(bits,kind.bits()) as i64)),
      (Value::U64(a),Value::U64(b))=>operator.eval(u128::from(*a),u128::from(*b),kind.bits(),false)
       .map(|bits|Value::U64(bits as u64)),
      _=>return Err(Fault::InvalidPlan("wrong narrow bitwise operands".into())),
     }.ok_or(Fault::Arithmetic)?;
     return machine.write(*dest,out);
    }
    if matches!(op,Binary::Remainder){
     if let (ValueShape::Narrow(kind),Value::I64(lhs),Value::I64(-1))=(machine.kind(*dest)?,left,right){
      if !kind.contains(-i128::from(*lhs)){return Err(Fault::Arithmetic);}
     }
    }
    let out=binary(*op,left,right)?;
    if matches!(machine.kind(*dest)?,ValueShape::Narrow(_))&&machine.kind(*dest)?.validate_value(&out).is_err(){
     return Err(Fault::Arithmetic);
    }
    machine.write(*dest,out)
   },
);
