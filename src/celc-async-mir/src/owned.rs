//! Concrete Owned async values in independently verified ordinary MIR segments.
//!
//! Await statements may occur in lexical blocks, branches and collection/while
//! loops; HIR infers local types before segmentation. Each boundary returns an internal value record containing evaluated
//! arguments followed by current local snapshots. This is a process-local VM
//! frame protocol, not the scalar/native continuation ABI or a pointer codec.
//! The first profile limits each boundary record to the ordinary 256-byte
//! nominal layout and 64 fields. Concrete synchronous helpers have explicit
//! call frames; print is captured. Conditional/loop edges preserve lexical scope
//! and carry only live values. Direct awaited conditions/iterables are normalized
//! by the shared CFG, including arithmetic and named-call argument awaits.
//! Match dispatch carries a typed selected-arm packet. Ordered aggregate and
//! access expressions normalize to locals; ? returns from the source function
//! before carrier lowering. Suspending comprehensions expand to lexical loops;
//! named function values use typed dispatch before implicit effect inference.
use std::collections::{HashMap,HashSet,BTreeMap,VecDeque};
use std::sync::Arc;
use celc_parser::{self as ast,Expr,Statement,Item,Type,TypeDecl,Parameter,Program};
use celc_mir::nested::{self,Function,Op};
use celc_mir::sum_layout::ValueShape;
use super::{Error,Result,fail};
#[path="owned_control.rs"]
mod control_lower;
#[path="owned_table_points.rs"]
mod table_points;
pub use table_points::{inline_packet4_callee, inline_proc_callee, is_suspending_proc_callee, table_point, table_point_callee, TablePoint};

