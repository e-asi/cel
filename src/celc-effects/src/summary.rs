//! Conservative interprocedural effect summaries over resolved source AST.
//! Unknown/indirect calls are not assumed pure. The call-graph worklist adds
//! each effect bit at most once per function, including recursive SCCs.
use std::collections::{HashMap,HashSet,VecDeque};
use celc_parser::{ComprehensionOutput,Expr,Item,Pattern,Program,Qualifier,Statement,TypeDecl};
use celc_parser::runtime_primitives::{self,SourceEffect};

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct Effects(u16);
impl Effects{
    pub const READ:Self=Self(1<<0);
    pub const WRITE:Self=Self(1<<1);
    pub const ALLOCATE:Self=Self(1<<2);
    pub const SUSPEND:Self=Self(1<<3);
    pub const IO:Self=Self(1<<4);
    pub const MAY_FAIL:Self=Self(1<<5);
    pub const UNKNOWN:Self=Self(1<<6);
    pub const MAY_DIVERGE:Self=Self(1<<7);
    pub const READ_STATE:Self=Self(1<<8);
    pub fn contains(self,effect:Self)->bool{self.0&effect.0==effect.0}
    pub fn union(self,other:Self)->Self{Self(self.0|other.0)}
    fn add(&mut self,other:Self){*self=self.union(other);}
    /// Source-level candidate only; optimization requires typed effect,
    /// ownership and totality proofs in addition to this summary.
    pub fn is_effect_free_candidate(self)->bool{self.0&!Self::READ.0==0}
}

#[derive(Default)]
struct Local{
    effects:Effects,
    calls:HashSet<String>,
    bindings:HashSet<String>,
}
impl Local{
    fn bind(&mut self,name:&str){self.bindings.insert(name.to_owned());}
    fn body(&mut self,body:&[Statement]){
        for stmt in body{
            match stmt{
                Statement::Let{name,value,..}=>{self.expr(value);self.bind(name);}
                Statement::Return(Some(e))|Statement::Expr(e)=>self.expr(e),
                Statement::Return(None)|Statement::Break|Statement::Continue=>{},
                Statement::Block(b)=>self.body(b),
                Statement::If{condition,then_body,else_body}=>{
                    self.expr(condition);self.body(then_body);self.body(else_body);
                }
                Statement::While{condition,body}=>{
                    self.effects.add(Effects::MAY_DIVERGE);self.expr(condition);self.body(body);
                }
                Statement::For{name,iterable,body}=>{
                    self.effects.add(Effects::MAY_FAIL);self.expr(iterable);self.bind(name);self.body(body);
                }
                Statement::Match{scrutinee,arms}=>{
                    self.expr(scrutinee);
                    for arm in arms{
                        if let Pattern::Variant{binding:Some(name),..}=&arm.pattern{self.bind(name);}
                        self.body(&arm.body);
                    }
                }
            }
        }
    }
    fn expr(&mut self,e:&Expr){
        match e{
            Expr::Variable(name)=>{
                self.effects.add(Effects::READ);
                if name=="state"{self.effects.add(Effects::READ_STATE);}
            }
            Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Boolean(_)
            |Expr::Char(_)|Expr::Float(_)|Expr::Atom(_)=>{},
            Expr::String(_)=>self.effects.add(Effects::ALLOCATE),
            Expr::Group(e)|Expr::Typed{expression:e,..}=>self.expr(e),
            Expr::Case{scrutinee,arms}=>{
                self.expr(scrutinee);
                for arm in arms{
                    if let Pattern::Variant{binding:Some(name),..}=&arm.pattern{self.bind(name);}
                    self.body(&arm.body);
                }
            }
            Expr::Try(t)=>{
                self.body(&t.body);
                if let Some((scrut,e))=&t.of_matcher{self.bind(scrut);self.expr(e);}
                if let Some((scrut,has_tr,e))=&t.catch_matcher{
                    if *has_tr{self.effects.add(Effects::ALLOCATE);}
                    self.bind(scrut);
                    self.expr(e);
                }
                self.body(&t.after_body);
            }
            Expr::Unary{operator,operand}=>{
                match operator.as_str(){
                    op if celc_parser::list_patterns::pack_word_endian(op).is_some()=>self.effects.add(Effects::ALLOCATE.union(Effects::MAY_FAIL)),
                    "await"=>self.effects.add(Effects::SUSPEND.union(Effects::MAY_FAIL)),
                    "try"|"-"=>self.effects.add(Effects::MAY_FAIL),
                    "!"|"bnot"|"&"=>{},
                    op if celc_parser::list_patterns::is_to_u64_bits(op)=>{},
                    _=>self.effects.add(Effects::MAY_FAIL),
                }
                self.expr(operand);
            }
            Expr::Binary{operator,left,right}=>{
                match operator.as_str(){
                    "="|"+="|"-="|"*="|"/="|"%="=>self.effects.add(Effects::WRITE.union(Effects::MAY_FAIL)),
                    "=="|"!="|"=:="|"=/="|"<"|"<="|">"|">="|"&&"|"||"|"band"|"bor"|"bxor"=>{},
                    _=>self.effects.add(Effects::MAY_FAIL),
                }
                self.expr(left);self.expr(right);
            }
            Expr::Call{callee,arguments}=>{
                if let Some(name)=runtime_primitives::direct_callee(callee){self.calls.insert(name.to_owned());}
                else{self.expr(callee);self.effects.add(Effects::UNKNOWN.union(Effects::MAY_FAIL));}
                for arg in arguments{self.expr(arg);}
            }
            Expr::Field{base,..}=>self.expr(base),
            Expr::Index{base,index}=>{self.effects.add(Effects::MAY_FAIL);self.expr(base);self.expr(index);}
            Expr::Slice{base,start,end}=>{
                self.effects.add(Effects::ALLOCATE.union(Effects::MAY_FAIL));self.expr(base);
                for bound in start.iter().chain(end){self.expr(bound);}
            }
            Expr::Record{fields,..}=>{
                self.effects.add(Effects::ALLOCATE);
                for (_,v) in fields{self.expr(v);}
            }
            Expr::Array(v)|Expr::BinaryLiteral(v)=>{
                self.effects.add(Effects::ALLOCATE.union(Effects::MAY_FAIL));
                for e in v{self.expr(e);}
            }
            Expr::MapLiteral(entries)=>{
                self.effects.add(Effects::ALLOCATE.union(Effects::MAY_FAIL));
                for (k,v) in entries{self.expr(k);self.expr(v);}
            }
            Expr::Comprehension{output,qualifiers}=>{
                self.effects.add(Effects::ALLOCATE.union(Effects::MAY_FAIL));
                for q in qualifiers{
                    match q{
                        Qualifier::Generate{name,iterable}|Qualifier::BinaryGenerate{name,iterable}=>{
                            self.expr(iterable);self.bind(name);
                        }
                        Qualifier::MapGenerate{key,value,iterable}=>{
                            self.expr(iterable);self.bind(key);self.bind(value);
                        }
                        Qualifier::Filter(e)=>self.expr(e),
                    }
                }
                match output{
                    ComprehensionOutput::List(e)=>self.expr(e),
                    ComprehensionOutput::Map{key,value}=>{self.expr(key);self.expr(value);}
                    ComprehensionOutput::Binary(v)=>for e in v{self.expr(e);},
                }
            }
        }
    }
}

