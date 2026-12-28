//! Share equivalent terminal cleanup suffixes without changing their order.
//! Handles straight-line Const/Copy scalar operations and CallUnit cleanup sequences,
//! including scalar captured arguments and copy-only Actor return captures.
//! Ownership-sensitive paths retain their original CFG. The caller verifies
//! the rewritten function before installing it.
use std::collections::{BTreeMap,HashMap,HashSet};
use crate::clone_elision::{remap_op_defs,remap_op_operands};
use crate::nested::{BasicBlock,Block,Exit,Function,Op,Reg,defined_register_iter,operand_iter};
use crate::sum_layout::ValueShape;

#[derive(PartialEq,Eq)]
struct Key{
    ops:Vec<Op>,
    kinds:Vec<ValueShape>,
    external_kinds:Vec<ValueShape>,
    returns_value:bool,
    capture_kinds:Option<Vec<ValueShape>>,
    fault_target:Option<Block>,
}
struct Tail{
    block:usize,
    start:usize,
    defs:Vec<Reg>,
    inputs:Vec<Reg>,
    result:Option<Reg>,
    captures:Option<Vec<Reg>>,
}
struct Group{key:Key,tails:Vec<Tail>}

fn candidate(f:&Function,index:usize)->Option<(Key,Tail)>{
    let block=&f.blocks[index];
    let (result,captures)=match block.exit.as_ref()?{
        Exit::Return(r)=>(Some(*r),None),
        Exit::ReturnUnit=>(None,None),
        Exit::ReturnCaptured{reply,values}=>(*reply,Some(values.clone())),
        _=>return None,
    };
    if result.is_some_and(|r|!f.kinds.get(r.0).is_some_and(ValueShape::is_copy_value)){return None;}
    let capture_kinds=match &captures{
        Some(values)=>Some(values.iter().map(|r|f.kinds.get(r.0)
            .filter(|kind|kind.is_copy_value()).cloned()).collect::<Option<Vec<_>>>()?),
        None=>None,
    };
    // Starting at the terminal call, scan a bounded linear suffix. The
    // returned register must already exist before all shared cleanup.
    let mut start=block.operations.len();
    let end=start;
    if !matches!(block.operations.last(),Some(Op::CallUnit{..})){return None;}
    while start>0&&end-start<64{
        let op=&block.operations[start-1];
        if !matches!(op,Op::Const{..}|Op::CallUnit{..}|Op::Unary{..}|Op::Binary{..}|Op::Equal{..}){break;}
        if matches!(op,Op::Unary{..}|Op::Binary{..}|Op::Equal{..})&&operand_iter(op).chain(defined_register_iter(op)).any(|r|!f.kinds.get(r.0).is_some_and(ValueShape::is_copy_value)){break;}
        if defined_register_iter(op).any(|d|Some(d)==result||captures.as_ref().is_some_and(|values|values.contains(&d))){break;}
        start-=1;
    }
    while start<end&&matches!(block.operations[start],Op::Const{..}){
        // Keep unrelated constants in the predecessor. A constant used
        // by a call in the suffix is eligible to move.
        let Op::Const{dest,..}=&block.operations[start]else{unreachable!()};
        if block.operations[start+1..end].iter().any(|op|operand_iter(op).any(|r|r==*dest)){break;}
        start+=1;
    }
    if end-start<2{return None;}
    let suffix=&block.operations[start..end];
    let defs:Vec<Reg>=suffix.iter().flat_map(defined_register_iter).collect();
    let mut map:HashMap<Reg,Reg>=defs.iter().enumerate().map(|(i,r)|(*r,Reg(i))).collect();
    let kinds=defs.iter().map(|r|f.kinds.get(r.0).cloned()).collect::<Option<Vec<_>>>()?;
    let mut inputs=Vec::new();
    let mut external_kinds=Vec::new();
    let mut ops=Vec::with_capacity(suffix.len());
    for op in suffix{
        let mut op=op.clone();
        for arg in operand_iter(&op){
            if let std::collections::hash_map::Entry::Vacant(entry)=map.entry(arg){
                let kind=f.kinds.get(arg.0)?;
                // Ownership-sensitive operands retain their current CFG.
                if !kind.is_copy_value(){return None;}
                let id=Reg(defs.len()+inputs.len());
                entry.insert(id);
                inputs.push(arg);external_kinds.push(kind.clone());
            }
        }
        remap_op_defs(&mut op,&map);remap_op_operands(&mut op,&map);ops.push(op);
    }
    Some((Key{ops,kinds,external_kinds,returns_value:result.is_some(),capture_kinds,fault_target:block.fault_target},
        Tail{block:index,start,defs,inputs,result,captures}))
}