const PREFIX:&str="__cel_owned_async_";
pub fn is_print(name:&str)->bool{matches!(name,"print"|"print_i64"|"print_u64"|"print_bool")}
/// Matched on every emitted `send` in the VM hot path, so it stays a bounded
/// byte scan: no substring search allocation and no integer parse.
pub fn is_direct_send(name:&str)->bool{
 is_direct_local_suffix(name,b"_send_")
}
pub fn is_direct_call(name:&str)->bool{
 is_direct_local_suffix(name,b"_call_")
}
pub fn is_direct_request(name:&str)->bool{
 is_direct_local_suffix(name,b"_request_")
}
pub fn is_direct_receive(name:&str)->bool{
 is_direct_local_suffix(name,b"_receive_")
}
pub fn is_direct_local_op(name:&str)->bool{
 is_direct_send(name)||is_direct_call(name)||is_direct_request(name)||is_direct_receive(name)
}
fn is_direct_local_suffix(name:&str,tag:&[u8])->bool{
 const PREFIX:&str="__cel_local_op_";
 let Some(rest)=name.strip_prefix(PREFIX) else{return false;};
 let bytes=rest.as_bytes();
 let mut at=bytes.len();
 while at>=tag.len(){
  if &bytes[at-tag.len()..at]==tag{break;}
  at-=1;
 }
 if at<tag.len(){return false;}
 let digits=&bytes[at..];
 !digits.is_empty()&&digits.len()<=10&&digits.iter().all(u8::is_ascii_digit)
}
pub fn is_host_intrinsic(name:&str)->bool{is_print(name)||name==nested::STACKTRACE||name==nested::CODE_APPLY||nested::exc_intrinsic_signature(name).is_some()}
/// Closed async call graph. Source async bodies run internally unless the
/// embedding explicitly designates their names as external effect intents.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct OwnedProgram{entry:String,functions:BTreeMap<String,Arc<OwnedPlan>>}
impl OwnedProgram{
 pub fn entry(&self)->&OwnedPlan{&self.functions[&self.entry]}
 pub fn functions(&self)->&BTreeMap<String,Arc<OwnedPlan>>{&self.functions}
 pub fn verify(&self)->Result<()>{
  if self.functions.is_empty()||!self.functions.contains_key(&self.entry){return fail("async program needs an entry function");}
  let mut segments=0usize;let mut operations=0usize;
  for (name,plan) in &self.functions{
   if name!=plan.name(){return fail("async program name mismatch");}plan.verify()?;
   segments=segments.checked_add(plan.segments().len()).ok_or_else(||Error("async segment count overflow".into()))?;
   for function in plan.segments().iter().map(|segment|&segment.function).chain(plan.helpers()){
    for block in &function.blocks{operations=operations.checked_add(block.operations.len()+1).ok_or_else(||Error("async operation count overflow".into()))?;}
   }
   for segment in plan.segments(){
    if let SegmentExit::Await{callee,arguments,result,..}=&segment.exit{
     if let Some(target)=self.functions.get(callee){
      if target.parameters()!=arguments||target.result()!=result.as_deref(){return fail("async call signature differs from target plan");}
     }
    }
   }
  }
  let _=(segments,operations);
  if celc_mir::borrow_shadow::shadow_enabled(){
   let report=check_program_shadow(self);
   celc_mir::borrow_shadow::emit_shadow_report_if_enabled("async-owned",&report);
  }
  Ok(())
 }
}
pub fn lower_program(program:&Program,entry:&str)->Result<OwnedProgram>{lower_program_external(program,entry,&[])}
/// Lower point table operations as synchronous calls for a managed Actor host.
pub fn lower_managed_program(program:&Program,entry:&str)->Result<OwnedProgram>{
 lower_program_impl(program,entry,&[],true,false)
}
/// Lower point table, Packet4, and C1M process operations as inline host calls for `proc_engine`.
pub fn lower_managed_proc_program(program:&Program,entry:&str)->Result<OwnedProgram>{
 lower_program_impl(program,entry,&[],true,true)
}
pub fn lower_program_external(program:&Program,entry:&str,external:&[&str])->Result<OwnedProgram>{
 lower_program_impl(program,entry,external,false,false)
}
fn lower_program_impl(program:&Program,entry:&str,external:&[&str],managed:bool,allow_proc_inline:bool)->Result<OwnedProgram>{
 let specialized=(program.items.iter().any(|item|matches!(item,Item::Function(function) if !function.type_params.is_empty()))||celc_mir::monomorphize::nominal::needed(program))
  .then(||celc_mir::monomorphize::specialize(program).map_err(|error|Error(error.0))).transpose()?;
 let program=specialized.as_ref().unwrap_or(program);
 let source=program.items.iter().filter_map(|item|match item{Item::Function(function)=>Some((function.name.as_str(),function)),_=>None}).collect::<HashMap<_,_>>();
 let external=external.iter().copied().collect::<HashSet<_>>();
 for name in &external{
  if *name==entry||crate::builtins::is_builtin(name)||!source.get(name).is_some_and(|function|function.is_async){return fail("external async names must name declared non-entry async functions");}
 }
 let builtin_program=prepare_owned_program(program)?;
 let fn_map=builtin_program.items.iter().filter_map(|item|if let Item::Function(f)=item{Some((f.name.as_str(),f))}else{None}).collect::<HashMap<_,_>>();
 if fn_map.keys().any(|name|name.starts_with(PREFIX)){return fail("reserved Owned async function prefix");}
 let mut queue=VecDeque::from([entry.to_owned()]);let mut selected=HashSet::from([entry.to_owned()]);let mut functions=BTreeMap::new();
 while let Some(name)=queue.pop_front(){
  let plan=lower_prepared_function(&builtin_program,&fn_map,&name,managed,allow_proc_inline)?;
  for segment in plan.segments(){
   if let SegmentExit::Await{callee,..}=&segment.exit{
    if crate::builtins::is_builtin(callee)||crate::builtins::is_local_actor(callee)||crate::builtins::is_proc_intrinsic(callee)||external.contains(callee.as_str()){continue;}
    if !source.get(callee.as_str()).is_some_and(|function|function.is_async){return fail("internal await must target a concrete async function");}
    if selected.insert(callee.clone()){
     queue.push_back(callee.clone());
    }
   }
  }
  functions.insert(name,Arc::new(plan));
 }
 let program=OwnedProgram{entry:entry.into(),functions};program.verify()?;Ok(program)
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum SegmentExit{
 Match{targets:Vec<usize>},
 Await{callee:String,arguments:Vec<ValueShape>,result:Option<Arc<ValueShape>>,
  carry:Vec<ValueShape>,bind_result:bool,next:usize,
  normal_slots:Option<Vec<usize>>,fault:Option<crate::control::AwaitFault>},
 Jump{next:usize,carry:Vec<ValueShape>},
 Branch{yes:crate::control::Edge,no:crate::control::Edge,carry:Vec<ValueShape>},
 Complete,
}
#[derive(Clone,Debug,Eq)]
pub struct Segment{pub function:Function,pub exit:SegmentExit,pub await_loc:Option<nested::SourceLoc>}
impl PartialEq for Segment{
 fn eq(&self,other:&Self)->bool{self.function==other.function&&self.exit==other.exit}
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct OwnedPlan{
 name:String,parameters:Vec<ValueShape>,result:Option<ValueShape>,segments:Vec<Segment>,
 helpers:Vec<Function>,
}
impl OwnedPlan{
 pub fn name(&self)->&str{&self.name}
 pub fn parameters(&self)->&[ValueShape]{&self.parameters}
 pub fn result(&self)->Option<&ValueShape>{self.result.as_ref()}
 pub fn segments(&self)->&[Segment]{&self.segments}
 pub fn helpers(&self)->&[Function]{&self.helpers}
 pub fn verify(&self)->Result<()>{
  if self.segments.is_empty()||self.segments.len()>crate::control::MAX_SEGMENTS{return fail(format!("Owned async needs 1..={} segments",crate::control::MAX_SEGMENTS));}
  if self.segments[0].function.signature.parameters!=self.parameters{return fail("Owned async entry signature mismatch");}
  let reserved=nested::cached_intrinsic_signatures();
  let mut helper_sigs:HashMap<&str,&nested::Signature>=HashMap::with_capacity(self.helpers.len());
  for helper in &self.helpers{
   if helper.recoverable||!helper.captures.is_empty()||reserved.contains_key(&helper.name)||helper_sigs.insert(helper.name.as_str(),&helper.signature).is_some(){
    return fail("invalid/duplicate ordinary async helper");
   }
  }
  for helper in &self.helpers{
   nested::verify_with(helper,|name|helper_sigs.get(name).copied().or_else(||reserved.get(name))).map_err(|e|Error(e.0))?;
   if helper.blocks.iter().flat_map(|block|&block.operations).any(|operation|
    matches!(operation,Op::Call{name,..}|Op::CallUnit{name,..} if !is_host_intrinsic(name)&&!celc_mir::codecs::is_builtin(name)&&!celc_mir::const_table::is_const_table(name)&&!helper_sigs.contains_key(name.as_str()))){
    return fail("async calls must target concrete ordinary helpers");
   }
  }
  for segment in &self.segments{
   let function=&segment.function;
   if reserved.contains_key(&function.name)||helper_sigs.contains_key(function.name.as_str()){return fail("async helper/segment name collision");}
   nested::verify_with(function,|name|if name==function.name{Some(&function.signature)}else{helper_sigs.get(name).copied().or_else(||reserved.get(name))}).map_err(|e|Error(e.0))?;
   if function.recoverable||!function.captures.is_empty(){
    return fail("Owned async segment cannot use Actor captures");
   }
   if function.blocks.iter().flat_map(|block|&block.operations).any(|operation|
    matches!(operation,Op::Call{name,..}|Op::CallUnit{name,..} if !is_host_intrinsic(name)&&!celc_mir::codecs::is_builtin(name)&&!celc_mir::const_table::is_const_table(name)&&!helper_sigs.contains_key(name.as_str()))){
    return fail("async calls must target concrete ordinary helpers");
   }
   match &segment.exit{
    SegmentExit::Match{targets}=>crate::control::matching::verify(function.signature.result.as_ref(),targets,|target|self.segments.get(target).map(|segment|segment.function.signature.parameters.as_slice()))?,
    SegmentExit::Complete=>{
     if function.signature.result!=self.result{return fail("Owned async completion signature mismatch");}
    }
    SegmentExit::Await{arguments,result,carry,bind_result,next,normal_slots,fault,..}=>{
     if *bind_result&&result.is_none(){return fail("awaiting a void call cannot initialize a local");}
     let expected=arguments.iter().chain(carry).collect::<Vec<_>>();
     let Some(ValueShape::Struct{fields,..})=&function.signature.result else{return fail("Owned async boundary requires an internal record");};
     if expected.is_empty(){
      if fields.len()!=1||fields[0].1!=ValueShape::Bool{return fail("invalid empty Owned async boundary");}
     }else if fields.len()!=expected.len()||fields.iter().zip(expected).any(|((_,actual),expected)|actual!=expected){
      return fail("Owned async boundary field types mismatch");
     }
     let mut next_types=if let Some(slots)=normal_slots{
      let target=self.segments.get(*next).ok_or_else(||Error("Owned async resume target out of range".into()))?;
      let base_len=target.function.signature.parameters.len().saturating_sub(usize::from(*bind_result));
      let edge=crate::control::Edge{target:*next,slots:slots.clone()};
      crate::control::verify_edge(&edge,carry,&target.function.signature.parameters[..base_len])?;
      target.function.signature.parameters[..base_len].to_vec()
     }else{
      carry.clone()
     };
     if *bind_result{next_types.push(result.as_deref().unwrap().clone());}
     if self.segments.get(*next).map(|s|&s.function.signature.parameters)!=Some(&next_types){return fail("Owned async resume signature mismatch");}
     if let Some(f)=fault{
      let target=self.segments.get(f.target).ok_or_else(||Error("Owned async fault target out of range".into()))?;
      let extra=if f.has_trace{3}else{2};
      let params=&target.function.signature.parameters;
      if params.len()<extra{return fail("Owned async fault target missing exception parameters");}
      let base_len=params.len()-extra;
      let edge=crate::control::Edge{target:f.target,slots:f.slots.clone()};
      crate::control::verify_edge(&edge,carry,&params[..base_len])?;
      if params[base_len]!=ValueShape::Atom||params[base_len+1]!=ValueShape::Atom{
       return fail("Owned async fault target requires (atom, atom) class/reason");
      }
      if f.has_trace&&params[base_len+2]!=ValueShape::HeapText{
       return fail("Owned async fault target requires String stacktrace");
      }
     }
    }
    SegmentExit::Jump{next,carry}=>{
     verify_boundary(function,carry)?;
     if self.segments.get(*next).map(|s|&s.function.signature.parameters)!=Some(carry){return fail("Owned async jump signature mismatch");}
    }
    SegmentExit::Branch{yes,no,carry}=>{
     let mut expected=vec![ValueShape::Bool];expected.extend(carry.iter().cloned());verify_boundary(function,&expected)?;
     for edge in [yes,no]{
      let target=self.segments.get(edge.target).ok_or_else(||Error("Owned async branch target out of range".into()))?;
      crate::control::verify_edge(edge,carry,&target.function.signature.parameters)?;
     }
    }
   }
  }
  Ok(())
 }
}
fn verify_boundary(function:&Function,expected:&[ValueShape])->Result<()>{
 let Some(ValueShape::Struct{fields,..})=&function.signature.result else{return fail("Owned async control boundary requires a record");};
 if expected.is_empty(){
  if fields.len()!=1||fields[0].1!=ValueShape::Bool{return fail("invalid empty Owned async boundary");}
 }else if fields.len()!=expected.len()||fields.iter().zip(expected).any(|((_,actual),expected)|actual!=expected){return fail("Owned async control boundary field types mismatch");}
 Ok(())
}
fn shape(ty:&Type,types:&[TypeDecl])->Result<ValueShape>{
 ValueShape::parse_with_defs(ty,types).map_err(|e|Error(e.0))
}
fn bare(expr:&Expr)->&Expr{if let Expr::Group(inner)=expr{bare(inner)}else{expr}}
fn await_call(expr:&Expr)->Result<Option<(String,Vec<Expr>)>>{
 let Expr::Unary{operator,operand}=bare(expr) else{return Ok(None);};
 if operator!="await"{return Ok(None);}
 let Expr::Call{callee,arguments}=bare(operand) else{return fail("Owned await requires a named call");};
 let Expr::Variable(name)=bare(callee) else{return fail("Owned await requires a named call");};
 if arguments.iter().any(has_await){return fail("nested await is not supported by Owned frames");}
 Ok(Some((name.clone(),arguments.clone())))
}
fn has_await(expr:&Expr)->bool{
 match expr{
  Expr::Case{..}|Expr::Try(_)=>crate::control::has_await(expr),
  Expr::Unary{operator,operand}=>operator=="await"||has_await(operand),
  Expr::Group(value)|Expr::Field{base:value,..}=>has_await(value),
  Expr::Binary{left,right,..}=>has_await(left)||has_await(right),
  Expr::Call{callee,arguments}=>has_await(callee)||arguments.iter().any(has_await),
  Expr::Record{fields,..}=>fields.iter().any(|(_,value)|has_await(value)),
  Expr::Array(values)=>values.iter().any(has_await),
  Expr::Index{base,index}=>has_await(base)||has_await(index),
  Expr::Slice{base,start,end}=>has_await(base)||start.iter().chain(end).any(|value|has_await(value)),
  Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>
   ast::comprehension::children(expr).into_iter().any(has_await),
  _=>false,
 }
}
fn statement_has_await(statement:&Statement)->bool{
 match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>has_await(value),
  Statement::Return(value)=>value.as_ref().is_some_and(has_await),
  Statement::Block(body)=>body.iter().any(statement_has_await),
  Statement::If{condition,then_body,else_body}=>has_await(condition)||then_body.iter().chain(else_body).any(statement_has_await),
  Statement::While{condition,body}=>has_await(condition)||body.iter().any(statement_has_await),
  Statement::For{iterable,body,..}=>has_await(iterable)||body.iter().any(statement_has_await),
  Statement::Match{scrutinee,arms}=>has_await(scrutinee)||arms.iter().any(|arm|arm.body.iter().any(statement_has_await)),
  Statement::Break|Statement::Continue=>false,
 }
}
fn has_return(statement:&Statement)->bool{crate::control::returns(statement)}
fn verify_segment_calls(function:&Function,helpers:&[ast::Function])->Result<()>{
 if function.blocks.iter().any(|block|block.operations.iter().any(|op|
  matches!(op,Op::Call{name,..}|Op::CallUnit{name,..} if !is_host_intrinsic(name)&&!celc_mir::codecs::is_builtin(name)&&!celc_mir::const_table::is_const_table(name)&&!helpers.iter().any(|helper|&helper.name==name)))){
  return fail("async calls must target concrete ordinary helpers or captured print");
 }
 Ok(())
}
fn compile_segment(types:Vec<TypeDecl>,params:Vec<Parameter>,output:Option<Type>,body:Vec<Statement>,index:usize,helpers:&[ast::Function],segment_spans:Option<ast::FunctionSpans>)->Result<Function>{
 let function=ast::Function{name:format!("{PREFIX}segment{index}"),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
  is_async:false,public:false,message_id:None,params,output,body};
 let name=function.name.clone();let mut items=vec![Item::Function(function)];
 items.extend(helpers.iter().cloned().map(Item::Function));
 let mut spans=HashMap::new();
 if let Some(s)=segment_spans{spans.insert(name.clone(),s);}
 let program=Program{aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(),module:None,imports:Vec::new(),types,items,spans};
 let lowered=nested::lower(&program).map_err(|error|Error(format!("Owned async segment {index}: {}",error.0)))?;
 let function=lowered.into_iter().find(|function|function.name==name).ok_or_else(||Error("missing Owned async segment".into()))?;
 verify_segment_calls(&function,helpers)?;
 Ok(function)
}
pub(super) fn compile_segments(
 types:Vec<TypeDecl>,
 seg_fns:Vec<ast::Function>,
 helpers:&[ast::Function],
 source_spans:Option<&ast::FunctionSpans>,
 helper_spans:&HashMap<String,ast::FunctionSpans>,
)->Result<(Vec<Function>,Vec<Function>)>{
 let seg_names:Vec<String>=seg_fns.iter().map(|f|f.name.clone()).collect();
 let helper_names:Vec<&str>=helpers.iter().map(|h|h.name.as_str()).collect();
 let mut spans=HashMap::with_capacity(seg_names.len()+helpers.len());
 for h in helpers{
  if let Some(s)=helper_spans.get(&h.name){spans.insert(h.name.clone(),s.clone());}
 }
 if let Some(s)=source_spans{
  for name in &seg_names{spans.insert(name.clone(),s.clone());}
 }
 let mut items=Vec::with_capacity(seg_fns.len()+helpers.len());
 items.extend(seg_fns.iter().cloned().map(Item::Function));
 items.extend(helpers.iter().cloned().map(Item::Function));
 let program=Program{aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(),module:None,imports:Vec::new(),types:types.clone(),items,spans};
 let lowered=match nested::lower(&program){
  Ok(lowered)=>lowered,
  Err(_)=>{
   // Fall back to per-segment lowering on error to preserve exact segment diagnostics.
   for (index,f) in seg_fns.into_iter().enumerate(){
    compile_segment(types.clone(),f.params,f.output,f.body,index,helpers,source_spans.cloned())?;
   }
   let helper_prog=Program{aliases:Vec::new(),traits:Vec::new(),impls:Vec::new(),module:None,imports:Vec::new(),types,
    items:helpers.iter().cloned().map(Item::Function).collect(),spans:helper_spans.clone()};
   nested::lower(&helper_prog).map_err(|error|Error(error.0))?;
   return fail("Owned async batch lowering failed");
  }
 };
 let mut by_name:HashMap<String,Function>=lowered.into_iter().map(|f|(f.name.clone(),f)).collect();
 let mut seg_mir=Vec::with_capacity(seg_names.len());
 for name in seg_names{
  let function=by_name.remove(&name).ok_or_else(||Error("missing Owned async segment".into()))?;
  verify_segment_calls(&function,helpers)?;
  seg_mir.push(function);
 }
 let mut helper_mir=Vec::with_capacity(helper_names.len());
 for name in helper_names{
  if let Some(function)=by_name.remove(name){helper_mir.push(function);}
 }
 Ok((seg_mir,helper_mir))
}
/// Lower an already concrete program. Await callees must have declared exact
/// signatures; the host receives an intent and supplies the typed reply. This
/// function never invokes a callee or automatically retries an effect.
pub fn lower(program:&Program,function:&str)->Result<OwnedPlan>{
 if crate::builtins::is_builtin(function)||crate::builtins::is_local_actor(function)||crate::builtins::is_proc_intrinsic(function){return fail("compiler-owned async operation must be awaited through an effect driver");}
 let builtin_program=prepare_owned_program(program)?;
 let functions=builtin_program.items.iter().filter_map(|item|if let Item::Function(f)=item{Some((f.name.as_str(),f))}else{None}).collect::<HashMap<_,_>>();
 if functions.keys().any(|name|name.starts_with(PREFIX)){return fail("reserved Owned async function prefix");}
 lower_prepared_function(&builtin_program,&functions,function,false,false)
}
fn prepare_owned_program(program:&Program)->Result<Program>{
 let builtin_program=crate::builtins::inject(program)?;
 if !builtin_program.imports.is_empty(){return fail("link Owned async project imports before lowering");}
 let mut diagnostics=celc_hir::check_owned_async_vm(&builtin_program).into_iter().map(|e|e.message).collect::<Vec<_>>();
 diagnostics.extend(celc_effects::check_owned_async_vm(&builtin_program).into_iter().map(|e|e.message));
 diagnostics.extend(celc_ownership::check(&builtin_program).into_iter().map(|e|e.message));
 if !diagnostics.is_empty(){return fail(diagnostics.join("; "));}
 Ok(builtin_program)
}
fn lower_prepared_function(program:&Program,functions:&HashMap<&str,&ast::Function>,function:&str,managed:bool,allow_proc_inline:bool)->Result<OwnedPlan>{
 if crate::builtins::is_builtin(function)||crate::builtins::is_local_actor(function)||crate::builtins::is_proc_intrinsic(function){return fail("compiler-owned async operation must be awaited through an effect driver");}
 let source=functions.get(function).copied().ok_or_else(||Error(format!("unknown Owned async function {function}")))?;
 if !source.is_async||!source.type_params.is_empty(){return fail("Owned async requires a concrete async function");}
 let inferred=celc_hir::infer_async_locals(program,function)
  .map_err(|errors|Error(errors.into_iter().map(|error|error.message).collect::<Vec<_>>().join("; ")))?;
 // Preserve validation on the source CFG, including reserved identifiers and
 // await budgets. A legal plan still runs if ordinary MIR cannot represent a region.
 let canonical=lower_validated(program,&inferred,functions,false)?;
 if managed && canonical.segments.iter().any(|seg|matches!(&seg.exit,SegmentExit::Await{..})) {
  if let Some(rewritten)=table_points::rewrite(program,&inferred,allow_proc_inline) {
   if let Some(source)=rewritten.items.iter().find_map(|item|match item{
    Item::Function(f) if f.name==function=>Some(f),_=>None,
   }){
    if let Ok(inline)=lower_validated(&rewritten,source,functions,true){return Ok(inline);}
   }
  }
 }
 Ok(canonical)
}
fn lower_validated(program:&Program,source:&ast::Function,functions:&HashMap<&str,&ast::Function>,inline:bool)->Result<OwnedPlan>{
 if program.types.iter().any(|definition|match definition{TypeDecl::Struct(d)=>d.name.starts_with(PREFIX),TypeDecl::Enum(d)=>d.name.starts_with(PREFIX)}){
  return fail("reserved Owned async frame type prefix");
 }
 let parameters=source.params.iter().map(|p|shape(&p.ty,&program.types)).collect::<Result<Vec<_>>>()?;
 let result=source.output.as_ref().map(|ty|shape(ty,&program.types)).transpose()?;
 let helpers=celc_mir::helpers::reachable(program,std::slice::from_ref(source)).map_err(|error|Error(error.message))?;
 if inline && !source.body.iter().any(crate::control::statement_await) {
  // All exits, including '?' and returns inside loops, now have the source result ABI.
  // Ordinary MIR can preserve the complete loop and perform its normal fuel checks.
  let seg_fn=ast::Function{name:format!("{PREFIX}segment0"),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
   is_async:false,public:false,message_id:None,params:source.params.clone(),output:source.output.clone(),body:source.body.clone()};
  if let Ok((mut segs,helper_mir))=compile_segments(program.types.clone(),vec![seg_fn],&helpers,program.spans.get(&source.name),&program.spans){
   let function=segs.pop().unwrap();
   let plan=OwnedPlan{name:source.name.clone(),parameters,result,
    segments:vec![Segment{function,exit:SegmentExit::Complete,await_loc:None}],helpers:helper_mir};
   plan.verify()?;return Ok(plan);
  }
 }
 if crate::control::needed(source){return control_lower::lower(program,source,parameters,result,&helpers,inline);}
 let source_spans=program.spans.get(&source.name).cloned();
 let mut await_calls:HashMap<String,VecDeque<nested::SourceLoc>>=HashMap::new();
 if let Some(s)=&source_spans{for (callee,loc) in &s.calls{await_calls.entry(callee.clone()).or_default().push_back(*loc);}}
 let mut names=source.params.iter().map(|p|p.name.clone()).collect::<HashSet<_>>();
 let mut visible=source.params.clone();let mut params=visible.clone();let mut body=Vec::new();
 let mut all_types=program.types.clone();
 let mut seg_fns=Vec::new();
 let mut seg_meta=Vec::new();
 for statement in &source.body{
  let (call,binding,return_await)=match statement{
   Statement::Let{name,ty,value}=>{
    let call=await_call(value)?;
    let declared=ty.clone().ok_or_else(||Error("Owned async local type was not inferred".into()))?;
    (call,Some(Parameter{name:name.clone(),ty:declared}),false)
   }
   Statement::Expr(value)=>(await_call(value)?,None,false),
   Statement::Return(Some(value))=>{
    let call=await_call(value)?;
    let binding=if call.is_some(){source.output.clone().map(|ty|Parameter{name:format!("{PREFIX}reply"),ty})}else{None};
    (call,binding,true)
   }
   _=>(None,None,false),
  };
  let Some((callee,args))=call else{
   if statement_has_await(statement){return fail("Owned await is only allowed as a top-level let, expression or return");}
   if let Statement::Let{name,ty:Some(ty),..}=statement{
    if name!="_"{if !names.insert(name.clone()){return fail("Owned async local shadows an existing binding");}visible.push(Parameter{name:name.clone(),ty:ty.clone()});}
   }
   body.push(statement.clone());continue;
  };
  if body.iter().any(has_return){return fail("early return before a later await is not supported by Owned frames");}
  let target=functions.get(callee.as_str()).copied().ok_or_else(||Error(format!("Owned await needs a declared signature for {callee}")))?;
  if !target.type_params.is_empty()||target.params.len()!=args.len(){return fail("Owned await requires a concrete matching callee signature");}
  let awaited=target.output.as_ref().map(|ty|shape(ty,&program.types)).transpose()?;
  if let Some(binding)=&binding{
   if awaited.as_ref()!=Some(&shape(&binding.ty,&program.types)?){return fail("Owned await result annotation differs from declared callee result");}
   if binding.name!="_"&&!names.insert(binding.name.clone()){return fail("Owned async await local shadows an existing binding");}
  }else if return_await&&source.output.is_some(){return fail("Owned return await result must match the function result");}
  let mut fields=Vec::new();let mut values=Vec::new();
  for (index,(arg,param)) in args.iter().zip(&target.params).enumerate(){
   let name=format!("arg{index}");fields.push(Parameter{name:name.clone(),ty:param.ty.clone()});values.push((name,arg.clone()));
  }
  for (index,param) in visible.iter().enumerate(){
   let name=format!("slot{index}");fields.push(Parameter{name:name.clone(),ty:param.ty.clone()});values.push((name,Expr::Variable(param.name.clone())));
  }
  if fields.is_empty(){fields.push(Parameter{name:"unit".into(),ty:Type{name:"bool".into(),arguments:Vec::new()}});values.push(("unit".into(),Expr::Boolean(false)));}
  let seg_index=seg_fns.len();
  let frame_name=format!("{PREFIX}frame{seg_index}");
  all_types.push(TypeDecl::Struct(ast::StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:frame_name.clone(),fields,public:false}));
  let frame_ty=Type{name:frame_name.clone(),arguments:Vec::new()};
  shape(&frame_ty,&all_types).map_err(|e|Error(format!("Owned async boundary layout failed: {}",e.0)))?;
  body.push(Statement::Return(Some(Expr::Record{name:frame_name,fields:values})));
  seg_fns.push(ast::Function{name:format!("{PREFIX}segment{seg_index}"),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
   is_async:false,public:false,message_id:None,params,output:Some(frame_ty),body:std::mem::take(&mut body)});
  let arguments=target.params.iter().map(|p|shape(&p.ty,&program.types)).collect::<Result<Vec<_>>>()?;
  let carry=visible.iter().map(|p|shape(&p.ty,&program.types)).collect::<Result<Vec<_>>>()?;
  let bind_result=binding.as_ref().is_some_and(|binding|binding.name!="_");
  let next=seg_index+1;
  let await_loc=await_calls.get_mut(&callee).and_then(VecDeque::pop_front);
  seg_meta.push((SegmentExit::Await{callee,arguments,result:awaited.map(Arc::new),carry,bind_result,next,normal_slots:None,fault:None},await_loc));
  if let Some(binding)=binding.filter(|binding|binding.name!="_"){visible.push(binding);}
  params=visible.clone();
  if return_await{
   body.push(Statement::Return(source.output.as_ref().map(|_|Expr::Variable(format!("{PREFIX}reply")))));
  }
 }
 let final_index=seg_fns.len();
 seg_fns.push(ast::Function{name:format!("{PREFIX}segment{final_index}"),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
  is_async:false,public:false,message_id:None,params,output:source.output.clone(),body});
 seg_meta.push((SegmentExit::Complete,None));
 let (seg_mir,helper_mir)=compile_segments(all_types,seg_fns,&helpers,source_spans.as_ref(),&program.spans)?;
 let segments=seg_mir.into_iter().zip(seg_meta).map(|(function,(exit,await_loc))|Segment{function,exit,await_loc}).collect();
 let plan=OwnedPlan{name:source.name.clone(),parameters,result,segments,helpers:helper_mir};plan.verify()?;Ok(plan)
}