fn builtin(name:&str)->Effects{
    match name{
        "Some"|"None"|"Ok"|"Err"=>Effects::ALLOCATE,
        "len"|"str_len"|"str_eq"|"vec_capacity"|"map_has"|"assert"|"throw"|"raise"|celc_parser::RETHROW_INTRINSIC|celc_parser::TRY_CLAUSE_INTRINSIC=>Effects::MAY_FAIL,
        "print"|"print_i64"|"print_u64"|"print_bool"=>Effects::IO.union(Effects::MAY_FAIL),
        n if runtime_primitives::source_effect(n).is_some()=>match runtime_primitives::source_effect(n).unwrap(){
            SourceEffect::ActorSubmission=>Effects::WRITE.union(Effects::IO).union(Effects::MAY_FAIL),
            SourceEffect::Managed=>Effects::SUSPEND.union(Effects::WRITE).union(Effects::IO).union(Effects::MAY_FAIL),
            SourceEffect::Disabled=>Effects::UNKNOWN.union(Effects::MAY_FAIL),
        },
        "clone"|"str_concat"|"str_slice"|"str_clone"|"vec_clone"|"vec_from"|
        "vec_new"|"vec_with_capacity"|"map_new"|"map_get"|"map_at"|"binary_new"|"binary_concat"|"binary_slice"=>
            Effects::ALLOCATE.union(Effects::MAY_FAIL),
        "vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|
        "vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|"map_put"|"map_remove"|
        "map_clear"|"binary_push"|"binary_extend"|"binary_clear"|"str_push"|
        "str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"=>
            Effects::WRITE.union(Effects::ALLOCATE).union(Effects::MAY_FAIL),
        n if celc_parser::value_builtins::ValueBuiltin::from_name(n).is_some()=>
            Effects::ALLOCATE.union(Effects::MAY_FAIL),
        _=>Effects::UNKNOWN.union(Effects::MAY_FAIL),
    }
}

