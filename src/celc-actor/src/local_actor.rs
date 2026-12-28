//! Typed local Actor operations lowered to compiler-owned await signatures.
//! References are nominal, opaque source values; no pointer enters their wire
//! carrier. Runtime admission additionally fences service identity and type.
use std::collections::BTreeMap;
use celc_parser::{Program,Item,Actor,Function,Type,TypeDecl,StructDecl,EnumDecl,EnumVariant,Parameter,Statement,Expr,MatchArm};
use super::CodegenError;
#[path="local_receive_calls.rs"]
mod receive_calls;
type Result<T>=std::result::Result<T,CodegenError>;
pub const PREFIX:&str="__cel_local_";
pub const OP_PREFIX:&str="__cel_local_op_";
const REF_PREFIX:&str="__cel_local_ref_";
const MONITOR_PREFIX:&str="__cel_local_monitor_";
const NODE_MONITOR_TYPE:&str="__cel_local_node_monitor";
const REMOTE_MONITOR_PREFIX:&str="__cel_local_remote_monitor_";
const CHILD_PREFIX:&str="__cel_local_child_";
const REMOTE_PREFIX:&str="__cel_local_remote_";
pub const REF_TYPE:&str="__cel_local_correlation_ref";
pub use celc_parser::runtime_primitives::ActorOperation as Kind;
use celc_parser::runtime_primitives::actor_operation as operation;
pub fn is_remote_operation(kind:Kind)->bool{matches!(kind,Kind::NodeInfo|Kind::NodeName|Kind::Nodes|Kind::ConnectNode|Kind::DisconnectNode|Kind::Remote|Kind::RemoteRequest|Kind::MonitorNode|Kind::NodeDown|Kind::DemonitorNode|Kind::MonitorRemote|Kind::RemoteDown|Kind::DemonitorRemote|Kind::LinkRemote|Kind::UnlinkRemote|Kind::ReceiveRemoteExit|Kind::RemoteSpawn|Kind::RemoteSpawnStart|Kind::RemoteStop|Kind::RemoteGroupJoin|Kind::RemoteGroupLeave|Kind::RemoteGroupMembers)}
#[derive(Clone,Debug)]
pub struct Operation{pub actor:String,pub handler:Option<u32>,pub kind:Kind}
pub struct Prepared{program:std::sync::Arc<Program>,operations:BTreeMap<String,Operation>,actors:Vec<String>,generated_types:std::collections::BTreeSet<String>,code_changes:BTreeMap<String,Vec<celc_parser::UpgradeDecl>>}
impl Prepared{
 pub fn program(&self)->&Program{&self.program}
 pub fn program_arc(&self)->std::sync::Arc<Program>{std::sync::Arc::clone(&self.program)}
 pub fn operations(&self)->&BTreeMap<String,Operation>{&self.operations}
 pub fn actors(&self)->&[String]{&self.actors}
 pub fn code_changes(&self,name:&str)->&[celc_parser::UpgradeDecl]{self.code_changes.get(name).map_or(&[],Vec::as_slice)}
}
fn fail<T>(message:impl Into<String>)->Result<T>{Err(CodegenError(message.into()))}
fn reserved(name:&str)->Result<()>{if name.starts_with(PREFIX){fail("reserved local Actor identifier")}else{Ok(())}}
fn reserved_type(name:&str)->bool{matches!(name,"ActorRef"|"MonitorRef"|"ChildRef"|"RemoteRef"|"RequestRef"|"Ref"|"ActorExit"|"ActorExitSignal"|"SupervisionInfo"|"ChildInfo"|"NodeInfo"|"NodeMonitorRef"|"RemoteMonitorRef"|"NodeDown"|"RemoteActorDown")}
pub fn actor_from_ref(name:&str)->Option<&str>{name.strip_prefix(REF_PREFIX)}
pub fn reference_info(name:&str)->Option<(&'static str,&str)>{
 if name==REF_TYPE{return Some(("Ref",""));}
 if name==NODE_MONITOR_TYPE{return Some(("NodeMonitorRef",""));}
 [(REF_PREFIX,"ActorRef"),(MONITOR_PREFIX,"MonitorRef"),(CHILD_PREFIX,"ChildRef"),(REMOTE_MONITOR_PREFIX,"RemoteMonitorRef"),(REMOTE_PREFIX,"RemoteRef")].into_iter()
  .find_map(|(prefix,kind)|name.strip_prefix(prefix).map(|actor|(kind,actor)))
}
pub fn display_error(message:&str)->String{
 let display=message.replace(REF_TYPE,"Ref").replace(NODE_MONITOR_TYPE,"NodeMonitorRef").replace("__cel_proc_Pid","Pid").replace("__cel_proc_MonitorRef","MonitorRef").replace("__cel_proc_TimerRef","TimerRef").replace("__cel_proc_Timeout","Timeout").replace("__cel_proc_ExitReason","ExitReason").replace("__cel_proc_ProcessInfo","ProcessInfo");let mut remaining=display.as_str();let mut output=String::new();
 while let Some((position,prefix,kind))=[(REF_PREFIX,"ActorRef"),(MONITOR_PREFIX,"MonitorRef"),(CHILD_PREFIX,"ChildRef"),(REMOTE_MONITOR_PREFIX,"RemoteMonitorRef"),(REMOTE_PREFIX,"RemoteRef")].into_iter()
  .filter_map(|(prefix,kind)|remaining.find(prefix).map(|position|(position,prefix,kind))).min_by_key(|entry|entry.0){
  output.push_str(&remaining[..position]);let actor=&remaining[position+prefix.len()..];
  let length=actor.char_indices().take_while(|(_,c)|c.is_alphanumeric()||*c=='_').map(|(index,c)|index+c.len_utf8()).last().unwrap_or(0);
  output.push_str(kind);output.push('<');output.push_str(&actor[..length]);output.push('>');remaining=&actor[length..];
 }
 output.push_str(remaining);output
}
pub fn is_reference(shape:&celc_mir::sum_layout::ValueShape)->bool{
 use celc_mir::sum_layout::ValueShape as S;
 match shape{
  S::Struct{name,fields}=>local_capability(name)||fields.iter().any(|(_,shape)|is_reference(shape)),
  S::Enum{name,variants}=>local_capability(name)||variants.iter().any(|(_,shape)|shape.as_ref().is_some_and(is_reference)),
  S::Vector(shape)|S::Array(shape,_)|S::Slice(shape)|S::Map(shape)|S::Option(shape)=>is_reference(shape),
  S::Result(ok,error)=>is_reference(ok)||is_reference(error),_=>false,
 }
}
fn local_capability(name:&str)->bool{reference_info(name).is_some()||["__cel_shared_","__cel_callable_","__cel_fn_"].iter().any(|prefix|name.starts_with(prefix))}
fn plain(name:&str)->Type{Type{name:name.into(),arguments:Vec::new()}}
fn reference(actor:&str)->Type{plain(&format!("{REF_PREFIX}{actor}"))}
fn monitor(actor:&str)->Type{plain(&format!("{MONITOR_PREFIX}{actor}"))}
fn child(actor:&str)->Type{plain(&format!("{CHILD_PREFIX}{actor}"))}
fn remote(actor:&str)->Type{plain(&format!("{REMOTE_PREFIX}{actor}"))}
fn remote_monitor(actor:&str)->Type{plain(&format!("{REMOTE_MONITOR_PREFIX}{actor}"))}