#[cfg(test)]
mod tests {
 use super::*;

 #[test]
 fn async_match_packets_reject_forged_targets_and_payload_signatures(){
  let source=ast::parse("async entry(value:Option<i64>):i64 -> case value of Some(item) -> begin await std::time::sleep_ms(0),return item end; None -> begin return 0 end end.").unwrap();
  let plan=lower_program(&source,"entry").unwrap().entry().clone();let mut bad=plan.clone();
  let segment=bad.segments.iter_mut().find(|segment|matches!(segment.exit,SegmentExit::Match{..})).unwrap();
  let SegmentExit::Match{targets}=&mut segment.exit else{unreachable!()};targets[0]=usize::MAX;assert!(bad.verify().is_err());
  let mut bad=plan;let segment=bad.segments.iter_mut().find(|segment|matches!(segment.exit,SegmentExit::Match{..})).unwrap();
  let Some(ValueShape::Enum{variants,..})=&mut segment.function.signature.result else{unreachable!()};variants.pop();assert!(bad.verify().is_err());
 }
 #[test]
 fn inferred_locals_preserve_owned_frame_layout_and_call_graph() {
  let source=r#"
   struct Item { text:String }
   async next(value:u64):u64 -> value+1 .
   async entry(value:u64):String ->
    item=Item{text:"kept"},
    result=await next(value),
    message=str_concat(item.text,"!"),
    await std::time::sleep_ms(result),
    return message
   .
  "#;
  let explicit=source.replace("item=","item:Item=")
   .replace("result=","result:u64=").replace("message=","message:String=");
  let inferred=lower_program(&ast::parse(source).unwrap(),"entry").unwrap();
  assert_eq!(inferred,lower_program(&ast::parse(&explicit).unwrap(),"entry").unwrap());
  inferred.verify().unwrap();
 }