/// Build summaries after source parsing/linked name resolution. Only direct
/// top-level functions form graph edges. A locally bound callable or
/// unresolved target is conservative UNKNOWN, not a proof of purity.
pub(super) fn constructors(program:&Program)->HashSet<String>{
    program.types.iter().filter_map(|decl|match decl{TypeDecl::Enum(e)=>Some(e),_=>None})
        .flat_map(|e|e.variants.iter().map(move |v|format!("{}::{}",e.name,v.name))).collect()
}
fn call_effect(name:&str,constructors:&HashSet<String>)->Effects{
    if constructors.contains(name){Effects::ALLOCATE.union(Effects::MAY_FAIL)}else{builtin(name)}
}
pub fn summarize(program:&Program)->Result<HashMap<String,Effects>,String>{
    celc_parser::ast_budget::validate_program(program).map_err(|e|e.message)?;
    Ok(summarize_checked(program,&constructors(program)))
}
pub(super) fn summarize_checked(program:&Program,constructors:&HashSet<String>)->HashMap<String,Effects>{
    // A name has one graph node, even for ambiguous/invalid declarations.
    // Union all declarations before constructing reverse edges, avoiding a
    // quadratic callers × ambiguous targets expansion.
    let functions=program.items.iter().filter_map(|item|match item{Item::Function(f)=>Some(f),_=>None});
    let mut index:HashMap<&str,usize>=HashMap::new();
    let mut names=Vec::new();
    let mut local_effects:Vec<Effects>=Vec::new();
    let mut outgoing:Vec<HashSet<String>>=Vec::new();
    for f in functions{
        let mut local=Local::default();
        for param in &f.params{local.bind(&param.name);}
        local.body(&f.body);
        if f.is_async{local.effects.add(Effects::SUSPEND);}
        let i=if let Some(&i)=index.get(f.name.as_str()){
            local.effects.add(Effects::UNKNOWN.union(Effects::MAY_FAIL));i
        }else{
            let i=names.len();index.insert(f.name.as_str(),i);names.push(f.name.as_str());
            local_effects.push(Effects::default());outgoing.push(HashSet::new());i
        };
        for call in local.calls{
            if local.bindings.contains(&call){
                local.effects.add(Effects::UNKNOWN.union(Effects::MAY_FAIL));
            }else{outgoing[i].insert(call);}
        }
        local_effects[i].add(local.effects);
    }
    let mut effects=local_effects;
    let mut callers=vec![Vec::new();names.len()];
    let mut outdegree=vec![0usize;names.len()];
    for (i,calls) in outgoing.into_iter().enumerate(){
        for call in calls{
            if let Some(&target)=index.get(call.as_str()){
                callers[target].push(i);outdegree[i]+=1;
            }else{effects[i].add(call_effect(&call,constructors));}
        }
    }
    // Remove acyclic leaves. Remaining nodes can reach a recursive SCC
    // and therefore cannot prove termination, even without a while loop.
    let mut leaves=outdegree.iter().enumerate().filter_map(|(i,&n)|(n==0).then_some(i)).collect::<VecDeque<_>>();
    while let Some(i)=leaves.pop_front(){
        for &caller in &callers[i]{
            outdegree[caller]-=1;
            if outdegree[caller]==0{leaves.push_back(caller);}
        }
    }
    for (i,n) in outdegree.into_iter().enumerate(){
        if n!=0{effects[i].add(Effects::MAY_DIVERGE);}
    }
    let mut work=(0..names.len()).collect::<VecDeque<_>>();
    let mut queued=vec![true;names.len()];
    while let Some(callee)=work.pop_front(){
        queued[callee]=false;
        let callee_effect=effects[callee];
        for &caller in &callers[callee]{
            let combined=effects[caller].union(callee_effect);
            if combined!=effects[caller]{
                effects[caller]=combined;
                if !queued[caller]{queued[caller]=true;work.push_back(caller);}
            }
        }
    }
    names.into_iter().zip(effects).map(|(name,effect)|(name.to_owned(),effect)).collect()
}

pub(super) fn expression_effects(expr:&Expr,params:&[celc_parser::Parameter],summaries:&HashMap<String,Effects>,constructors:&HashSet<String>)->Effects{
    let mut local=Local::default();
    for param in params{local.bind(&param.name);}
    local.expr(expr);
    for call in &local.calls{
        let effect=if local.bindings.contains(call){Effects::UNKNOWN.union(Effects::MAY_FAIL)}
        else{summaries.get(call).copied().unwrap_or_else(||call_effect(call,constructors))};
        local.effects.add(effect);
    }
    local.effects
}

#[cfg(test)]
mod tests{
    use super::*;
    use celc_parser::parse;
    #[test]
    fn graph_propagates_suspension_and_unknown_effects_through_recursion(){
        let p=parse("async leaf(): i64 -> await unresolved_call(). a(flag: bool): i64 -> b(flag). b(flag: bool): i64 -> if flag -> leaf(); _ -> a(flag) end.").unwrap();
        let e=summarize(&p).unwrap();
        assert!(e["a"].contains(Effects::SUSPEND));
        assert!(e["a"].contains(Effects::UNKNOWN));
        assert!(e["a"].contains(Effects::MAY_DIVERGE));
        assert!(!e["a"].is_effect_free_candidate());
    }
    #[test]
    fn straight_line_copy_function_can_be_reorderable(){
        let p=parse("identity(x: i64): i64 -> x. forward(x: i64): i64 -> identity(x).").unwrap();
        let e=summarize(&p).unwrap();
        assert!(e["forward"].is_effect_free_candidate());
    }
}