fn merge_input(f:&mut Function,tails:&[Tail],regs:Vec<Reg>,ops:&mut Vec<Op>)->Reg{
    let first=regs[0];
    if regs.iter().all(|r|*r==first){return first;}
    let dest=Reg(f.kinds.len());
    f.kinds.push(f.kinds[first.0].clone());
    ops.push(Op::Phi{dest,sources:tails.iter().zip(regs).map(|(t,r)|(Block(t.block),r)).collect()});
    dest
}
fn remap_exit(exit:&mut Exit,map:&HashMap<Reg,Reg>){
    let r=|v:&mut Reg|{if let Some(n)=map.get(v){*v = *n;}};
    match exit{
        Exit::Return(v)=>r(v),
        Exit::ReturnCaptured{reply,values}=>{if let Some(v)=reply{r(v);}for v in values{r(v);}}
        Exit::Branch{condition,..}=>r(condition),
        Exit::ReturnUnit|Exit::Jump(_)|Exit::Trap=>{},
    }
}
pub(crate) fn share(f:&Function)->Option<Function>{
    if f.blocks.len()<2{return None;}
    let mut buckets:BTreeMap<(String,usize,bool),Vec<Group>>=BTreeMap::new();
    for i in 0..f.blocks.len(){
        let Some((key,tail))=candidate(f,i)else{continue;};
        let Some(Op::CallUnit{name,..})=key.ops.last()else{continue;};
        let bucket=buckets.entry((name.clone(),key.ops.len(),key.returns_value)).or_default();
        if let Some(group)=bucket.iter_mut().find(|g|g.key==key){group.tails.push(tail);}
        else if bucket.len()<64{bucket.push(Group{key,tails:vec![tail]});}
    }
    let groups:Vec<Group>=buckets.into_values().flatten().filter(|g|{
        g.tails.len()>1&&{
            let first=&g.tails[0];
            let capture_phis=first.captures.as_ref().map_or(0,|values|(0..values.len())
                .filter(|&i|g.tails.iter().any(|t|t.captures.as_ref().expect("capture group")[i]!=values[i])).count());
            let phis=(0..first.inputs.len()).filter(|&i|g.tails.iter().any(|t|t.inputs[i]!=first.inputs[i])).count()
                +usize::from(g.tails.iter().any(|t|t.result!=first.result))+capture_phis;
            (g.tails.len()-1)*g.key.ops.len()>phis+1
        }
    }).collect();
    if groups.is_empty(){return None;}
    let mut f=f.clone();
    let aligned=f.locations.len()==f.blocks.len()&&f.locations.iter().zip(&f.blocks).all(|(l,b)|l.len()==b.operations.len());
    let mut removed=HashSet::new();
    for group in groups{
        let Group{key,tails}=group;
        let join=Block(f.blocks.len());
        let mut ops=Vec::new();
        let reply=if key.returns_value{
            Some(merge_input(&mut f,&tails,tails.iter().map(|t|t.result.expect("return")).collect(),&mut ops))
        }else{None};
        let exit=if let Some(kinds)=&key.capture_kinds{
            let values=(0..kinds.len()).map(|i|merge_input(&mut f,&tails,
                tails.iter().map(|t|t.captures.as_ref().expect("capture group")[i]).collect(),&mut ops)).collect();
            Exit::ReturnCaptured{reply,values}
        }else{reply.map_or(Exit::ReturnUnit,Exit::Return)};
        let mut map:HashMap<Reg,Reg>=tails[0].defs.iter().enumerate().map(|(i,r)|(Reg(i),*r)).collect();
        for i in 0..key.external_kinds.len(){
            let merged=merge_input(&mut f,&tails,tails.iter().map(|t|t.inputs[i]).collect(),&mut ops);
            map.insert(Reg(key.kinds.len()+i),merged);
        }
        let mut locations=vec![None;ops.len()];
        if aligned{
            for i in 0..key.ops.len(){
                let first=f.locations[tails[0].block][tails[0].start+i];
                locations.push(if tails.iter().all(|t|f.locations[t.block][t.start+i]==first){first}else{None});
            }
        }
        for mut op in key.ops{
            remap_op_defs(&mut op,&map);remap_op_operands(&mut op,&map);ops.push(op);
        }
        for (i,t) in tails.iter().enumerate(){
            if i!=0{removed.extend(t.defs.iter().copied());}
            f.blocks[t.block].operations.truncate(t.start);
            f.blocks[t.block].exit=Some(Exit::Jump(join));
            if aligned{f.locations[t.block].truncate(t.start);}
        }
        let merged_ft=key.fault_target;
        if let Some(ft)=merged_ft{
            let tail_set:HashSet<Block>=tails.iter().map(|t|Block(t.block)).collect();
            for op in &mut f.blocks[ft.0].operations{
                if let Op::Phi{sources,..}=op{
                    let mut first_val=None;
                    sources.retain(|(pred,val)|{
                        if tail_set.contains(pred){
                            if first_val.is_none(){first_val=Some(*val);}
                            false
                        }else{true}
                    });
                    if let Some(v)=first_val{
                        sources.push((join,v));
                    }
                }
            }
            for t in &tails{
                f.blocks[t.block].fault_target=None;
            }
        }
        f.blocks.push(BasicBlock{operations:ops,exit:Some(exit),fault_target:merged_ft});
        if aligned{f.locations.push(locations);}
    }
    if !aligned{f.locations.clear();}
    // Remove registers belonging only to eliminated duplicate suffixes.
    let mut remap=HashMap::with_capacity(f.kinds.len());
    let mut kinds=Vec::with_capacity(f.kinds.len()-removed.len());
    for (i,kind) in std::mem::take(&mut f.kinds).into_iter().enumerate(){
        if removed.contains(&Reg(i)){continue;}
        remap.insert(Reg(i),Reg(kinds.len()));kinds.push(kind);
    }
    f.kinds=kinds;
    for p in &mut f.parameters{*p=remap[p];}
    for block in &mut f.blocks{
        for op in &mut block.operations{remap_op_defs(op,&remap);remap_op_operands(op,&remap);}
        if let Some(exit)=&mut block.exit{remap_exit(exit,&remap);}
    }
    Some(f)
}