 #[test]
 fn control_verifier_rejects_corrupted_targets_and_projections(){
  let ast=ast::parse("async entry(flag:bool,value:i64):i64 -> if flag -> begin await std::time::sleep_ms(0) end end, while value<4{await std::time::sleep_ms(0),value+=1},return value.").unwrap();
  let valid=lower(&ast,"entry").unwrap();
  let mut bad=valid.clone();
  let branch=bad.segments.iter_mut().find(|segment|matches!(segment.exit,SegmentExit::Branch{..})).unwrap();
  let SegmentExit::Branch{yes,..}=&mut branch.exit else{panic!()};yes.target=usize::MAX;
  assert!(bad.verify().is_err());
  let mut bad=valid.clone();
  let branch=bad.segments.iter_mut().find(|segment|matches!(segment.exit,SegmentExit::Branch{..})).unwrap();
  let SegmentExit::Branch{yes,..}=&mut branch.exit else{panic!()};yes.slots.push(usize::MAX);
  assert!(bad.verify().is_err());
  let mut bad=valid;
  let await_=bad.segments.iter_mut().find(|segment|matches!(segment.exit,SegmentExit::Await{..})).unwrap();
  let SegmentExit::Await{next,..}=&mut await_.exit else{panic!()};*next=usize::MAX;
  assert!(bad.verify().is_err());
 }
 #[test]
 fn inference_does_not_bypass_annotation_ownership_or_await_guards() {
  for source in [
   "async get():i64 -> 1. async entry():i64 -> value:bool=await get(),return 1.",
   "async get():String -> \"x\". async entry():String -> value=await get(),moved=value,return value.",
   "async get():bool -> true. async entry():i64 -> value=1+await get(),return value.",
   "async entry() -> value=None(),await std::time::sleep_ms(0).",
  ]{
   assert!(lower_program(&ast::parse(source).unwrap(),"entry").is_err(),"{source}");
  }
 }
}

