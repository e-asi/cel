//! Conservative effect summaries for verified typed MIR.
//! Effects are monotone over the call graph. Unknown host calls fail closed.
//! A summary is not a proof of termination, absence of allocation failure,
//! or safe reordering of checked instructions.
use crate::nested::{Exit,Function,Op,CODE_APPLY,STACKTRACE};
use std::collections::{HashMap,VecDeque};

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct Effects(u16);
impl Effects{
    pub const MAY_FAIL:Self=Self(1<<0);
    pub const ALLOCATE:Self=Self(1<<1);
    pub const READ_VALUE:Self=Self(1<<2);
    pub const UPDATE_VALUE:Self=Self(1<<3);
    pub const IO:Self=Self(1<<4);
    pub const OBSERVE_RUNTIME:Self=Self(1<<5);
    pub const UNKNOWN_CALL:Self=Self(1<<6);
    pub const HANDLE_VALUE:Self=Self(1<<7);
    pub const MAY_SUSPEND:Self=Self(1<<8);
    pub const fn contains(self,other:Self)->bool{self.0&other.0==other.0}
    pub const fn union(self,other:Self)->Self{Self(self.0|other.0)}
    pub const fn may_suspend(self)->bool{self.contains(Self::MAY_SUSPEND)}
    pub const fn deterministic_local(self)->bool{
        self.0&(Self::IO.0|Self::OBSERVE_RUNTIME.0|Self::UNKNOWN_CALL.0|Self::MAY_SUSPEND.0)==0
    }
    fn add(&mut self,other:Self)->bool{
        let next=self.union(other);
        let changed=next!=*self;
        *self=next;changed
    }
}

fn intrinsic(function:&Function,name:&str)->Effects{
    let local=Effects::MAY_FAIL.union(Effects::READ_VALUE).union(Effects::ALLOCATE);
    match name{
        "print"|"print_i64"|"print_u64"|"print_bool"=>Effects::IO.union(Effects::MAY_FAIL),
        STACKTRACE|CODE_APPLY=>Effects::OBSERVE_RUNTIME.union(Effects::ALLOCATE).union(Effects::MAY_FAIL),
        _ if function.const_table(name).is_some()=>local,
        _ if celc_parser::value_builtins::ValueBuiltin::from_name(name).is_some()=>local,
        _ if crate::heap_codec::is_builtin(name)=>{
            if crate::heap_codec::is_owned(name){local.union(Effects::HANDLE_VALUE)}else{local}
        }
        _ if celc_parser::runtime_primitives::is_non_blocking_primitive(name)=>{
            Effects::OBSERVE_RUNTIME.union(Effects::MAY_FAIL).union(Effects::ALLOCATE)
        }
        _=>Effects::UNKNOWN_CALL.union(Effects::MAY_FAIL).union(Effects::MAY_SUSPEND),
    }
}
fn operation(op:&Op)->Effects{
    let fail=Effects::MAY_FAIL;
    let read=Effects::READ_VALUE;
    let alloc=Effects::ALLOCATE;
    let update=Effects::UPDATE_VALUE;
    match op{
        Op::Const{..}=>alloc.union(fail),
        Op::Binary{..}|Op::Unary{..}|Op::Equal{..}=>fail.union(read),
        Op::Phi{..}|Op::Test{..}=>read,
        Op::Len{..}|Op::Capacity{..}|Op::Index{..}|Op::Field{..}|Op::Extract{..}|
        Op::TextQuery{..}|Op::MapGet{..}=>read.union(fail),
        Op::Array{..}|Op::Record{..}|Op::Make{..}|Op::Slice{..}|Op::Clone{..}|
        Op::VecClone{..}|Op::TextClone{..}|Op::VecNew{..}|Op::VecFrom{..}|
        Op::MapNew{..}|Op::BinaryNew{..}=>read.union(alloc).union(fail),
        Op::WithIndex{..}|Op::WithField{..}|Op::TextConcat{..}|Op::TextSplice{..}|
        Op::TextTruncate{..}|Op::MapPut{..}|Op::MapRemove{..}|Op::BinaryPush{..}|
        Op::BinaryConcat{..}|Op::VecPush{..}|Op::VecInsert{..}|Op::VecReserve{..}|
        Op::VecClear{..}|Op::VecExtend{..}|Op::VecTruncate{..}|Op::VecReverse{..}|
        Op::VecSwap{..}|Op::VecPop{..}|Op::VecRemove{..}=>read.union(update).union(alloc).union(fail),
        Op::Call{..}|Op::CallUnit{..}=>fail,
    }
}