fn op_name(actor:&str,handler:Option<u32>,kind:Kind)->String{
 format!("{OP_PREFIX}{}_{}_{}",actor,match kind{Kind::LinkRemote=>"link_remote",Kind::UnlinkRemote=>"unlink_remote",Kind::ReceiveRemoteExit=>"receive_remote_exit",Kind::MonitorNode=>"monitor_node",Kind::NodeDown=>"node_down",Kind::DemonitorNode=>"demonitor_node",Kind::MonitorRemote=>"monitor_remote",Kind::RemoteDown=>"remote_down",Kind::DemonitorRemote=>"demonitor_remote",Kind::NodeInfo=>"node_info",Kind::NodeName=>"node_name",Kind::Nodes=>"nodes",Kind::ConnectNode=>"connect_node",Kind::DisconnectNode=>"disconnect_node",Kind::Remote=>"remote",Kind::RemoteRequest=>"remote_request",Kind::SpawnScoped=>"spawn_scoped",Kind::AdoptScoped=>"adopt_scoped",Kind::ReceiveValue=>"task_result",Kind::Spawn=>"spawn",Kind::Send=>"send",Kind::SendAfter=>"send_after",Kind::CancelTimer=>"cancel_timer",Kind::Call=>"call",Kind::SelfRef=>"self",Kind::Stop=>"stop",
  Kind::ControllingProcess=>"controlling_process",Kind::Exit=>"exit",Kind::Monitor=>"monitor",Kind::Down=>"down",Kind::Demonitor=>"demonitor",Kind::Link=>"link",Kind::Unlink=>"unlink",
  Kind::Supervise=>"supervise",Kind::SuperviseShutdown=>"supervise_shutdown",Kind::SuperviseStart=>"supervise_start",Kind::SupervisionDrain=>"supervision_drain",Kind::Supervision=>"supervision",Kind::SupervisionBackoff=>"supervision_backoff",Kind::SupervisionInfo=>"supervision_info",Kind::StopChildren=>"stop_children",Kind::Child=>"child",Kind::ChildStatus=>"child_status",Kind::ChildInfo=>"child_info",Kind::ChildReady=>"child_ready",Kind::SetChildShutdown=>"set_child_shutdown",Kind::TerminateChild=>"terminate_child",Kind::RestartChild=>"restart_child",Kind::Unsupervise=>"unsupervise",Kind::Register=>"register",Kind::Unregister=>"unregister",Kind::Whereis=>"whereis",
  Kind::RemoteSpawn=>"remote_spawn",Kind::RemoteSpawnStart=>"remote_spawn_start",Kind::RemoteStop=>"remote_stop",Kind::RemoteGroupJoin=>"remote_group_join",Kind::RemoteGroupLeave=>"remote_group_leave",Kind::RemoteGroupMembers=>"remote_group_members",
  Kind::TrapExit=>"trap_exit",Kind::ReceiveExit=>"receive_exit",Kind::TryRequest=>"try_request",Kind::Request=>"request",Kind::Receive=>"receive",Kind::WaitAny=>"wait_any",Kind::WaitAnyShutdown=>"wait_any_or_shutdown",Kind::CancelRequest=>"cancel_request",Kind::Post=>"post",Kind::MakeRef=>"make_ref",Kind::RefEqual=>"ref_eq"},handler.unwrap_or(0))
}
fn signature(name:String,params:Vec<Parameter>,output:Option<Type>)->Function{
 // Semantic-only declaration. Direct lowering as an entry is rejected;
 // managed call graphs always hand these names to the local Actor driver.
 let call=Expr::Unary{operator:"await".into(),operand:Box::new(Expr::Call{callee:Box::new(Expr::Variable(name.clone())),
  arguments:params.iter().map(|param|Expr::Variable(param.name.clone())).collect()})};
 let body=if output.is_some(){vec![Statement::Return(Some(call))]}else{vec![Statement::Expr(call)]};
 Function{name,type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],is_async:true,public:false,message_id:None,params,output,body}
}
#[derive(Clone,Default)]
struct LocalEnv{
 actors:BTreeMap<String,String>,
 requests:BTreeMap<String,Type>,
 type_params:std::collections::BTreeSet<String>,
}
struct Rewrite{actors:BTreeMap<String,Actor>,trusted_operations:std::collections::BTreeSet<String>,trusted_types:std::collections::BTreeSet<String>}
impl Rewrite{
 fn ty(&self,ty:&Type)->Result<Type>{
  if ty.arguments.is_empty()&&self.trusted_types.contains(&ty.name){return Ok(ty.clone());}
  reserved(&ty.name)?;
  if ty.name=="Ref"{if !ty.arguments.is_empty(){return fail("Ref takes no type parameters");}return Ok(plain(REF_TYPE));}
  if ty.name=="RequestRef"{
   let [payload]=ty.arguments.as_slice() else{return fail("RequestRef requires one response type");};
   let _=self.ty(payload)?;
   return Ok(plain(REF_TYPE));
  }
  if ty.name=="NodeMonitorRef"{if !ty.arguments.is_empty(){return fail("NodeMonitorRef takes no type parameters");}return Ok(plain(NODE_MONITOR_TYPE));}
  if matches!(ty.name.as_str(),"ActorRef"|"MonitorRef"|"ChildRef"|"RemoteRef"|"RemoteMonitorRef"){
   let [actor]=ty.arguments.as_slice() else{return fail("Actor capability requires one Actor type");};
   if !actor.arguments.is_empty()||!self.actors.contains_key(&actor.name){return fail("Actor capability must name a declared local Actor");}
   return Ok(match ty.name.as_str(){"ActorRef"=>reference(&actor.name),"MonitorRef"=>monitor(&actor.name),"RemoteRef"=>remote(&actor.name),"RemoteMonitorRef"=>remote_monitor(&actor.name),_=>child(&actor.name)});
  }
  Ok(Type{name:ty.name.clone(),arguments:ty.arguments.iter().map(|ty|self.ty(ty)).collect::<Result<_>>()?})
 }
 fn param(&self,param:&Parameter)->Result<Parameter>{reserved(&param.name)?;Ok(Parameter{name:param.name.clone(),ty:self.ty(&param.ty)?})}
 fn actor_name_from_type(&self,ty:&Type)->Option<String>{
  if matches!(ty.name.as_str(),"ActorRef"|"RemoteRef"){
   if let [actor]=ty.arguments.as_slice(){
    if actor.arguments.is_empty()&&self.actors.contains_key(&actor.name){return Some(actor.name.clone());}
   }
  }
  for prefix in [REF_PREFIX,REMOTE_PREFIX]{
   if let Some(rest)=ty.name.strip_prefix(prefix){
    if self.actors.contains_key(rest){return Some(rest.to_owned());}
   }
  }
  None
 }
 fn request_payload_from_type(&self,ty:&Type)->Result<Option<Type>>{
  if ty.name=="RequestRef"{
   let [payload]=ty.arguments.as_slice() else{return fail("RequestRef requires one response type");};
   return Ok(Some(self.ty(payload)?));
  }
  Ok(None)
 }
 fn infer_request_payload(&self,expr:&Expr,env:&LocalEnv)->Option<Type>{
  match expr{
   Expr::Group(inner)=>self.infer_request_payload(inner,env),
   Expr::Unary{operator,operand} if matches!(operator.as_str(),"await"|"try")=>self.infer_request_payload(operand,env),
   Expr::Variable(name)=>env.requests.get(name).cloned(),
   Expr::Field{base,name}=>{
    if let Expr::Variable(root)=base.as_ref(){
     if root=="state"{return env.requests.get(&format!("state.{name}")).cloned();}
    }
    None
   },
   Expr::Call{callee,arguments}=>{
    let op=celc_parser::runtime_primitives::direct_callee(callee)?;
    if matches!(op,"request"|"try_request"|"remote_request"){
     let [receiver,Expr::Call{callee:msg_callee,arguments:msg_args}]=arguments.as_slice() else{return None;};
     let Expr::Variable(selector)=msg_callee.as_ref() else{return None;};
     let (raw_actor,handler_name)=selector.rsplit_once("::")?;
     let inferred_actor;
     let actor=if raw_actor=="__cel_infer_actor__"{
      inferred_actor=self.resolve_inferred_actor(receiver,handler_name,msg_args.len(),env).ok()?;
      inferred_actor.as_str()
     }else{raw_actor};
     let decl=self.actors.get(actor)?;
     let handler=decl.handlers.iter().find(|h|h.name==handler_name)?;
     let output=handler.output.as_ref()?;
     return self.ty(output).ok();
    }
    None
   },
   _=>None,
  }
 }
 fn type_uses_param(ty:&Type,params:&std::collections::BTreeSet<String>)->bool{
  if ty.arguments.is_empty()&&params.contains(&ty.name){return true;}
  ty.arguments.iter().any(|arg|Self::type_uses_param(arg,params))
 }
 fn infer_expr_actor(&self,expr:&Expr,env:&LocalEnv)->Option<String>{
  match expr{
   Expr::Group(inner)=>self.infer_expr_actor(inner,env),
   Expr::Unary{operator,operand} if operator=="await"=>self.infer_expr_actor(operand,env),
   Expr::Variable(name)=>env.actors.get(name).cloned(),
   Expr::Field{base,name}=>{
    if let Expr::Variable(root)=base.as_ref(){
     if root=="state"{return env.actors.get(&format!("state.{name}")).cloned();}
    }
    None
   },
   Expr::Call{callee,arguments}=>{
    if let Expr::Variable(op)=callee.as_ref(){
     if matches!(op.as_str(),"spawn"|"spawn_scoped"|"self"|"remote"|"remote_spawn"){
      if let Some(Expr::Variable(actor))=arguments.first(){
       if self.actors.contains_key(actor){return Some(actor.clone());}
      }
      if let Some(Expr::Call{callee:inner,..})=arguments.first(){
       if let Expr::Variable(actor)=inner.as_ref(){
        if self.actors.contains_key(actor){return Some(actor.clone());}
       }
      }
     }
     if let Some(actor)=op.strip_prefix("__cel_ctor_spawn_scoped_").or_else(||op.strip_prefix("__cel_ctor_spawn_")){
      if self.actors.contains_key(actor){return Some(actor.to_owned());}
     }
    }
    None
   },
   _=>None,
  }
 }
 fn resolve_inferred_actor(&self,receiver:&Expr,handler_name:&str,arg_count:usize,env:&LocalEnv)->Result<String>{
  if let Some(actor)=self.infer_expr_actor(receiver,env){return Ok(actor);}
  let mut matches=Vec::new();
  for (actor_name,decl) in &self.actors{
   if decl.handlers.iter().any(|h|h.name==handler_name&&h.params.len()==arg_count){
    matches.push(actor_name.clone());
   }
  }
  if matches.len()==1{return Ok(matches.remove(0));}
  fail(format!("cannot infer Actor type for `.{handler_name}(...)`; annotate `ActorRef<Actor>` or use `Actor::{handler_name}(...)`"))
 }
 fn function(&self,function:&Function)->Result<Function>{
  self.function_with_env(function,&LocalEnv::default())
 }
 fn function_with_env(&self,function:&Function,base_env:&LocalEnv)->Result<Function>{
  reserved(&function.name)?;
  if function.type_params.iter().any(|name|reserved_type(name)||name.starts_with(PREFIX)){return fail("reserved local Actor type parameter");}
  let mut env=base_env.clone();
  for tp in &function.type_params{env.type_params.insert(tp.clone());}
  for p in &function.params{
   if let Some(actor)=self.actor_name_from_type(&p.ty){env.actors.insert(p.name.clone(),actor);}
   if let Some(payload)=self.request_payload_from_type(&p.ty)?{env.requests.insert(p.name.clone(),payload);}
  }
  let mut result=function.clone();result.params=function.params.iter().map(|p|self.param(p)).collect::<Result<_>>()?;
  result.output=function.output.as_ref().map(|ty|self.ty(ty)).transpose()?;result.body=self.body_with_env(&function.body,&env)?;
  if result.body.iter().any(suspends){result.is_async=true;}Ok(result)
 }
 fn expr(&self,expr:&Expr)->Result<Expr>{self.expr_with_env(expr,&LocalEnv::default())}
 fn expr_with_env(&self,expr:&Expr,env:&LocalEnv)->Result<Expr>{
  if let Expr::Call{callee,arguments}=expr{
   if let Some(name)=celc_parser::runtime_primitives::direct_callee(callee){
    if !matches!(callee.as_ref(),Expr::Variable(_))&&(name=="receive_call"||operation(name).is_some()){
     let direct=Expr::Call{callee:Box::new(Expr::Variable(name.to_owned())),arguments:arguments.clone()};
     return self.expr_with_env(&direct,env);
    }
   }
   if matches!(callee.as_ref(),Expr::Variable(name) if name=="receive_call"){
    let mut rec_args=arguments.clone();
    if rec_args.len()==2{rec_args.push(Expr::UnsignedInteger(u64::MAX));}
    if rec_args.len()!=3{return fail("receive_call expects Ref, Actor::Handler and optional timeout milliseconds");}
    let Expr::Variable(selector)=&rec_args[1] else{return fail("receive_call schema must be Actor::Handler");};
    let (actor_name,handler_name)=selector.rsplit_once("::").ok_or_else(||CodegenError("receive_call schema must be Actor::Handler".into()))?;
    let decl=self.actors.get(actor_name).ok_or_else(||CodegenError("receive_call names an unknown Actor".into()))?;
    let h=decl.handlers.iter().find(|c|c.name==handler_name).ok_or_else(||CodegenError("receive_call names an unknown Handler".into()))?;
    let Some(payload_ty)=h.output.as_ref() else{return fail("receive_call requires a value-returning Handler");};
    let res_ty=Type{name:"Result".into(),arguments:vec![payload_ty.clone(),plain("CallError")]};
    let inner_recv=Expr::Call{callee:Box::new(Expr::Variable("receive".into())),arguments:rec_args};
    let mapped_case=Expr::Case{
     scrutinee:Box::new(inner_recv),
     arms:vec![
      MatchArm{
       pattern:celc_parser::Pattern::Variant{name:"Ok".into(),binding:Some("__cel_rc_opt".into())},
       body:vec![Statement::Expr(Expr::Case{
        scrutinee:Box::new(Expr::Variable("__cel_rc_opt".into())),
        arms:vec![
         MatchArm{
          pattern:celc_parser::Pattern::Variant{name:"Some".into(),binding:Some("__cel_rc_val".into())},
          body:vec![Statement::Expr(Expr::Call{
           callee:Box::new(Expr::Variable("Ok".into())),
           arguments:vec![Expr::Variable("__cel_rc_val".into())],
          })],
         },
         MatchArm{
          pattern:celc_parser::Pattern::Variant{name:"None".into(),binding:None},
          body:vec![Statement::Expr(Expr::Call{
           callee:Box::new(Expr::Variable("Err".into())),
           arguments:vec![Expr::Variable("CallError::Timeout".into())],
          })],
         },
        ],
       })],
      },
      MatchArm{
       pattern:celc_parser::Pattern::Variant{name:"Err".into(),binding:Some("__cel_rc_err".into())},
       body:vec![Statement::Expr(Expr::Call{
        callee:Box::new(Expr::Variable("Err".into())),
        arguments:vec![Expr::Call{
         callee:Box::new(Expr::Variable("call_error".into())),
         arguments:vec![Expr::Variable("__cel_rc_err".into())],
        }],
       })],
      },
     ],
    };
    let typed_wrap=Expr::Case{
     scrutinee:Box::new(Expr::Boolean(true)),
     arms:vec![MatchArm{
      pattern:celc_parser::Pattern::Wildcard,
      body:vec![
       Statement::Let{name:"__cel_rc_res".into(),ty:Some(res_ty),value:mapped_case},
       Statement::Expr(Expr::Variable("__cel_rc_res".into())),
      ],
     }],
    };
    return self.expr_with_env(&typed_wrap,env);
   }
  }
  if let Expr::Case{scrutinee,arms}=expr{
   return Ok(Expr::Case{scrutinee:Box::new(self.expr_with_env(scrutinee,env)?),arms:arms.iter().map(|arm|
    Ok(MatchArm{pattern:arm.pattern.clone(),body:self.body_with_env(&arm.body,env)?})).collect::<Result<_>>()?});
  }
  if let Expr::Try(t)=expr{
   return Ok(Expr::Try(Box::new(celc_parser::TryCatchExpr{
    body:self.body_with_env(&t.body,env)?,
    of_matcher:match &t.of_matcher{Some((s,e))=>Some((s.clone(),Box::new(self.expr_with_env(e,env)?))),None=>None},
    catch_matcher:match &t.catch_matcher{Some((s,ht,e))=>Some((s.clone(),*ht,Box::new(self.expr_with_env(e,env)?))),None=>None},
    after_body:self.body_with_env(&t.after_body,env)?,
   })));
  }
  if matches!(expr,Expr::Variable(name)if self.trusted_operations.contains(name)){return Ok(expr.clone());}
  // Source operations suspend implicitly where necessary. The internal await
  // node is a VM continuation detail, not the source request/reply protocol.
  if matches!(expr,Expr::Call{callee,..} if matches!(callee.as_ref(),Expr::Variable(name) if operation(name).is_some())){
   return self.expr_with_env(&Expr::Unary{operator:"await".into(),operand:Box::new(expr.clone())},env);
  }
  if let Expr::Unary{operator,operand}=expr{
   if operator=="await"{
    let mut bare=operand.as_ref();while let Expr::Group(inner)=bare{bare=inner;}
    if let Expr::Call{callee,arguments}=bare{
     if let Expr::Variable(name)=callee.as_ref(){
      if let Some(selected)=operation(name){
       let (actor,handler,kind,args)=if matches!(selected,Kind::NodeName|Kind::Nodes){
        if !arguments.is_empty(){return fail("node_name and nodes take no arguments");}
        ("node".into(),None,selected,Vec::new())
       }else if matches!(selected,Kind::ConnectNode|Kind::DisconnectNode){
        if arguments.len()!=1{return fail("connect_node and disconnect_node take one node name argument");}
        ("node".into(),None,selected,vec![self.expr_with_env(&arguments[0],env)?])
       }else if matches!(selected,Kind::MonitorNode|Kind::NodeDown|Kind::DemonitorNode){
        if arguments.len()!=if selected==Kind::NodeDown{2}else{1}{return fail("monitor_node/demonitor_node take one argument; node_down takes monitor and timeout");}
        ("node".into(),None,selected,arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?)
       }else if selected==Kind::ReceiveRemoteExit{
        let [Expr::Variable(actor),timeout]=arguments.as_slice() else{return fail("receive_remote_exit expects current Actor type and timeout milliseconds");};
        if !self.actors.contains_key(actor){return fail("receive_remote_exit names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(timeout,env)?])
       }else if selected==Kind::RemoteSpawn||selected==Kind::RemoteGroupMembers{
        let Some(Expr::Variable(actor))=arguments.first()else{return fail("remote_spawn/group_members require Actor type first");};
        if !self.actors.contains_key(actor)||arguments.len()!=if selected==Kind::RemoteSpawn{4}else{3}{return fail("remote_spawn expects Actor,node,entry,release; group_members expects Actor,node,group");}
        (actor.clone(),None,selected,arguments[1..].iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?)
       }else if selected==Kind::RemoteSpawnStart{
        let [Expr::Call{callee,arguments:init_args},peer,entry,release]=arguments.as_slice()else{return fail("remote_spawn_start expects Actor::Init(args),node,entry,release");};
        let Expr::Variable(selector)=callee.as_ref()else{return fail("initializer must be named")};
        let(actor,name)=selector.rsplit_once("::").ok_or_else(||CodegenError("initializer requires Actor::Handler".into()))?;
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("unknown initializer Actor".into()))?;
        let initializer=declaration.handlers.iter().find(|h|h.name==name).ok_or_else(||CodegenError("unknown initializer Handler".into()))?;
        if initializer.params.len()!=init_args.len()||initializer.output!=Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]}){return fail("initializer must return Result<bool,String> with matching arguments");}
        let mut args=vec![self.expr_with_env(peer,env)?,self.expr_with_env(entry,env)?,self.expr_with_env(release,env)?];args.extend(init_args.iter().map(|v|self.expr_with_env(v,env)).collect::<Result<Vec<_>>>()?);
        (actor.into(),initializer.message_id,selected,args)
       }else if selected==Kind::RemoteGroupJoin||selected==Kind::RemoteGroupLeave{
        let[receiver,Expr::Variable(actor),group]=arguments.as_slice()else{return fail("group change expects RemoteRef,Actor,group")};
        if !self.actors.contains_key(actor){return fail("unknown group Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(group,env)?])
       }else if selected==Kind::RemoteDown{
        let [receiver,Expr::Variable(actor),timeout]=arguments.as_slice() else{return fail("remote_down expects RemoteMonitorRef, Actor and timeout milliseconds");};
        if !self.actors.contains_key(actor){return fail("remote_down names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(timeout,env)?])
       }else if selected==Kind::NodeInfo{
        let [name]=arguments.as_slice() else{return fail("node_info expects one node name String");};
        ("node".into(),None,selected,vec![self.expr_with_env(name,env)?])
       }else if matches!(selected,Kind::WaitAny|Kind::WaitAnyShutdown|Kind::CancelRequest){
        if arguments.len()!=if selected==Kind::CancelRequest{1}else{2}{return fail("wait_any takes Vec<Ref>,timeout; cancel_request takes one Ref");}
        ("ref".into(),None,selected,arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?)
       }else if selected==Kind::MakeRef||selected==Kind::RefEqual{
        if arguments.len()!=if selected==Kind::MakeRef{0}else{2}{return fail("make_ref takes no arguments; ref_eq takes two Refs");}
        ("ref".into(),None,selected,arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?)
       }else if selected==Kind::Remote{
        let [Expr::Variable(actor),node,key]=arguments.as_slice() else{return fail("remote expects Actor, node name and export name");};
        if !self.actors.contains_key(actor){return fail("remote names an unknown Actor contract");}
        (actor.clone(),None,selected,vec![self.expr_with_env(node,env)?,self.expr_with_env(key,env)?])
       }else if selected==Kind::Post{
        let [receiver,reference,Expr::Call{callee,arguments}]=arguments.as_slice() else{return fail("post expects ActorRef, Ref and Actor::Handler(value) reply schema");};
        let Expr::Variable(selector)=callee.as_ref() else{return fail("post reply schema must be named");};
        let (actor,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("post schema must be Actor::Handler".into()))?;
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("post schema names an unknown Actor".into()))?;
        let handler=declaration.handlers.iter().find(|candidate|candidate.name==handler).ok_or_else(||CodegenError("post schema names an unknown Handler".into()))?;
        if handler.output.is_none()||arguments.len()!=1{return fail("post requires one payload matching the Handler reply type");}
        (actor.into(),Some(handler.message_id.ok_or_else(||CodegenError("post schema needs stable Handler ID".into()))?),selected,
         vec![self.expr_with_env(receiver,env)?,self.expr_with_env(reference,env)?,self.expr_with_env(&arguments[0],env)?])
       }else if matches!(selected,Kind::Receive|Kind::ReceiveValue){
        let expanded=if selected==Kind::ReceiveValue{let mut args=arguments.clone();args.push(Expr::UnsignedInteger(u64::MAX));args}else{arguments.clone()};
        let [reference,Expr::Variable(selector),timeout]=expanded.as_slice() else{return fail("receive expects Ref, Actor::Handler reply schema and timeout milliseconds");};
        let (actor,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("receive schema must be Actor::Handler".into()))?;
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("receive schema names an unknown Actor".into()))?;
        let handler=declaration.handlers.iter().find(|candidate|candidate.name==handler).ok_or_else(||CodegenError("receive schema names an unknown Handler".into()))?;
        let Some(handler_output)=handler.output.as_ref() else{return fail("request/receive requires a value-returning Handler; use send for one-way messages");};
        if let Some(expected_payload)=self.infer_request_payload(reference,env){
         let actual_payload=self.ty(handler_output)?;
         if !Self::type_uses_param(&expected_payload,&env.type_params)&&expected_payload!=actual_payload{
          return fail(format!("RequestRef payload mismatch: expected {}, but {}::{} returns {}",expected_payload.name,actor,handler.name,actual_payload.name));
         }
        }
        (actor.into(),Some(handler.message_id.ok_or_else(||CodegenError("receive schema needs stable Handler ID".into()))?),selected,vec![self.expr_with_env(reference,env)?,self.expr_with_env(timeout,env)?])
       }else if selected==Kind::SuperviseStart{
        let [Expr::Call{callee,arguments},policy,limit,window,timeout]=arguments.as_slice() else{return fail("supervise_start expects Actor::Init(arguments), policy, limit, window and startup timeout");};
        let Expr::Variable(selector)=callee.as_ref() else{return fail("startup Handler must be named");};
        let (actor,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("startup selector must be Actor::Handler".into()))?;
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("unknown startup Actor".into()))?;
        let handler=declaration.handlers.iter().find(|candidate|candidate.name==handler).ok_or_else(||CodegenError("unknown startup Handler".into()))?;
        if handler.output!=Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]})||handler.params.len()!=arguments.len(){return fail("startup requires Result<bool,String> and matching arguments");}
        let mut values=vec![self.expr_with_env(policy,env)?,self.expr_with_env(limit,env)?,self.expr_with_env(window,env)?,self.expr_with_env(timeout,env)?];
        values.extend(arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<Vec<_>>>()?);
        (actor.into(),Some(handler.message_id.ok_or_else(||CodegenError("startup Handler needs stable ID".into()))?),selected,values)
       }else if selected==Kind::SupervisionBackoff{
        let [Expr::Variable(actor),initial,max,jitter,reset]=arguments.as_slice() else{return fail("supervision_backoff expects Actor, initial/max milliseconds, jitter percent and stable reset milliseconds");};
        if !self.actors.contains_key(actor){return fail("unknown supervision Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(initial,env)?,self.expr_with_env(max,env)?,self.expr_with_env(jitter,env)?,self.expr_with_env(reset,env)?])
       }else if selected==Kind::SetChildShutdown{
        let [receiver,Expr::Variable(actor),shutdown_ms]=arguments.as_slice() else{return fail("set_child_shutdown expects ChildRef, Actor and shutdown_ms");};
        if !self.actors.contains_key(actor){return fail("unknown child Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(shutdown_ms,env)?])
       }else if selected==Kind::ChildReady{
        let [receiver,Expr::Variable(actor),timeout]=arguments.as_slice() else{return fail("child_ready expects ChildRef, Actor and timeout milliseconds");};
        if !self.actors.contains_key(actor){return fail("unknown child Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(timeout,env)?])
       }else if name=="spawn"||name=="spawn_scoped"||name=="self"{
        let [Expr::Variable(actor)]=arguments.as_slice() else{return fail("spawn/self expects one Actor name");};
        if !self.actors.contains_key(actor){return fail("spawn/self names an unknown Actor");}
        (actor.clone(),None,if name=="spawn"{Kind::Spawn}else if name=="spawn_scoped"{Kind::SpawnScoped}else{Kind::SelfRef},Vec::new())
       }else if selected==Kind::Supervise{
        match arguments.as_slice(){
         [Expr::Variable(actor),policy,limit,window]=>{
          if !self.actors.contains_key(actor){return fail("supervise names an unknown Actor");}
          (actor.clone(),None,Kind::Supervise,vec![self.expr_with_env(policy,env)?,self.expr_with_env(limit,env)?,self.expr_with_env(window,env)?])
         }
         [Expr::Variable(actor),policy,limit,window,shutdown_ms]=>{
          if !self.actors.contains_key(actor){return fail("supervise names an unknown Actor");}
          (actor.clone(),None,Kind::SuperviseShutdown,vec![self.expr_with_env(policy,env)?,self.expr_with_env(limit,env)?,self.expr_with_env(window,env)?,self.expr_with_env(shutdown_ms,env)?])
         }
         _=>return fail("supervise expects Actor, policy String, restart limit, window milliseconds[, shutdown_ms]"),
        }
       }else if selected==Kind::Supervision{
        let [Expr::Variable(actor),policy,limit,window]=arguments.as_slice() else{return fail(format!("{name} expects Actor, policy/strategy String, restart limit and window milliseconds"));};
        if !self.actors.contains_key(actor){return fail(format!("{name} names an unknown Actor"));}
        (actor.clone(),None,selected,vec![self.expr_with_env(policy,env)?,self.expr_with_env(limit,env)?,self.expr_with_env(window,env)?])
       }else if selected==Kind::TrapExit{
        let [Expr::Variable(actor),enabled]=arguments.as_slice() else{return fail("trap_exit expects current Actor type and bool");};
        if !self.actors.contains_key(actor){return fail("trap_exit names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(enabled,env)?])
       }else if matches!(selected,Kind::ReceiveExit|Kind::SupervisionInfo|Kind::SupervisionDrain|Kind::StopChildren){
        let [Expr::Variable(actor)]=arguments.as_slice() else{return fail(format!("{name} expects current Actor type"));};
        if !self.actors.contains_key(actor){return fail(format!("{name} names an unknown Actor"));}
        (actor.clone(),None,selected,Vec::new())
       }else if selected==Kind::Whereis{
        let [Expr::Variable(actor),key]=arguments.as_slice() else{return fail("whereis expects Actor and name String");};
        if !self.actors.contains_key(actor){return fail("whereis names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(key,env)?])
       }else if selected==Kind::ControllingProcess{
        let [receiver,Expr::Variable(actor),socket]=arguments.as_slice()else{return fail("controlling_process expects ActorRef, Actor type and socket handle");};
        if !self.actors.contains_key(actor){return fail("unknown socket controller Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(socket,env)?])
       }else if matches!(selected,Kind::Exit|Kind::Register|Kind::Unregister){
        let [receiver,Expr::Variable(actor),reason]=arguments.as_slice() else{return fail("operation expects ActorRef, Actor name and String");};
        if !self.actors.contains_key(actor){return fail("operation names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?,self.expr_with_env(reason,env)?])
       }else if selected==Kind::CancelTimer{
        let [timer_id]=arguments.as_slice() else{return fail("cancel_timer expects timer_id: u64");};
        ("ref".into(),None,selected,vec![self.expr_with_env(timer_id,env)?])
       }else if selected==Kind::SendAfter{
        let [delay_ms,receiver,message]=arguments.as_slice() else{return fail("send_after expects delay_ms, ActorRef and Actor::Handler(arguments)");};
        let Expr::Call{callee,arguments}=message else{return fail("message selector must be Actor::Handler(arguments)");};
        let Expr::Variable(selector)=callee.as_ref() else{return fail("message selector must be named");};
        let (raw_actor,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("message selector must name its Actor".into()))?;
        let inferred_actor;
        let actor=if raw_actor=="__cel_infer_actor__"{
         inferred_actor=self.resolve_inferred_actor(receiver,handler,arguments.len(),env)?;
         inferred_actor.as_str()
        }else{raw_actor};
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("unknown message Actor".into()))?;
        let handler=declaration.handlers.iter().find(|candidate|candidate.name==handler).ok_or_else(||CodegenError("unknown Actor Handler".into()))?;
        if arguments.len()!=handler.params.len(){return fail("message argument count differs from Handler");}
        let id=handler.message_id.ok_or_else(||CodegenError("local Actor Handler requires stable ID".into()))?;
        let mut args=vec![self.expr_with_env(receiver,env)?,self.expr_with_env(delay_ms,env)?];
        args.extend(arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<Vec<_>>>()?);
        (actor.to_owned(),Some(id),selected,args)
       }else if !matches!(selected,Kind::Send|Kind::Call|Kind::Request|Kind::TryRequest|Kind::RemoteRequest){
        let [receiver,Expr::Variable(actor)]=arguments.as_slice() else{return fail("stop expects ActorRef and Actor name");};
        if !self.actors.contains_key(actor){return fail("operation names an unknown Actor");}
        (actor.clone(),None,selected,vec![self.expr_with_env(receiver,env)?])
       }else{
        let [receiver,message]=arguments.as_slice() else{return fail("send/call expects ActorRef and Actor::Handler(arguments)");};
        let Expr::Call{callee,arguments}=message else{return fail("message selector must be Actor::Handler(arguments)");};
        let Expr::Variable(selector)=callee.as_ref() else{return fail("message selector must be named");};
        let (raw_actor,handler)=selector.rsplit_once("::").ok_or_else(||CodegenError("message selector must name its Actor".into()))?;
        let inferred_actor;
        let actor=if raw_actor=="__cel_infer_actor__"{
         inferred_actor=self.resolve_inferred_actor(receiver,handler,arguments.len(),env)?;
         inferred_actor.as_str()
        }else{raw_actor};
        let declaration=self.actors.get(actor).ok_or_else(||CodegenError("unknown message Actor".into()))?;
        let handler=declaration.handlers.iter().find(|candidate|candidate.name==handler).ok_or_else(||CodegenError("unknown Actor Handler".into()))?;
        if arguments.len()!=handler.params.len(){return fail("message argument count differs from Handler");}
        if matches!(selected,Kind::Request|Kind::TryRequest|Kind::RemoteRequest)&&handler.output.is_none(){return fail("request requires a value-returning Handler");}
        let id=handler.message_id.ok_or_else(||CodegenError("local Actor Handler requires stable ID".into()))?;
        let mut args=vec![self.expr_with_env(receiver,env)?];args.extend(arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<Vec<_>>>()?);
        (actor.to_owned(),Some(id),selected,args)
       };
       let inline_call=kind==Kind::Call&&handler.is_some_and(|id|self.actors.get(&actor).is_some_and(|d|d.handlers.iter().any(|h|h.message_id==Some(id)&&h.output.is_some())));
       if matches!(kind,Kind::Send|Kind::Request|Kind::Receive)||inline_call{
        return Ok(Expr::Call{callee:Box::new(Expr::Variable(op_name(&actor,handler,kind))),arguments:args});
       }
       return Ok(Expr::Unary{operator:"await".into(),operand:Box::new(Expr::Call{
        callee:Box::new(Expr::Variable(op_name(&actor,handler,kind))),arguments:args})});
      }
     }
    }
   }
  }
  if let Some(mapped)=celc_parser::comprehension::map_children(expr,&mut |value|self.expr_with_env(value,env)){return mapped;}
  Ok(match expr{
   Expr::Variable(name)=>{reserved(name)?;expr.clone()},
   Expr::Call{callee,arguments}=>{
    if matches!(callee.as_ref(),Expr::Variable(name) if operation(name).is_some()){return fail("local Actor operations must be awaited");}
    Expr::Call{callee:Box::new(self.expr_with_env(callee,env)?),arguments:arguments.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?}
   },
   Expr::Unary{operator,operand}=>Expr::Unary{operator:operator.clone(),operand:Box::new(self.expr_with_env(operand,env)?)},
   Expr::Binary{operator,left,right}=>Expr::Binary{operator:operator.clone(),left:Box::new(self.expr_with_env(left,env)?),right:Box::new(self.expr_with_env(right,env)?)},
   Expr::Field{base,name}=>{reserved(name)?;Expr::Field{base:Box::new(self.expr_with_env(base,env)?),name:name.clone()}},
   Expr::Record{name,fields}=>{reserved(name)?;Expr::Record{name:name.clone(),fields:fields.iter().map(|(name,value)|{reserved(name)?;Ok((name.clone(),self.expr_with_env(value,env)?))}).collect::<Result<_>>()?}},
   Expr::Array(values)=>Expr::Array(values.iter().map(|value|self.expr_with_env(value,env)).collect::<Result<_>>()?),
   Expr::Group(value)=>Expr::Group(Box::new(self.expr_with_env(value,env)?)),
   Expr::Typed{ty,expression}=>Expr::Typed{ty:self.ty(ty)?,expression:Box::new(self.expr_with_env(expression,env)?)},
   Expr::Index{base,index}=>Expr::Index{base:Box::new(self.expr_with_env(base,env)?),index:Box::new(self.expr_with_env(index,env)?)},
   Expr::Slice{base,start,end}=>Expr::Slice{base:Box::new(self.expr_with_env(base,env)?),start:start.as_ref().map(|v|self.expr_with_env(v,env).map(Box::new)).transpose()?,end:end.as_ref().map(|v|self.expr_with_env(v,env).map(Box::new)).transpose()?},
   _=>expr.clone(),
  })
 }
 fn body_with_env(&self,body:&[Statement],env:&LocalEnv)->Result<Vec<Statement>>{
  let mut local=env.clone();
  let mut out=Vec::with_capacity(body.len());
  for statement in body{
   out.push(match statement{
    Statement::Let{name,ty,value}=>{
     reserved(name)?;
     let inferred=ty.as_ref().and_then(|t|self.actor_name_from_type(t)).or_else(||self.infer_expr_actor(value,&local));
     let declared_req=ty.as_ref().map(|t|self.request_payload_from_type(t)).transpose()?.flatten();
     let inferred_req=self.infer_request_payload(value,&local);
     if let (Some(expected),Some(actual))=(&declared_req,&inferred_req){
      if !Self::type_uses_param(expected,&local.type_params)&&expected!=actual{
       return fail(format!("RequestRef payload mismatch: declared RequestRef<{}>, but request returns {}",expected.name,actual.name));
      }
     }
     let rewritten=Statement::Let{name:name.clone(),ty:ty.as_ref().map(|ty|self.ty(ty)).transpose()?,value:self.expr_with_env(value,&local)?};
     if let Some(actor)=inferred{local.actors.insert(name.clone(),actor);}
     if let Some(req_ty)=declared_req.or(inferred_req){local.requests.insert(name.clone(),req_ty);}
     rewritten
    },
    Statement::Expr(value)=>Statement::Expr(self.expr_with_env(value,&local)?),
    Statement::Return(value)=>Statement::Return(value.as_ref().map(|v|self.expr_with_env(v,&local)).transpose()?),
    Statement::Block(body)=>Statement::Block(self.body_with_env(body,&local)?),
    Statement::If{condition,then_body,else_body}=>Statement::If{condition:self.expr_with_env(condition,&local)?,then_body:self.body_with_env(then_body,&local)?,else_body:self.body_with_env(else_body,&local)?},
    Statement::While{condition,body}=>Statement::While{condition:self.expr_with_env(condition,&local)?,body:self.body_with_env(body,&local)?},
    Statement::For{name,iterable,body}=>{reserved(name)?;Statement::For{name:name.clone(),iterable:self.expr_with_env(iterable,&local)?,body:self.body_with_env(body,&local)?}},
    Statement::Match{scrutinee,arms}=>Statement::Match{scrutinee:self.expr_with_env(scrutinee,&local)?,arms:arms.iter().map(|arm|Ok(MatchArm{pattern:arm.pattern.clone(),body:self.body_with_env(&arm.body,&local)?})).collect::<Result<_>>()?},
    Statement::Break|Statement::Continue=>statement.clone(),
   });
  }
  Ok(out)
 }
}
pub fn prepare(program:&Program)->Result<Prepared>{
 let mut executable=program.clone();
 crate::proc_lower::pre_prepare(&mut executable)?;
 if crate::proc_lower::uses_proc_runtime(&executable)||crate::proc_lower::has_source_proc_ops(&executable){
  crate::proc_lower::pre_monomorphize(&mut executable)?;
 }
 let upgrades=take_code_changes(&mut executable)?;
 let mut prepared=prepare_executable(&executable)?;
 prepared.code_changes=upgrades;
 Ok(prepared)
}
fn prepare_executable(program:&Program)->Result<Prepared>{
 celc_async_mir::shared::validate_source(program).map_err(|e|CodegenError(e.0))?;
 if celc_mir::monomorphize::nominal::needed(program){
  let concrete=celc_async_mir::callables::prepare(program).map_err(|e|CodegenError(e.0))?;
  let shared=celc_async_mir::shared::expand(&concrete).map_err(|e|CodegenError(e.0))?;
  return prepare_inner(&shared,true);
 }
 if celc_async_mir::shared::needed(program)&&program.items.iter().any(|item|matches!(item,Item::Function(f)if !f.type_params.is_empty())){
  // First expose real Actor operation signatures to generic inference. The
  // second stage adds only the newly materialized concrete cell protocol.
  let staged=prepare_stage(program,true,true,None,None)?;
  let callable=celc_async_mir::callables::prepare(staged.program()).map_err(|e|CodegenError(e.0))?;
  let shared=celc_async_mir::shared::expand(&callable).map_err(|e|CodegenError(e.0))?;
  return prepare_stage(&shared,true,false,Some(&staged),None);
 }
 let shared=celc_async_mir::shared::expand(program).map_err(|e|CodegenError(e.0))?;let program=&shared;
 prepare_inner(program,false)
}
/// Trusted compiler output: callable lowering and Shared expansion are done.
pub fn prepare_shared_session(program:&Program)->Result<Prepared>{prepare_inner(program,true)}
pub const SHELL_ENTRY_FUNCTION:&str="__cel_shell_entry";
/// Typed migration bodies are kept separately from normal executable Handlers.
pub fn prepare_shell_session(program:&Program)->Result<Prepared>{
 let mut program=program.clone();
 crate::proc_lower::pre_prepare(&mut program)?;
 let upgrades=take_code_changes(&mut program)?;
 let mut prepared=prepare_stage(&program,true,false,None,Some(SHELL_ENTRY_FUNCTION))?;prepared.code_changes=upgrades;Ok(prepared)
}
fn take_code_changes(program:&mut Program)->Result<BTreeMap<String,Vec<celc_parser::UpgradeDecl>>>{
 let mut upgrades=BTreeMap::new();
 for item in &mut program.items{if let Item::Actor(actor)=item{
  let version=actor.state_version.unwrap_or(1);
  let mut seen=std::collections::BTreeSet::new();
  for upgrade in &actor.upgrades{
   if upgrade.from==0||upgrade.from>=version||upgrade.to!=version||!seen.insert(upgrade.from){
    return fail(format!("Actor {} needs a distinct code_change source below version {version}",actor.name));
   }
   if upgrade.old_parameter=="state"{return fail("code_change old parameter cannot be named state");}
  }
  if !actor.upgrades.is_empty(){upgrades.insert(actor.name.clone(),std::mem::take(&mut actor.upgrades));}
 }}
 Ok(upgrades)
}
fn prepare_inner(program:&Program,ready:bool)->Result<Prepared>{
 prepare_stage(program,ready,false,None,None)
}
fn default_literal_for_type(ty:&Type)->Result<Expr>{
 match ty.name.as_str(){
  "i8"|"i16"|"i32"|"i64"|"i128"=>Ok(Expr::Integer(0)),
  "u8"|"u16"|"u32"|"u64"|"u128"=>Ok(Expr::UnsignedInteger(0)),
  "f32"|"f64"=>Ok(Expr::Float("0.0".into())),
  "bool"=>Ok(Expr::Boolean(false)),
  "char"=>Ok(Expr::Char('\0')),
  "String"=>Ok(Expr::String(String::new())),
  "Binary"=>Ok(Expr::BinaryLiteral(Vec::new())),
  "Vec"=>Ok(Expr::Call{callee:Box::new(Expr::Variable("vec_new".into())),arguments:Vec::new()}),
  "Map"=>Ok(Expr::Call{callee:Box::new(Expr::Variable("map_new".into())),arguments:Vec::new()}),
  "Option"=>Ok(Expr::Variable("None".into())),
  other=>fail(format!("Actor constructor state field of type {other} has no default placeholder; initialize via a handler or Option<{other}>")),
 }
}

fn expr_mentions_any(expr:&Expr,names:&std::collections::BTreeSet<String>)->bool{
 fn walk(e:&mut Expr,names:&std::collections::BTreeSet<String>,found:&mut bool){
  if *found{return;}
  if let Expr::Variable(n)=e{if names.contains(n){*found=true;return;}}
  celc_parser::ast_walk::children(e,&mut |child|walk(child,names,found));
 }
 let mut found=false;
 let mut clone=expr.clone();
 walk(&mut clone,names,&mut found);
 found
}

fn desugar_actor_constructors(program:&mut Program)->Result<()>{
 let mut ctor_actors:BTreeMap<String,Vec<Parameter>>=BTreeMap::new();
 for item in &mut program.items{
  let Item::Actor(actor)=item else{continue;};
  if actor.params.is_empty(){continue;}
  let params=std::mem::take(&mut actor.params);
  let param_names:std::collections::BTreeSet<String>=params.iter().map(|p|p.name.clone()).collect();
  let mut next_id=1u32;
  for h in &actor.handlers{
   if let Some(id)=h.message_id{next_id=next_id.max(id.saturating_add(1));}
  }
  let mut used_ids:std::collections::BTreeSet<u32>=actor.handlers.iter().filter_map(|h|h.message_id).collect();
  for h in &mut actor.handlers{
   if h.message_id.is_none(){
    while used_ids.contains(&next_id){next_id+=1;}
    h.message_id=Some(next_id);
    used_ids.insert(next_id);
    next_id+=1;
   }
  }
  while used_ids.contains(&next_id){next_id+=1;}
  let init_id=next_id;
  let mut init_body=Vec::new();
  for field in &mut actor.state{
   if expr_mentions_any(&field.initial,&param_names){
    let orig=std::mem::replace(&mut field.initial,default_literal_for_type(&field.ty)?);
    init_body.push(Statement::Expr(Expr::Binary{
     operator:"=".into(),
     left:Box::new(Expr::Field{base:Box::new(Expr::Variable("state".into())),name:field.name.clone()}),
     right:Box::new(orig),
    }));
   }
  }
  init_body.push(Statement::Return(Some(Expr::Boolean(true))));
  actor.handlers.push(Function{
   name:"__cel_ctor_init".into(),
   type_params:Vec::new(),
   type_bounds:Vec::new(),
   where_clause:Vec::new(),
   params:params.clone(),
   output:Some(plain("bool")),
   body:init_body,
   message_id:Some(init_id),
   is_async:false,
   public:false,
  });
  ctor_actors.insert(actor.name.clone(),params);
 }
 if ctor_actors.is_empty(){return Ok(());}

 fn extract_ctor_spawn(expr:&mut Expr,ctor_actors:&BTreeMap<String,Vec<Parameter>>,seq:&mut usize,err:&mut Option<CodegenError>){
  if err.is_some(){return;}
  let inner=match expr{
   Expr::Unary{operator,operand} if operator=="await"=>operand.as_mut(),
   _=>expr,
  };
  if let Expr::Call{callee,arguments}=inner{
   if let Expr::Variable(op)=callee.as_ref(){
    if op=="spawn"||op=="spawn_scoped"{
     if let [Expr::Variable(actor_name)]=arguments.as_slice(){
      if let Some(expected)=ctor_actors.get(actor_name){
       *err=Some(CodegenError(format!("Actor {actor_name} requires {} constructor argument(s): {op}({actor_name}(...))",expected.len())));
       return;
      }
     }
     if let [Expr::Call{callee:actor_callee,arguments:ctor_args}]=arguments.as_mut_slice(){
      if let Expr::Variable(actor_name)=actor_callee.as_ref(){
       let Some(expected)=ctor_actors.get(actor_name) else{
        *err=Some(CodegenError(format!("Actor {actor_name} has no constructor parameters")));
        return;
       };
       if ctor_args.len()!=expected.len(){
        *err=Some(CodegenError(format!("Actor {actor_name} expects {} constructor argument(s), got {}",expected.len(),ctor_args.len())));
        return;
       }
       for a in ctor_args.iter_mut(){extract_ctor_spawn(a,ctor_actors,seq,err);}
       let id=*seq;*seq+=1;
       let ref_name=format!("__cel_ctor_ref_{id}");
       let ref_ty=Type{name:"ActorRef".into(),arguments:vec![plain(actor_name)]};
       let op_owned=op.clone();
       let actor_owned=actor_name.clone();
       let args_owned=std::mem::take(ctor_args);
       let block=vec![
        Statement::Let{
         name:ref_name.clone(),
         ty:Some(ref_ty),
         value:Expr::Call{callee:Box::new(Expr::Variable(op_owned)),arguments:vec![Expr::Variable(actor_owned.clone())]},
        },
        Statement::Expr(Expr::Call{
         callee:Box::new(Expr::Variable("send".into())),
         arguments:vec![
          Expr::Variable(ref_name.clone()),
          Expr::Call{
           callee:Box::new(Expr::Variable(format!("{actor_owned}::__cel_ctor_init"))),
           arguments:args_owned,
          },
         ],
        }),
        Statement::Expr(Expr::Variable(ref_name)),
       ];
       *expr=Expr::Case{
        scrutinee:Box::new(Expr::UnsignedInteger(0)),
        arms:vec![MatchArm{pattern:celc_parser::Pattern::Wildcard,body:block}],
       };
       return;
      }
     }
    }
   }
  }
  celc_parser::ast_walk::children(expr,&mut |child|extract_ctor_spawn(child,ctor_actors,seq,err));
 }

 fn rewrite_block(body:&mut [Statement],ctor_actors:&BTreeMap<String,Vec<Parameter>>,seq:&mut usize,err:&mut Option<CodegenError>){
  for stmt in body.iter_mut(){
   match stmt{
    Statement::Let{value,..}|Statement::Expr(value)=>extract_ctor_spawn(value,ctor_actors,seq,err),
    Statement::Return(Some(value))=>extract_ctor_spawn(value,ctor_actors,seq,err),
    Statement::Block(inner)=>rewrite_block(inner,ctor_actors,seq,err),
    Statement::If{condition,then_body,else_body}=>{
     extract_ctor_spawn(condition,ctor_actors,seq,err);
     rewrite_block(then_body,ctor_actors,seq,err);
     rewrite_block(else_body,ctor_actors,seq,err);
    }
    Statement::While{condition,body:inner}=>{
     extract_ctor_spawn(condition,ctor_actors,seq,err);
     rewrite_block(inner,ctor_actors,seq,err);
    }
    Statement::For{iterable,body:inner,..}=>{
     extract_ctor_spawn(iterable,ctor_actors,seq,err);
     rewrite_block(inner,ctor_actors,seq,err);
    }
    Statement::Match{scrutinee,arms}=>{
     extract_ctor_spawn(scrutinee,ctor_actors,seq,err);
     for arm in arms{rewrite_block(&mut arm.body,ctor_actors,seq,err);}
    }
    Statement::Return(None)|Statement::Break|Statement::Continue=>{}
   }
  }
 }

 let mut err=None;
 let mut seq=0usize;
 for item in &mut program.items{
  match item{
   Item::Function(f)=>rewrite_block(&mut f.body,&ctor_actors,&mut seq,&mut err),
   Item::Actor(a)=>{
    for h in &mut a.handlers{
     rewrite_block(&mut h.body,&ctor_actors,&mut seq,&mut err);
    }
   }
  }
 }
 if let Some(e)=err{return Err(e);}
 Ok(())
}

fn prepare_stage(program:&Program,ready:bool,signatures_only:bool,previous:Option<&Prepared>,shell_entry:Option<&str>)->Result<Prepared>{
 let mut program_owned=program.clone();
 desugar_actor_constructors(&mut program_owned)?;
 // Generic callbacks need typed Actor-operation signatures during inference.
 let deferred=program_owned.items.iter().any(|i|matches!(i,Item::Function(f)if !f.type_params.is_empty()));
 let callable=if deferred||ready{program_owned}else{celc_async_mir::callables::prepare(&program_owned).map_err(|e|CodegenError(e.0))?};
 let expanded=if previous.is_some(){callable}else{crate::select::expand_with_shell_entry(&callable,shell_entry)?};let program=&expanded;
 let actors=program.items.iter().filter_map(|item|match item{Item::Actor(actor)=>Some((actor.name.clone(),actor.clone())),_=>None}).collect::<BTreeMap<_,_>>();
 let rewrite=Rewrite{actors,trusted_operations:previous.map(|p|p.operations.keys().cloned().collect()).unwrap_or_default(),trusted_types:previous.map(|p|p.generated_types.clone()).unwrap_or_default()};let mut result=program.clone();
 let prior_types=previous.map(|p|p.generated_types.clone()).unwrap_or_default();
 let original_types=program.types.iter().map(|t|match t{TypeDecl::Struct(s)=>s.name.clone(),TypeDecl::Enum(e)=>e.name.clone()}).collect::<std::collections::BTreeSet<_>>();
 for definition in &mut result.types{match definition{
  TypeDecl::Struct(decl)=>{if prior_types.contains(&decl.name){continue;}reserved(&decl.name)?;if reserved_type(&decl.name){return fail("Actor capability/exit type is reserved");}decl.fields=decl.fields.iter().map(|p|rewrite.param(p)).collect::<Result<_>>()?;},
  TypeDecl::Enum(decl)=>{if prior_types.contains(&decl.name){continue;}reserved(&decl.name)?;if reserved_type(&decl.name){return fail("Actor capability/exit type is reserved");}for variant in &mut decl.variants{reserved(&variant.name)?;variant.payload=variant.payload.as_ref().map(|ty|rewrite.ty(ty)).transpose()?;}},
 }}
 for item in &mut result.items{match item{
  Item::Function(function)=>{
   if rewrite.trusted_operations.contains(&function.name){continue;}
   if operation(&function.name).is_some(){return fail("reserved local Actor operation name");}
   *function=rewrite.function(function)?;
  },
  Item::Actor(actor)=>{
   reserved(&actor.name)?;actor.params=actor.params.iter().map(|p|rewrite.param(p)).collect::<Result<_>>()?;
   let mut state_env=LocalEnv::default();
   for field in &mut actor.state{
    reserved(&field.name)?;
    if let Some(target)=rewrite.actor_name_from_type(&field.ty){state_env.actors.insert(format!("state.{}",field.name),target);}
    if let Some(req_ty)=rewrite.request_payload_from_type(&field.ty)?{state_env.requests.insert(format!("state.{}",field.name),req_ty);}
    field.ty=rewrite.ty(&field.ty)?;field.initial=rewrite.expr(&field.initial)?;
   }
   actor.handlers=actor.handlers.iter().map(|f|rewrite.function_with_env(f,&state_env)).collect::<Result<_>>()?;
   if !actor.upgrades.is_empty(){return fail("local Actor language profile does not support source upgrade blocks");}
  },
 }}
 let mut operations=BTreeMap::new();let mut signatures=Vec::new();
 result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:NODE_MONITOR_TYPE.into(),public:false,
  fields:["domain","slot"].into_iter().map(|name|Parameter{name:format!("{PREFIX}{name}"),ty:plain("u64")}).collect()}));
 for(name,fields) in [
  ("NodeDown",vec![("node","String"),("connection_id","u64"),("incarnation","u64"),("reason","String")]),
  ("RemoteActorDown",vec![("node","String"),("connection_id","u64"),("incarnation","u64"),("actor_slot","u64"),("actor_generation","u64"),("address_kind","String"),("kind","String"),("reason","String")])
 ]{result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:name.into(),public:false,fields:fields.into_iter().map(|(name,ty)|Parameter{name:name.into(),ty:plain(ty)}).collect()}));}
 for(kind,params,output) in [
  (Kind::MonitorNode,vec![plain("String")],plain(NODE_MONITOR_TYPE)),
  (Kind::NodeDown,vec![plain(NODE_MONITOR_TYPE),plain("u64")],Type{name:"Option".into(),arguments:vec![plain("NodeDown")]}),
  (Kind::DemonitorNode,vec![plain(NODE_MONITOR_TYPE)],plain("bool"))
 ]{
  let name=op_name("node",None,kind);operations.insert(name.clone(),Operation{actor:"node".into(),handler:None,kind});
  signatures.push(Item::Function(signature(name,params.into_iter().enumerate().map(|(index,ty)|Parameter{name:format!("{PREFIX}arg{index}"),ty}).collect(),Some(output))));
 }
 result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:REF_TYPE.into(),public:false,fields:["epoch_hi","epoch_lo","serial"].into_iter()
  .map(|name|Parameter{name:format!("{PREFIX}{name}"),ty:plain("u64")}).collect()}));
 for (kind,params,output) in [(Kind::MakeRef,Vec::new(),plain(REF_TYPE)),(Kind::RefEqual,vec![plain(REF_TYPE),plain(REF_TYPE)],plain("bool"))]{
  let name=op_name("ref",None,kind);operations.insert(name.clone(),Operation{actor:"ref".into(),handler:None,kind});
  signatures.push(Item::Function(signature(name,params.into_iter().enumerate().map(|(index,ty)|Parameter{name:format!("{PREFIX}arg{index}"),ty}).collect(),Some(output))));
 }
 for (kind,params,output) in [
  (Kind::WaitAny,vec![Type{name:"Vec".into(),arguments:vec![plain(REF_TYPE)]},plain("u64")],Type{name:"Result".into(),arguments:vec![Type{name:"Option".into(),arguments:vec![plain("u64")]},plain("String")]}),
  (Kind::WaitAnyShutdown,vec![Type{name:"Vec".into(),arguments:vec![plain(REF_TYPE)]},plain("u64")],Type{name:"Result".into(),arguments:vec![Type{name:"Option".into(),arguments:vec![plain("u64")]},plain("String")]}),
  (Kind::CancelRequest,vec![plain(REF_TYPE)],plain("bool")),
  (Kind::CancelTimer,vec![plain("u64")],plain("bool")),
 ]{
  let name=op_name("ref",None,kind);operations.insert(name.clone(),Operation{actor:"ref".into(),handler:None,kind});
  signatures.push(Item::Function(signature(name,params.into_iter().enumerate().map(|(index,ty)|Parameter{name:format!("{PREFIX}arg{index}"),ty}).collect(),Some(output))));
 }
 for (kind,output) in [(Kind::NodeName,plain("String")),(Kind::Nodes,Type{name:"Vec".into(),arguments:vec![plain("String")]})]{
  let name=op_name("node",None,kind);operations.insert(name.clone(),Operation{actor:"node".into(),handler:None,kind});
  signatures.push(Item::Function(signature(name,Vec::new(),Some(output))));
 }
 for kind in [Kind::ConnectNode,Kind::DisconnectNode]{
  let name=op_name("node",None,kind);operations.insert(name.clone(),Operation{actor:"node".into(),handler:None,kind});
  signatures.push(Item::Function(signature(name,vec![Parameter{name:format!("{PREFIX}name"),ty:plain("String")}],Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]}))));
 }
 result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"NodeInfo".into(),public:false,
  fields:[("node","String"),("connected","bool"),("connection_id","u64"),("incarnation","u64"),("reason","String"),("received_ago_ms","u64"),("sent_heartbeats","u64"),("received_heartbeats","u64"),
   ("reconnect_attempts","u64"),("reconnects","u64"),("retry_in_ms","u64"),("retry_error","String"),
   ("send_credit_frames","u64"),("send_credit_bytes","u64"),("receive_inflight_frames","u64"),("receive_inflight_bytes","u64"),
   ("reply_credit_frames","u64"),("reply_credit_bytes","u64"),("reply_inflight_frames","u64"),("reply_inflight_bytes","u64")].into_iter()
   .map(|(name,ty)|Parameter{name:name.into(),ty:plain(ty)}).collect()}));
 let name=op_name("node",None,Kind::NodeInfo);operations.insert(name.clone(),Operation{actor:"node".into(),handler:None,kind:Kind::NodeInfo});
 signatures.push(Item::Function(signature(name,vec![Parameter{name:format!("{PREFIX}name"),ty:plain("String")}],Some(Type{name:"Option".into(),arguments:vec![plain("NodeInfo")]}))));
 if !rewrite.actors.is_empty(){result.types.push(TypeDecl::Enum(EnumDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"ActorExit".into(),public:false,
  variants:[("Normal",None),("Stopped",None),("Failed",Some(plain("String"))),("Shutdown",None),("NoProcess",None)].into_iter()
   .map(|(name,payload)|EnumVariant{name:name.into(),payload}).collect()}));
  result.types.push(TypeDecl::Enum(EnumDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"CallError".into(),public:false,
   variants:[("Timeout",None),("Stopped",None),("Closed",None),("Full",None),("Failed",Some(plain("String")))].into_iter()
    .map(|(name,payload)|EnumVariant{name:name.into(),payload}).collect()}));
  if !result.items.iter().any(|item|matches!(item,Item::Function(f) if f.name=="call_error")){
   let mk_cmp=|lit:&str|Expr::Binary{operator:"==".into(),left:Box::new(Expr::Variable("reason".into())),right:Box::new(Expr::String(lit.into()))};
   let mk_var=|v:&str|Statement::Return(Some(Expr::Variable(format!("CallError::{v}"))));
   let helper_body=vec![Statement::If{
    condition:mk_cmp("timeout"),then_body:vec![mk_var("Timeout")],
    else_body:vec![Statement::If{
     condition:mk_cmp("stopped"),then_body:vec![mk_var("Stopped")],
     else_body:vec![Statement::If{
      condition:mk_cmp("closed"),then_body:vec![mk_var("Closed")],
      else_body:vec![Statement::If{
       condition:mk_cmp("full"),then_body:vec![mk_var("Full")],
       else_body:vec![Statement::Return(Some(Expr::Call{
        callee:Box::new(Expr::Variable("CallError::Failed".into())),
        arguments:vec![Expr::Variable("reason".into())],
       }))],
      }],
     }],
    }],
   }];
   result.items.push(Item::Function(Function{
    name:"call_error".into(),type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],
    is_async:false,public:false,message_id:None,
    params:vec![Parameter{name:"reason".into(),ty:plain("String")}],
    output:Some(plain("CallError")),body:helper_body,
   }));
  }
  result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"ActorExitSignal".into(),public:false,
   fields:vec![Parameter{name:"actor_id".into(),ty:plain("u64")},Parameter{name:"reason".into(),ty:plain("ActorExit")}]}));
  result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"SupervisionInfo".into(),public:false,
   fields:[("configured","bool"),("strategy","String"),("max_restarts","u64"),("window_ms","u64"),("recent_restarts","u64"),("children","u64"),("running","u64"),("starting","u64"),("backoff","u64"),("failures","u64"),("next_retry_ms","u64")].into_iter()
    .map(|(name,ty)|Parameter{name:name.into(),ty:plain(ty)}).collect()}));
  result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:"ChildInfo".into(),public:false,
   fields:[("phase","String"),("failures","u64"),("retry_in_ms","u64"),("last_error","String")].into_iter().map(|(name,ty)|Parameter{name:name.into(),ty:plain(ty)}).collect()}));
 }
 for actor in rewrite.actors.values(){
  for prefix in [REF_PREFIX,MONITOR_PREFIX,CHILD_PREFIX,REMOTE_PREFIX,REMOTE_MONITOR_PREFIX]{result.types.push(TypeDecl::Struct(StructDecl{type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],name:format!("{prefix}{}",actor.name),public:false,
   fields:vec![Parameter{name:format!("{PREFIX}domain"),ty:plain("u64")},Parameter{name:format!("{PREFIX}slot"),ty:plain("u64")}]}));
  }
  let name=op_name(&actor.name,None,Kind::Spawn);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:None,kind:Kind::Spawn});
  signatures.push(Item::Function(signature(name,Vec::new(),Some(reference(&actor.name)))));
  let name=op_name(&actor.name,None,Kind::SelfRef);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:None,kind:Kind::SelfRef});
  signatures.push(Item::Function(signature(name,Vec::new(),Some(reference(&actor.name)))));
  let name=op_name(&actor.name,None,Kind::Stop);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:None,kind:Kind::Stop});
  signatures.push(Item::Function(signature(name,vec![Parameter{name:format!("{PREFIX}receiver"),ty:reference(&actor.name)}],None)));
  for (kind,parameters,output) in [
   (Kind::SpawnScoped,Vec::new(),Some(reference(&actor.name))),
   (Kind::AdoptScoped,vec![reference(&actor.name)],None),
   (Kind::ControllingProcess,vec![reference(&actor.name),plain("u64")],Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]})),
   (Kind::Remote,vec![plain("String"),plain("String")],Some(Type{name:"Result".into(),arguments:vec![remote(&actor.name),plain("String")]})),
   (Kind::RemoteSpawn,vec![plain("String"),plain("String"),plain("String")],Some(Type{name:"Result".into(),arguments:vec![remote(&actor.name),plain("String")]})),
   (Kind::RemoteStop,vec![remote(&actor.name)],Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]})),
   (Kind::RemoteGroupJoin,vec![remote(&actor.name),plain("String")],Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]})),
   (Kind::RemoteGroupLeave,vec![remote(&actor.name),plain("String")],Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]})),
   (Kind::RemoteGroupMembers,vec![plain("String"),plain("String")],Some(Type{name:"Result".into(),arguments:vec![Type{name:"Vec".into(),arguments:vec![remote(&actor.name)]},plain("String")]})),
   (Kind::MonitorRemote,vec![remote(&actor.name)],Some(remote_monitor(&actor.name))),
   (Kind::RemoteDown,vec![remote_monitor(&actor.name),plain("u64")],Some(Type{name:"Option".into(),arguments:vec![plain("RemoteActorDown")]})),
   (Kind::DemonitorRemote,vec![remote_monitor(&actor.name)],Some(plain("bool"))),
   (Kind::LinkRemote,vec![remote(&actor.name)],Some(plain("bool"))),
   (Kind::UnlinkRemote,vec![remote(&actor.name)],Some(plain("bool"))),
   (Kind::ReceiveRemoteExit,vec![plain("u64")],Some(Type{name:"Option".into(),arguments:vec![plain("RemoteActorDown")]})),
   (Kind::Exit,vec![reference(&actor.name),plain("String")],None),
   (Kind::Monitor,vec![reference(&actor.name)],Some(monitor(&actor.name))),
   (Kind::Down,vec![monitor(&actor.name)],Some(plain("ActorExit"))),
   (Kind::Demonitor,vec![monitor(&actor.name)],Some(plain("bool"))),
   (Kind::Link,vec![reference(&actor.name)],None),(Kind::Unlink,vec![reference(&actor.name)],Some(plain("bool"))),
   (Kind::Supervise,vec![plain("String"),plain("u64"),plain("u64")],Some(child(&actor.name))),
   (Kind::SuperviseShutdown,vec![plain("String"),plain("u64"),plain("u64"),plain("u64")],Some(child(&actor.name))),
   (Kind::Supervision,vec![plain("String"),plain("u64"),plain("u64")],None),
   (Kind::SupervisionBackoff,vec![plain("u64"),plain("u64"),plain("u64"),plain("u64")],None),
   (Kind::SupervisionInfo,Vec::new(),Some(plain("SupervisionInfo"))),
   (Kind::SupervisionDrain,Vec::new(),Some(plain("bool"))),
   (Kind::StopChildren,Vec::new(),Some(plain("u64"))),
   (Kind::Child,vec![child(&actor.name)],Some(reference(&actor.name))),
   (Kind::ChildStatus,vec![child(&actor.name)],Some(Type{name:"Option".into(),arguments:vec![reference(&actor.name)]})),
   (Kind::ChildInfo,vec![child(&actor.name)],Some(plain("ChildInfo"))),
   (Kind::ChildReady,vec![child(&actor.name),plain("u64")],Some(Type{name:"Result".into(),arguments:vec![Type{name:"Option".into(),arguments:vec![reference(&actor.name)]},plain("String")]})),
   (Kind::SetChildShutdown,vec![child(&actor.name),plain("u64")],None),
   (Kind::TerminateChild,vec![child(&actor.name)],Some(plain("bool"))),
   (Kind::RestartChild,vec![child(&actor.name)],Some(reference(&actor.name))),
   (Kind::Unsupervise,vec![child(&actor.name)],None),
   (Kind::Register,vec![reference(&actor.name),plain("String")],Some(plain("bool"))),
   (Kind::Unregister,vec![reference(&actor.name),plain("String")],Some(plain("bool"))),
   (Kind::Whereis,vec![plain("String")],Some(Type{name:"Option".into(),arguments:vec![reference(&actor.name)]})),
   (Kind::TrapExit,vec![plain("bool")],Some(plain("bool"))),
   (Kind::ReceiveExit,Vec::new(),Some(plain("ActorExitSignal"))),
  ]{
   let name=op_name(&actor.name,None,kind);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:None,kind});
   signatures.push(Item::Function(signature(name,parameters.into_iter().enumerate().map(|(index,ty)|Parameter{name:format!("{PREFIX}arg{index}"),ty}).collect(),output)));
  }
  for handler in &actor.handlers{
   let id=handler.message_id.ok_or_else(||CodegenError("local Handler requires stable ID".into()))?;
   if handler.output==Some(Type{name:"Result".into(),arguments:vec![plain("bool"),plain("String")]}){
    let name=op_name(&actor.name,Some(id),Kind::RemoteSpawnStart);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:Some(id),kind:Kind::RemoteSpawnStart});
    let mut parameters=(0..3).map(|index|Parameter{name:format!("{PREFIX}spawn{index}"),ty:plain("String")}).collect::<Vec<_>>();
    parameters.extend(handler.params.iter().map(|param|rewrite.param(param)).collect::<Result<Vec<_>>>()?);
    signatures.push(Item::Function(signature(name,parameters,Some(Type{name:"Result".into(),arguments:vec![remote(&actor.name),plain("String")]}))));
    let name=op_name(&actor.name,Some(id),Kind::SuperviseStart);operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:Some(id),kind:Kind::SuperviseStart});
    let mut parameters=vec![plain("String"),plain("u64"),plain("u64"),plain("u64")].into_iter().enumerate().map(|(index,ty)|Parameter{name:format!("{PREFIX}start{index}"),ty}).collect::<Vec<_>>();
    parameters.extend(handler.params.iter().map(|param|rewrite.param(param)).collect::<Result<Vec<_>>>()?);
    signatures.push(Item::Function(signature(name,parameters,Some(child(&actor.name)))));
   }
   for kind in [Kind::Send,Kind::SendAfter,Kind::Call,Kind::Request,Kind::TryRequest,Kind::RemoteRequest,Kind::Receive,Kind::ReceiveValue,Kind::Post]{
    if matches!(kind,Kind::Request|Kind::TryRequest|Kind::RemoteRequest|Kind::Receive|Kind::ReceiveValue|Kind::Post)&&handler.output.is_none(){continue;}
    let name=op_name(&actor.name,Some(id),kind);
    if operations.insert(name.clone(),Operation{actor:actor.name.clone(),handler:Some(id),kind}).is_some(){return fail("duplicate local Handler ID");}
    let mut params=vec![Parameter{name:format!("{PREFIX}receiver"),ty:if kind==Kind::RemoteRequest{remote(&actor.name)}else{reference(&actor.name)}}];
    if kind==Kind::SendAfter{params.push(Parameter{name:format!("{PREFIX}delay_ms"),ty:plain("u64")});}
    params.extend(handler.params.iter().map(|p|rewrite.param(p)).collect::<Result<Vec<_>>>()?);
    let output=if kind==Kind::Call{handler.output.as_ref().map(|ty|rewrite.ty(ty)).transpose()?}else if kind==Kind::SendAfter{Some(plain("u64"))}else{None};
    let (params,output)=if matches!(kind,Kind::Request|Kind::TryRequest|Kind::RemoteRequest){(params,Some(if kind==Kind::TryRequest{Type{name:"Result".into(),arguments:vec![plain(REF_TYPE),plain("String")]}}else{plain(REF_TYPE)}))}else if kind==Kind::Post{
     (vec![Parameter{name:format!("{PREFIX}receiver"),ty:reference(&actor.name)},Parameter{name:format!("{PREFIX}ref"),ty:plain(REF_TYPE)},
      Parameter{name:format!("{PREFIX}payload"),ty:rewrite.ty(handler.output.as_ref().unwrap())?}],None)
    }else if matches!(kind,Kind::Receive|Kind::ReceiveValue){
     let payload=rewrite.ty(handler.output.as_ref().unwrap())?;
     (vec![Parameter{name:format!("{PREFIX}ref"),ty:plain(REF_TYPE)},Parameter{name:format!("{PREFIX}timeout"),ty:plain("u64")}],
      Some(if kind==Kind::ReceiveValue{payload}else{Type{name:"Result".into(),arguments:vec![Type{name:"Option".into(),arguments:vec![payload]},plain("String")]}}))
    }else{(params,output)};
    let func=if kind==Kind::Send{
     Function{name,type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],is_async:false,public:false,message_id:None,params,output:None,body:Vec::new()}
    }else if matches!(kind,Kind::Request|Kind::Receive)||(kind==Kind::Call&&output.is_some()){
     let call=Expr::Call{callee:Box::new(Expr::Variable(name.clone())),
      arguments:params.iter().map(|param|Expr::Variable(param.name.clone())).collect()};
     Function{name,type_params:Vec::new(),type_bounds:Vec::new(),where_clause:vec![],is_async:false,public:false,message_id:None,params,output,body:vec![Statement::Return(Some(call))]}
    }else{
     signature(name,params,output)
    };
    signatures.push(Item::Function(func));
   }
  }
 }
 // Trusted staging may encounter old declarations again. Require exact
 // agreement; never hide a user duplicate or silently change a wire schema.
 let mut types=BTreeMap::new();let mut unique=Vec::new();
 for declaration in result.types{let name=match &declaration{TypeDecl::Struct(s)=>s.name.clone(),TypeDecl::Enum(e)=>e.name.clone()};
  if let Some(old)=types.get(&name){if !prior_types.contains(&name)||old!=&declaration{return fail(format!("duplicate Actor preparation type: {name}"));}}
  else{types.insert(name,declaration.clone());unique.push(declaration);}
 }result.types=unique;
 for signature in signatures{let Item::Function(function)=&signature else{unreachable!()};
  if rewrite.trusted_operations.contains(&function.name){
   let old=result.items.iter().find_map(|item|match item{Item::Function(f)if f.name==function.name=>Some(f),_=>None}).ok_or_else(||CodegenError("staged operation disappeared".into()))?;
   if old.params!=function.params||old.output!=function.output{return fail(format!("staged Actor signature changed: {}",function.name));}
  }else{result.items.push(signature);}
 }
 let generated_types=result.types.iter().map(|t|match t{TypeDecl::Struct(s)=>s.name.clone(),TypeDecl::Enum(e)=>e.name.clone()}).filter(|name|!original_types.contains(name)||prior_types.contains(name)).collect();
 if signatures_only{return Ok(Prepared{program:std::sync::Arc::new(result),operations,actors:rewrite.actors.keys().cloned().collect(),generated_types,code_changes:BTreeMap::new()});}
 if deferred&&!ready{result=celc_async_mir::callables::prepare(&result).map_err(|e|CodegenError(e.0))?;}
 receive_calls::prepare(&mut result)?;
 if crate::proc_lower::uses_proc_runtime(&result)||crate::proc_lower::has_source_proc_ops(&result){
  crate::proc_lower::pre_monomorphize(&mut result)?;
  receive_calls::prepare(&mut result)?;
 }
 let mut result=if result.items.iter().any(|i|matches!(i,Item::Function(f)if !f.type_params.is_empty()))||celc_mir::monomorphize::nominal::needed(&result){celc_mir::monomorphize::specialize(&result).map_err(|error|CodegenError(error.0))?}else{celc_parser::local_infer::normalize_program(&result).unwrap_or(result)};
 if crate::proc_lower::uses_proc_runtime(&result)||crate::proc_lower::has_source_proc_ops(&result){
  crate::proc_lower::post_specialize(&mut result)?;
  receive_calls::prepare(&mut result)?;
 }
 Ok(Prepared{program:std::sync::Arc::new(result),operations,actors:rewrite.actors.keys().cloned().collect(),generated_types,code_changes:BTreeMap::new()})
}
/// Ordinary Shell helpers share the same implicit suspension fixed point.
pub fn infer_suspension(program:&mut Program)->Result<()>{receive_calls::prepare(program)}
pub(crate) fn suspends(statement:&Statement)->bool{
 fn expr(value:&Expr)->bool{match value{
  Expr::Case{scrutinee,arms}=>expr(scrutinee)||arms.iter().any(|arm|arm.body.iter().any(suspends)),
  Expr::Try(t)=>t.body.iter().any(suspends)||t.of_matcher.as_ref().is_some_and(|(_,e)|expr(e))||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|expr(e))||t.after_body.iter().any(suspends),
  Expr::Unary{operator,operand}=>operator=="await"||expr(operand),
  Expr::Group(value)|Expr::Field{base:value,..}|Expr::Typed{expression:value,..}=>expr(value),
  Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>expr(left)||expr(right),
  Expr::Call{callee,arguments}=>matches!(callee.as_ref(),Expr::Variable(n) if n.starts_with(OP_PREFIX)&&n.contains("_call_"))||expr(callee)||arguments.iter().any(expr),Expr::Record{fields,..}=>fields.iter().any(|(_,value)|expr(value)),
  Expr::Array(values)=>values.iter().any(expr),Expr::Slice{base,start,end}=>expr(base)||start.iter().chain(end).any(|value|expr(value)),
  Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>celc_parser::comprehension::children(value).into_iter().any(expr),_=>false,
 }}
 match statement{
  Statement::Let{value,..}|Statement::Expr(value)=>expr(value),Statement::Return(value)=>value.as_ref().is_some_and(expr),
  Statement::Block(body)=>body.iter().any(suspends),
  // A control input can suspend even when its body is empty.
  Statement::While{condition,body}=>expr(condition)||body.iter().any(suspends),
  Statement::For{iterable,body,..}=>expr(iterable)||body.iter().any(suspends),
  Statement::If{condition,then_body,else_body}=>expr(condition)||then_body.iter().chain(else_body).any(suspends),
  Statement::Match{scrutinee,arms}=>expr(scrutinee)||arms.iter().any(|arm|arm.body.iter().any(suspends)),_=>false,
 }
}
/// Detect source operations before choosing the dynamic suspended entry path.
pub fn uses_operations(program:&Program,configured_runtime:bool)->bool{
 if crate::proc_lower::has_source_proc_ops(program)||crate::proc_lower::uses_proc_runtime(program){return true;}
 // Referencing a synchronous function is a pure value operation. Preserve
 // managed callable execution when the program uses managed types or options.
 let managed_callables=configured_runtime||program.items.iter().any(|item|match item{
  Item::Actor(_)=>true,Item::Function(function)=>function.is_async,
 })||celc_async_mir::shared::needed(program);
 uses_calls(program,&|name,_|
  name=="select"||managed_callables&&name=="fn_ref"||celc_async_mir::shared::operation(name)||operation(name).is_some()||celc_async_mir::builtins::is_builtin(name))
}
pub fn uses_host_driver(program:&Program)->bool{
 uses_calls(program,&|name,_|celc_async_mir::builtins::uses_host_driver(name))
}
/// Node operations also need the scheduled backend to check the node profile.
/// Timers can still run on the lightweight async backend.
pub fn uses_shell_service(program:&Program)->bool{
 use celc_async_mir::builtins;
 uses_calls(program,&|name,_| builtins::uses_host_driver(name) ||
  operation(name).is_some_and(is_remote_operation) ||
  builtins::concurrent_operation(name).is_some() || builtins::is_process(name) ||
  builtins::is_io(name) || builtins::is_socket_control(name))
}
pub fn uses_code_server(program:&Program)->bool{
 uses_calls(program,&|name,_|celc_async_mir::builtins::is_code(name))
}
pub fn uses_select_tasks(program:&Program)->bool{
 uses_calls(program,&|name,args|name=="select"&&crate::select::is_task_selection(args))
}
fn uses_calls(program:&Program,predicate:&impl Fn(&str,&[Expr])->bool)->bool{
 fn scan(expr:&Expr,predicate:&impl Fn(&str,&[Expr])->bool)->bool{
  let visit=|value|scan(value,predicate);
  match expr{
   Expr::Case{scrutinee,arms}=>visit(scrutinee)||arms.iter().any(|arm|body(&arm.body,predicate)),
   Expr::Try(t)=>body(&t.body,predicate)||t.of_matcher.as_ref().is_some_and(|(_,e)|visit(e))||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|visit(e))||body(&t.after_body,predicate),
   Expr::Typed{expression,..}=>visit(expression),
   Expr::Call{callee,arguments}=>celc_parser::runtime_primitives::direct_callee(callee).is_some_and(|name|predicate(name,arguments))||visit(callee)||arguments.iter().any(visit),
   Expr::Unary{operand,..}|Expr::Group(operand)|Expr::Field{base:operand,..}=>visit(operand),
   Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>visit(left)||visit(right),
   Expr::Record{fields,..}=>fields.iter().any(|(_,value)|visit(value)),Expr::Array(values)=>values.iter().any(visit),
   Expr::Slice{base,start,end}=>visit(base)||start.iter().chain(end).any(|value|visit(value)),
   Expr::MapLiteral(_)|Expr::BinaryLiteral(_)|Expr::Comprehension{..}=>celc_parser::comprehension::children(expr).into_iter().any(visit),_=>false,
  }
 }
 fn body(statements:&[Statement],predicate:&impl Fn(&str,&[Expr])->bool)->bool{
  let visit=|value|scan(value,predicate);
  let nested=|statements|body(statements,predicate);
  statements.iter().any(|statement|match statement{
   Statement::Let{value,..}|Statement::Expr(value)=>visit(value),Statement::Return(value)=>value.as_ref().is_some_and(visit),
   Statement::Block(inner)=>nested(inner),Statement::While{condition,body:inner}=>visit(condition)||nested(inner),
   Statement::For{iterable,body:inner,..}=>visit(iterable)||nested(inner),Statement::If{condition,then_body,else_body}=>visit(condition)||nested(then_body)||nested(else_body),
   Statement::Match{scrutinee,arms}=>visit(scrutinee)||arms.iter().any(|arm|nested(&arm.body)),_=>false,
  })
 }
 let visit=|function:&Function|body(&function.body,predicate);
 program.items.iter().any(|item|match item{Item::Function(function)=>visit(function),Item::Actor(actor)=>actor.handlers.iter().any(visit)})||program.impls.iter().any(|i|i.methods.iter().any(visit))||program.traits.iter().any(|t|t.methods.iter().any(|m|visit(&m.function)))
}