/// Shadow-check a single async `OwnedPlan`: runs Typed MIR move/region checks
/// on every segment and helper function, and verifies that no borrow-shaped
/// value enters an `await` call (`BorrowIntoAwait`) or is carried across an
/// `await` suspension boundary (`BorrowAcrossSuspend`).
pub fn check_plan_shadow(plan: &OwnedPlan) -> celc_mir::borrow_shadow::ShadowReport {
 use celc_mir::borrow_shadow::{
  check_functions, is_borrow_shape, BorrowDiagnostic, BorrowDiagnosticKind,
 };
 let all_fns: Vec<nested::Function> = plan
  .segments()
  .iter()
  .map(|s| s.function.clone())
  .chain(plan.helpers().iter().cloned())
  .collect();
 let mut report = check_functions(&all_fns);
 for (seg_idx, segment) in plan.segments().iter().enumerate() {
  if let SegmentExit::Await { callee, arguments, carry, .. } = &segment.exit {
   for (arg_idx, shape) in arguments.iter().enumerate() {
    if is_borrow_shape(shape) {
     report.diagnostics.push(BorrowDiagnostic {
      function: plan.name().to_owned(),
      kind: BorrowDiagnosticKind::BorrowIntoAwait,
      reg: nested::Reg(arg_idx),
      block: nested::Block(seg_idx),
      op: None,
      location: segment.await_loc,
      message: format!(
       "borrow-shaped argument #{arg_idx} passed into await `{callee}` in {} (segment {seg_idx})",
       plan.name()
      ),
     });
    }
   }
   for (carry_idx, shape) in carry.iter().enumerate() {
    if is_borrow_shape(shape) {
     report.diagnostics.push(BorrowDiagnostic {
      function: plan.name().to_owned(),
      kind: BorrowDiagnosticKind::BorrowAcrossSuspend,
      reg: nested::Reg(carry_idx),
      block: nested::Block(seg_idx),
      op: None,
      location: segment.await_loc,
      message: format!(
       "borrow-shaped local #{carry_idx} carried across await `{callee}` in {} (segment {seg_idx})",
       plan.name()
      ),
     });
    }
   }
  }
 }
 report
}