/// Analyze once after typed lowering. Each newly discovered bit propagates
/// through reverse call edges, so even recursive SCCs converge without
/// repeatedly scanning whole function bodies.
pub fn summarize(functions:&[Function])->HashMap<String,Effects>{
    let ids:HashMap<&str,usize>=functions.iter().enumerate().map(|(i,f)|(f.name.as_str(),i)).collect();
    let mut effects=vec![Effects::default();functions.len()];
    let mut callers=vec![Vec::new();functions.len()];
    for (i,f) in functions.iter().enumerate(){
        for block in &f.blocks{
            if matches!(block.exit,Some(Exit::Trap)){effects[i].add(Effects::MAY_FAIL);}
            for op in &block.operations{
                effects[i].add(operation(op));
                if let Op::Call{name,..}|Op::CallUnit{name,..}=op{
                    if let Some(&callee)=ids.get(name.as_str()){callers[callee].push(i);}
                    else{effects[i].add(intrinsic(f,name));}
                }
            }
        }
    }
    for list in &mut callers{list.sort_unstable();list.dedup();}
    let mut queue:VecDeque<_>=(0..functions.len()).collect();
    let mut queued=vec![true;functions.len()];
    while let Some(callee)=queue.pop_front(){
        queued[callee]=false;
        let summary=effects[callee];
        for &caller in &callers[callee]{
            if effects[caller].add(summary)&&!queued[caller]{
                queued[caller]=true;queue.push_back(caller);
            }
        }
    }
    functions.iter().zip(effects).map(|(f,e)|(f.name.clone(),e)).collect()
}

#[cfg(test)]
mod tests{
    use super::*;
    use crate::nested::{BasicBlock,Signature};
    fn function(name:&str,callees:&[&str])->Function{
        Function{name:name.into(),signature:Signature{parameters:vec![],result:None},
            parameters:vec![],kinds:vec![],captures:vec![],recoverable:false,
            blocks:vec![BasicBlock{operations:callees.iter().map(|name|Op::CallUnit{name:(*name).into(),args:vec![]}).collect(),exit:Some(Exit::ReturnUnit), fault_target: None}],
            file:None,locations:vec![],const_tables:vec![],borrowed_params:vec![]}
    }
    #[test]
    fn recursive_calls_propagate_external_effects_and_unknown_calls_fail_closed(){
        let summaries=summarize(&[
            function("a",&["b"]),function("b",&["a","print"]),
            function("local",&[]),function("unknown",&["foreign"]),
        ]);
        assert!(summaries["a"].contains(Effects::IO));
        assert!(summaries["b"].contains(Effects::IO));
        assert!(!summaries["a"].may_suspend());
        assert!(summaries["local"].deterministic_local());
        assert!(!summaries["local"].may_suspend());
        assert!(!summaries["unknown"].deterministic_local());
        assert!(summaries["unknown"].may_suspend());
    }

    #[test]
    fn may_suspend_separates_non_blocking_primitives_from_blocking_calls(){
        let summaries=summarize(&[
            function("pure_leaf",&[]),
            function("pure_parent",&["pure_leaf"]),
            function("table_reader",&["std::table::get","std::atomic::load_u64"]),
            function("dict_and_time",&["std::process_dict::put","std::time::monotonic_ns"]),
            function("sleeper",&["std::time::sleep_ms"]),
            function("mutex_locker",&["std::mutex::lock"]),
            function("net_reader",&["std::net::tcp_read"]),
            function("rec_a",&["rec_b"]),
            function("rec_b",&["rec_a","std::mutex::lock"]),
        ]);
        assert!(!summaries["pure_leaf"].may_suspend());
        assert!(!summaries["pure_parent"].may_suspend());
        assert!(!summaries["table_reader"].may_suspend());
        assert!(!summaries["table_reader"].deterministic_local());
        assert!(!summaries["dict_and_time"].may_suspend());
        assert!(!summaries["dict_and_time"].deterministic_local());
        assert!(summaries["sleeper"].may_suspend());
        assert!(summaries["mutex_locker"].may_suspend());
        assert!(summaries["net_reader"].may_suspend());
        assert!(summaries["rec_a"].may_suspend());
        assert!(summaries["rec_b"].may_suspend());
    }
}