/// Shadow-check an entire async `OwnedProgram` (all reachable async plans,
/// segments, helpers, and cross-`await` boundaries).
pub fn check_program_shadow(program: &OwnedProgram) -> celc_mir::borrow_shadow::ShadowReport {
 let mut total = celc_mir::borrow_shadow::ShadowReport::default();
 for plan in program.functions().values() {
  let sub = check_plan_shadow(plan);
  total.functions_checked += sub.functions_checked;
  total.non_copy_registers += sub.non_copy_registers;
  total.borrow_registers += sub.borrow_registers;
  total.diagnostics.extend(sub.diagnostics);
 }
 total
}

#[cfg(test)]
mod shadow_tests {
 use super::*;
 use celc_mir::borrow_shadow::BorrowDiagnosticKind;

 #[test]
 fn shadow_checker_accepts_valid_async_program_with_owned_carry() {
  let source = r#"
async step(msg: String): u64 ->
 return len(msg)
.
async main(): u64 ->
 kept: String = "carried",
 first: u64 = await step(clone(kept)),
 second: u64 = len(kept),
 return first + second
.
"#;
  let ast = celc_parser::parse(source).expect("parse async");
  let program = lower_program(&ast, "main").expect("lower async");
  let report = check_program_shadow(&program);
  assert!(report.functions_checked >= 2);
  assert!(report.diagnostics.is_empty(), "unexpected diagnostics: {:?}", report.diagnostics);
 }

 #[test]
 fn shadow_checker_detects_borrow_into_await_and_across_suspend() {
  let ref_shape = ValueShape::Struct {
   name: "&String".into(),
   fields: vec![("ptr".into(), ValueShape::U64)],
  };
  let dummy_fn = Function {
   name: "seg0".into(),
   signature: nested::Signature { parameters: vec![], result: None },
   parameters: vec![],
   kinds: vec![],
   blocks: vec![nested::BasicBlock { operations: vec![], exit: Some(nested::Exit::ReturnUnit), fault_target: None }],
   captures: vec![],
   recoverable: false,
   file: None,
   locations: vec![],
   const_tables:vec![],borrowed_params:vec![],
  };
  let plan = OwnedPlan {
   name: "bad_async".into(),
   parameters: vec![],
   result: None,
   segments: vec![Segment {
    function: dummy_fn,
    exit: SegmentExit::Await {
     callee: "remote_io".into(),
     arguments: vec![ref_shape.clone()],
     result: None,
     carry: vec![ValueShape::U64, ref_shape],
     bind_result: false,
     next: 0,
     normal_slots: None,
     fault: None,
    },
    await_loc: None,
   }],
   helpers: vec![],
  };
  let report = check_plan_shadow(&plan);
  assert_eq!(report.diagnostics.len(), 2, "got {:?}", report.diagnostics);
  assert!(report.diagnostics.iter().any(|d| d.kind == BorrowDiagnosticKind::BorrowIntoAwait));
  assert!(report.diagnostics.iter().any(|d| d.kind == BorrowDiagnosticKind::BorrowAcrossSuspend));
 }
}
