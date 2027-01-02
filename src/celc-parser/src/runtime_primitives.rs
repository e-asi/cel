//! Shared compiler-owned runtime primitive metadata. This crate has no runtime dependency.
//! Effect analysis and async signature injection use the same exact registry.
pub const SLEEP_MS:&str="std::time::sleep_ms";
pub const STORE_OPEN: &str = "std::store::open";
pub const STORE_GET: &str = "std::store::get";
pub const STORE_PUT: &str = "std::store::put";
pub const STORE_REMOVE: &str = "std::store::remove";
pub const STORE_APPEND: &str = "std::store::append";
pub const STORE_READ: &str = "std::store::read";
pub const STORE_SYNC: &str = "std::store::sync";
pub const STORE_CLOSE: &str = "std::store::close";
pub const FS_ABSNAME: &str = "std::fs::absname";
pub const FS_WILDCARD: &str = "std::fs::wildcard";
pub const FS_LIST_DIR: &str = "std::fs::list_dir";
pub const FS_READ_FILE_INFO: &str = "std::fs::read_file_info";
pub const FS_MAKE_DIR: &str = "std::fs::make_dir";
pub const FS_DEL_DIR: &str = "std::fs::del_dir";
pub const FS_DELETE: &str = "std::fs::delete";
pub const FS_RENAME: &str = "std::fs::rename";
pub const FS_ENSURE_DIR: &str = "std::fs::ensure_dir";
pub const FS_IS_REGULAR: &str = "std::fs::is_regular";
pub const FS_IS_DIR: &str = "std::fs::is_dir";
pub const STRONG_RAND_BYTES: &str = "std::crypto::strong_rand_bytes";
pub const WRITE_STDERR: &str = "std::io::write_stderr";
pub const INPUT_LINE: &str = "std::io::get_line";
pub const INPUT_CHARS: &str = "std::io::get_chars";
pub const OS_GETENV: &str = "std::os::getenv";
pub const FILE_OPEN: &str = "std::file::open";
pub const FILE_READ: &str = "std::file::read";
pub const FILE_READ_LINE: &str = "std::file::read_line";
pub const FILE_WRITE: &str = "std::file::write";
pub const FILE_POSITION: &str = "std::file::position";
pub const FILE_SYNC: &str = "std::file::sync";
pub const FILE_CLOSE: &str = "std::file::close";
pub const FS_APPEND:&str="std::fs::append";
pub const FS_APPEND_TEXT:&str="std::fs::append_text";
pub const FS_SIZE:&str="std::fs::size";
pub const FS_READ_RANGE:&str="std::fs::read_range";
pub const TCP_ACTIVE:&str="std::net::tcp_set_active";
pub const TCP_NODELAY:&str="std::net::tcp_nodelay";
pub const TCP_SET_NODELAY:&str="std::net::tcp_set_nodelay";
pub const TCP_RAW_SHUTDOWN:&str="std::net::tcp_read_or_shutdown";
pub const FS_READ:&str="std::fs::read";
pub const FS_READ_TEXT:&str="std::fs::read_text";
pub const FS_WRITE:&str="std::fs::write";
pub const FS_WRITE_TEXT:&str="std::fs::write_text";
pub const TCP_EXCHANGE:&str="std::net::tcp_exchange";
pub const TCP_LISTEN:&str="std::net::tcp_listen";
pub const TLS_LISTEN:&str="std::net::tls_listen";
pub const TLS_CONNECT:&str="std::net::tls_connect";
pub const TLS_CONNECT_CA:&str="std::net::tls_connect_with_ca";
pub const TCP_CONNECT:&str="std::net::tcp_connect";
pub const TCP_ACCEPT:&str="std::net::tcp_accept";
pub const TCP_READ:&str="std::net::tcp_read";
pub const TCP_READ_EXACT:&str="std::net::tcp_read_exact";
pub const TCP_EXACT_SHUTDOWN:&str="std::net::tcp_read_exact_or_shutdown";
pub const TCP_WRITE:&str="std::net::tcp_write";
pub const TCP_WRITE_VECTORED:&str="std::net::tcp_write_vectored";
pub const TCP_CLOSE:&str="std::net::tcp_close";
pub const TCP_LOCAL_ADDR:&str="std::net::tcp_local_addr";
pub const TCP_PEER_ADDR:&str="std::net::tcp_peer_addr";
pub const TCP_READ_FRAME:&str="std::net::tcp_read_frame";
pub const TCP_WRITE_FRAME:&str="std::net::tcp_write_frame";
pub const TCP_READ_FRAMES:&str="std::net::tcp_read_frames";
pub const TCP_WRITE_FRAMES:&str="std::net::tcp_write_frames";
pub const TCP_READ_FRAME2:&str="std::net::tcp_read_frame2";
pub const TCP_WRITE_FRAME2:&str="std::net::tcp_write_frame2";
pub const TCP_READ_LINE:&str="std::net::tcp_read_line";
pub const TCP_WRITE_LINE:&str="std::net::tcp_write_line";
pub const TCP_READ_UNTIL:&str="std::net::tcp_read_until";
pub const TCP_UNTIL_SHUTDOWN:&str="std::net::tcp_read_until_or_shutdown";
pub const DNS_RESOLVE:&str="std::net::resolve";
pub const TCP_ACCEPT_SHUTDOWN:&str="std::net::tcp_accept_or_shutdown";
pub const TCP_FRAME_SHUTDOWN:&str="std::net::tcp_read_frame_or_shutdown";
pub const TCP_FRAME2_SHUTDOWN:&str="std::net::tcp_read_frame2_or_shutdown";
pub const TCP_LINE_SHUTDOWN:&str="std::net::tcp_read_line_or_shutdown";
pub fn observes_shutdown(name:&str)->bool{matches!(timeout_base(name).unwrap_or(name),TCP_RAW_SHUTDOWN|TCP_ACCEPT_SHUTDOWN|TCP_EXACT_SHUTDOWN|TCP_FRAME_SHUTDOWN|TCP_FRAME2_SHUTDOWN|TCP_LINE_SHUTDOWN|TCP_UNTIL_SHUTDOWN)}
pub const PROCESS_ARGS:&str="std::env::args";
pub const MONOTONIC_US:&str="std::time::monotonic_us";
pub const MONOTONIC_NS:&str="std::time::monotonic_ns";
pub const UNIX_MS:&str="std::time::unix_ms";
pub const MONOTONIC_MS:&str="std::time::monotonic_ms";
pub const WAIT_SHUTDOWN:&str="std::process::wait_shutdown";
pub const SHUTDOWN_REQUESTED:&str="std::process::shutdown_requested";
pub const REQUEST_SHUTDOWN:&str="std::process::request_shutdown";
pub fn is_process(name:&str)->bool{matches!(name,MONOTONIC_MS|MONOTONIC_US|MONOTONIC_NS|UNIX_MS|PROCESS_ARGS|WAIT_SHUTDOWN|SHUTDOWN_REQUESTED|REQUEST_SHUTDOWN)}
pub fn is_socket_control(name:&str)->bool{is_local_actor(name)&&name.ends_with("_controlling_process_0")}
pub fn is_local_actor(name:&str)->bool{name.starts_with("__cel_local_op_")}
pub fn is_proc_intrinsic(name:&str)->bool{name.starts_with("__cel_proc_")}
pub fn timeout_base(name:&str)->Option<&str>{let base=name.strip_suffix("_timeout")?;if plain_io(base){Some(base)}else{None}}
/// Look up the untimed HTTP/2, HTTP/3 or WebSocket host operation and its result payload type.
pub fn protocol_signature(name:&str)->Option<(&'static [(&'static str,&'static str)], &'static str)>{
 let (module,op)=name.strip_prefix("std::")?.split_once("::")?;
 match module {
  "http2"|"http3"=>HTTP_OPS,
  "ws"=>WS_OPS,
  "udp"=>UDP_OPS,
  "port"=>PORT_OPS,
  "fs_watch"=>FS_WATCH_OPS,
  _=>return None,
 }.iter().find(|(key,_,_)|*key==op).map(|(_,args,result)|(*args,*result))
}
pub type ProtocolOp=(&'static str,&'static [(&'static str,&'static str)],&'static str);
pub const PORT_OPS:&[ProtocolOp]=&[
 ("open",&[("command","String"),("args","Vec<String>"),("framing","String")],"u64"),
 ("send",&[("port","u64"),("data","Binary")],"bool"),
 ("close_stdin",&[("port","u64")],"bool"),
 ("recv",&[("port","u64")],"Binary"),
 ("exit_status",&[("port","u64")],"String"),
 ("os_pid",&[("port","u64")],"u64"),
 ("close",&[("port","u64")],"bool"),
 ("run",&[("command","String"),("args","Vec<String>"),("stdin","String")],"Vec<String>"),
];
pub const FS_WATCH_OPS:&[ProtocolOp]=&[
 ("open",&[("mode","String"),("debounce_ms","u64"),("poll_interval_ms","u64")],"u64"),
 ("set_filter",&[("handle","u64"),("flags","u64"),("rules","Vec<String>")],"bool"),
 ("watch",&[("handle","u64"),("path","String"),("recursive","bool")],"bool"),
 ("unwatch",&[("handle","u64"),("path","String")],"bool"),
 ("recv",&[("handle","u64")],"Vec<Binary>"),
 ("backend",&[("handle","u64")],"String"),
 ("platform_info",&[],"String"),
 ("watched_count",&[("handle","u64")],"u64"),
 ("inject_overflow",&[("handle","u64")],"bool"),
 ("close",&[("handle","u64")],"bool"),
];
pub const UDP_OPS:&[ProtocolOp]=&[
 ("open",&[("port","u64"),("ip","String")],"u64"),
 ("local_addr",&[("socket","u64")],"{String,u64}"),
 ("send",&[("socket","u64"),("ip","String"),("port","u64"),("data","Binary")],"u64"),
 ("recv",&[("socket","u64"),("limit","u64")],"{String,u64,Binary}"),
 ("close",&[("socket","u64")],"bool"),
];
pub const HTTP_OPS:&[ProtocolOp]=&[
 ("listen",&[("address","String"),("certificate","String"),("key","String")],"u64"),
 ("local_addr",&[("listener","u64")],"String"),
 ("connect",&[("address","String"),("server_name","String"),("ca","String")],"u64"),
 ("accept",&[("listener","u64")],"u64"),
 ("request",&[("session","u64"),("method","String"),("uri","String"),("headers","Vec<Binary>"),("body","Binary")],"Vec<Binary>"),
 ("accept_request",&[("session","u64")],"u64"),
 ("read_request",&[("request","u64")],"Vec<Binary>"),
 ("respond",&[("request","u64"),("status","u64"),("headers","Vec<Binary>"),("body","Binary")],"bool"),
 ("close",&[("handle","u64")],"bool"),
];
pub const WS_OPS:&[ProtocolOp]=&[
 ("connect_protocols",&[("address","String"),("uri","String"),("ca","String"),("protocols","Vec<String>")],"u64"),
 ("accept_protocols",&[("listener","u64"),("protocols","Vec<String>")],"u64"),
 ("handshake_info",&[("session","u64")],"Vec<Binary>"),
 ("listen",&[("address","String"),("certificate","String"),("key","String")],"u64"),
 ("local_addr",&[("listener","u64")],"String"),
 ("connect",&[("address","String"),("uri","String"),("ca","String")],"u64"),
 ("accept",&[("listener","u64")],"u64"),
 ("recv",&[("session","u64")],"Vec<Binary>"),
 ("send",&[("session","u64"),("opcode","u64"),("body","Binary")],"bool"),
 ("close",&[("handle","u64")],"bool"),
];
pub fn plain_io(name:&str)->bool{protocol_signature(name).is_some()||is_socket_base(name)||matches!(name,WRITE_STDERR|INPUT_LINE|INPUT_CHARS|OS_GETENV|FILE_OPEN|FILE_READ|FILE_READ_LINE|FILE_WRITE|FILE_POSITION|FILE_SYNC|FILE_CLOSE|STORE_OPEN|STORE_GET|STORE_PUT|STORE_REMOVE|STORE_APPEND|STORE_READ|STORE_SYNC|STORE_CLOSE|FS_ABSNAME|FS_WILDCARD|FS_LIST_DIR|FS_READ_FILE_INFO|FS_MAKE_DIR|FS_DEL_DIR|FS_DELETE|FS_RENAME|FS_ENSURE_DIR|FS_IS_REGULAR|FS_IS_DIR|STRONG_RAND_BYTES|FS_READ|FS_READ_TEXT|FS_WRITE|FS_WRITE_TEXT|FS_APPEND|FS_APPEND_TEXT|FS_SIZE|FS_READ_RANGE|TCP_EXCHANGE|DNS_RESOLVE)}
fn is_socket_base(name:&str)->bool{matches!(name,TCP_ACTIVE|TCP_NODELAY|TCP_SET_NODELAY|TCP_RAW_SHUTDOWN|TCP_ACCEPT_SHUTDOWN|TCP_FRAME_SHUTDOWN|TCP_FRAME2_SHUTDOWN|TCP_LINE_SHUTDOWN|TCP_UNTIL_SHUTDOWN|TCP_LISTEN|TLS_LISTEN|TLS_CONNECT|TLS_CONNECT_CA|TCP_CONNECT|TCP_ACCEPT|TCP_READ|TCP_READ_EXACT|TCP_EXACT_SHUTDOWN|TCP_WRITE|TCP_WRITE_VECTORED|TCP_CLOSE|TCP_LOCAL_ADDR|TCP_PEER_ADDR|TCP_READ_FRAME|TCP_WRITE_FRAME|TCP_READ_FRAMES|TCP_WRITE_FRAMES|TCP_READ_FRAME2|TCP_WRITE_FRAME2|TCP_READ_LINE|TCP_WRITE_LINE|TCP_READ_UNTIL)}
pub fn is_socket(name:&str)->bool{is_socket_base(timeout_base(name).unwrap_or(name))}
pub fn is_io(name:&str)->bool{plain_io(name)||timeout_base(name).is_some()}
mod atomic;
mod mutex;
mod bag_table;
mod cache_table;
mod ordered_set_table;
mod process_dict;
mod zset_table;
mod ets;
mod table;
const PG_OPS:&[ProtocolOp]=&[
 ("self_pid",&[],"{String,u64,u64}"),
 ("start",&[("scope","atom")],"bool"),
 ("join",&[("scope","atom"),("group","String"),("pid","Vec<u64>")],"bool"),
 ("leave",&[("scope","atom"),("group","String"),("pid","Vec<u64>")],"bool"),
 ("members",&[("scope","atom"),("group","String")],"Vec<{String,u64,u64}>"),
 ("local_members",&[("scope","atom"),("group","String")],"Vec<u64>"),
 ("local_groups",&[("scope","atom")],"Vec<String>"),
 ("groups",&[("scope","atom")],"Vec<String>"),
 ("monitor",&[("scope","atom"),("group","String")],"{u64,Vec<{String,u64,u64}>}"),
 ("monitor_scope",&[("scope","atom")],"{u64,Vec<{String,Vec<{String,u64,u64}>}>}"),
 ("poll",&[("reference","u64")],"Option<{String,String,{String,u64,u64},u64}>"),
 ("demonitor",&[("reference","u64")],"bool"),
];
const LOGGER_OPS: &[ProtocolOp] = &[
 ("add",&[("id","String"),("minimum","u64"),("kind","u64"),("handle","u64")],"bool"),
 ("remove",&[("id","String")],"bool"),
 ("targets",&[("level","u64")],"Vec<{u64,u64}>"),
];
const SYS_OPS:&[ProtocolOp]=&[
 ("get_status",&[("actor","u64")],"String"),
 ("suspend",&[("actor","u64")],"bool"),
 ("resume",&[("actor","u64")],"bool"),
 ("is_suspended",&[("actor","u64")],"bool"),
 ("trace",&[("actor","u64"),("enabled","bool")],"bool"),
 ("get_state_summary",&[("actor","u64")],"String"),
 ("which_children",&[("parent","u64")],"Vec<{u64,u64,String}>"),
 ("count_children",&[("parent","u64")],"{u64,u64}"),
];
const PERSISTENT_OPS: &[ProtocolOp] = &[
 ("get",&[("key","Binary")],"Option<Binary>"),
 ("put",&[("key","Binary"),("value","Binary")],"bool"),
 ("erase",&[("key","Binary")],"bool"),
 ("entries",&[],"Vec<{Binary, Binary}>"),
 ("info",&[],"{u64,u64}"),
];
pub const CONCURRENT: &[(&str, &[ProtocolOp])] = &[("atomic",atomic::OPS),("mutex",mutex::OPS),("ets",ets::OPS),("table",table::OPS),("ordered_set_table",ordered_set_table::OPS),("bag_table",bag_table::OPS),("duplicate_bag_table",bag_table::OPS),("zset_table",zset_table::OPS),("cache_table",cache_table::OPS),("process_dict",process_dict::OPS),("persistent_term",PERSISTENT_OPS),("sys",SYS_OPS),("pg",PG_OPS),("logger",LOGGER_OPS)];
/// In-memory effects scoped to a scheduled Actor or its group.
pub fn concurrent_operation(name:&str)->Option<(&str,&str,&'static str)>{
 let (module,op)=name.strip_prefix("std::")?.split_once("::")?;
 let (_,ops)=CONCURRENT.iter().find(|(candidate,_)|*candidate==module)?;
 ops.iter().find(|(candidate,_,_)|*candidate==op).map(|(_,_,result)|(module,op,*result))
}
pub const CODE_APPLY: &str = "std::code::apply";
pub type CodeOperation = (&'static str, &'static [(&'static str, &'static str)], &'static str);
pub const CODE_OPERATIONS: &[CodeOperation] = &[
 ("std::code::add_patha",&[("directory","String")],"bool"),
 ("std::code::add_pathz",&[("directory","String")],"bool"),
 ("std::code::del_path",&[("directory","String")],"bool"),
 ("std::code::get_path",&[],"Vec<String>"),
 ("std::code::which",&[("module","String")],"String"),
 ("std::code::is_loaded",&[("module","String")],"bool"),
 ("std::code::all_loaded",&[],"Vec<String>"),
 ("std::code::load_file",&[("module","String")],"String"),
 ("std::code::ensure_loaded",&[("module","String")],"String"),
 ("std::code::apply",&[("module","atom"),("function","atom"),("arguments","Vec<Term>")],"Term"),
 ("std::code::function_exported",&[("module","String"),("function","String"),("arity","u64")],"bool"),
 ("std::code::exports",&[("module","String")],"Vec<String>"),
 ("std::code::load_source",&[("module","String"),("source","String")],"String"),
 ("std::code::load_binary",&[("module","String"),("filename","String"),("ccm","Binary")],"String"),
 ("std::code::atomic_load",&[("modules","Vec<{String,String,Binary}>")],"Vec<String>"),
 ("std::code::atomic_load_files",&[("modules","Vec<String>")],"Vec<String>"),
 ("std::code::compile_source",&[("module","String"),("filename","String"),("source","String"),("include_dirs","Vec<String>"),("flags","u64")],"{String,Binary}"),
 ("std::code::compile_files",&[("items","Vec<{String,String,String,Vec<String>,u64}>")],"Vec<{String,Binary}>"),
 ("std::code::soft_purge",&[("module","String")],"bool"),
 ("std::code::eval",&[("source","String")],"String"),
];
pub fn is_code(name:&str)->bool{name.starts_with("std::code::")&&CODE_OPERATIONS.iter().any(|(op,_,_)|*op==name)}
pub const OBSERVER_LISTEN:&str="std::observer::listen";
pub const OBSERVER_STOP:&str="std::observer::stop";
pub fn uses_host_driver(name:&str)->bool{matches!(name,OBSERVER_LISTEN|OBSERVER_STOP)||is_code(name)}
pub fn is_builtin(name:&str)->bool{uses_host_driver(name)||name==SLEEP_MS||is_io(name)||is_process(name)||concurrent_operation(name).is_some()}

/// Returns true for runtime primitives that never suspend the calling Actor.
pub fn is_non_blocking_primitive(name:&str)->bool{
 if matches!(name,MONOTONIC_MS|MONOTONIC_US|MONOTONIC_NS|UNIX_MS|SHUTDOWN_REQUESTED|REQUEST_SHUTDOWN|PROCESS_ARGS){
  return true;
 }
 if let Some((module,op,_))=concurrent_operation(name){
  return !(module=="mutex"&&matches!(op,"lock"|"lock_timeout"));
 }
 matches!(actor_operation(name),Some(ActorOperation::Send|ActorOperation::MakeRef|ActorOperation::RefEqual|ActorOperation::SelfRef|ActorOperation::Whereis))
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ActorOperation{NodeInfo,NodeName,Nodes,ConnectNode,DisconnectNode,MonitorNode,NodeDown,DemonitorNode,MonitorRemote,RemoteDown,DemonitorRemote,LinkRemote,UnlinkRemote,ReceiveRemoteExit,RemoteSpawn,RemoteSpawnStart,RemoteStop,RemoteGroupJoin,RemoteGroupLeave,RemoteGroupMembers,Remote,RemoteRequest,Spawn,Send,SendAfter,CancelTimer,Call,Request,TryRequest,Receive,WaitAny,WaitAnyShutdown,CancelRequest,Post,MakeRef,RefEqual,SelfRef,Stop,SpawnScoped,AdoptScoped,ReceiveValue,ControllingProcess,Exit,Monitor,Down,Demonitor,Link,Unlink,Supervise,SuperviseShutdown,SuperviseStart,Supervision,SupervisionDrain,SupervisionBackoff,SupervisionInfo,StopChildren,Child,ChildStatus,ChildInfo,ChildReady,SetChildShutdown,TerminateChild,RestartChild,Unsupervise,Register,Unregister,Whereis,TrapExit,ReceiveExit}
pub fn actor_operation(name:&str)->Option<ActorOperation>{Some(match name{
 "remote"=>ActorOperation::Remote,"remote_request"=>ActorOperation::RemoteRequest,
 "node_name"=>ActorOperation::NodeName,"nodes"=>ActorOperation::Nodes,"node_info"=>ActorOperation::NodeInfo,
 "connect_node"=>ActorOperation::ConnectNode,"disconnect_node"=>ActorOperation::DisconnectNode,
 "monitor_node"=>ActorOperation::MonitorNode,"node_down"=>ActorOperation::NodeDown,"demonitor_node"=>ActorOperation::DemonitorNode,
 "monitor_remote"=>ActorOperation::MonitorRemote,"remote_down"=>ActorOperation::RemoteDown,"demonitor_remote"=>ActorOperation::DemonitorRemote,
 "link_remote"=>ActorOperation::LinkRemote,"unlink_remote"=>ActorOperation::UnlinkRemote,"receive_remote_exit"=>ActorOperation::ReceiveRemoteExit,
 "remote_spawn"=>ActorOperation::RemoteSpawn,"remote_spawn_start"=>ActorOperation::RemoteSpawnStart,"remote_stop"=>ActorOperation::RemoteStop,
 "remote_group_join"=>ActorOperation::RemoteGroupJoin,"remote_group_leave"=>ActorOperation::RemoteGroupLeave,"remote_group_members"=>ActorOperation::RemoteGroupMembers,
 "spawn_scoped"=>ActorOperation::SpawnScoped,"adopt_scoped"=>ActorOperation::AdoptScoped,"task_result"=>ActorOperation::ReceiveValue,"spawn"=>ActorOperation::Spawn,"send"=>ActorOperation::Send,"send_after"=>ActorOperation::SendAfter,"cancel_timer"=>ActorOperation::CancelTimer,"call"=>ActorOperation::Call,"try_request"=>ActorOperation::TryRequest,"request"=>ActorOperation::Request,"receive"=>ActorOperation::Receive,
 "wait_any"=>ActorOperation::WaitAny,"wait_any_or_shutdown"=>ActorOperation::WaitAnyShutdown,"cancel_request"=>ActorOperation::CancelRequest,"post"=>ActorOperation::Post,"make_ref"=>ActorOperation::MakeRef,"ref_eq"=>ActorOperation::RefEqual,"self"=>ActorOperation::SelfRef,"stop"=>ActorOperation::Stop,
 "controlling_process"=>ActorOperation::ControllingProcess,"exit"=>ActorOperation::Exit,"monitor"=>ActorOperation::Monitor,"down"=>ActorOperation::Down,"demonitor"=>ActorOperation::Demonitor,
 "link"=>ActorOperation::Link,"unlink"=>ActorOperation::Unlink,"supervise"=>ActorOperation::Supervise,"child"=>ActorOperation::Child,"unsupervise"=>ActorOperation::Unsupervise,
 "supervision_drain"=>ActorOperation::SupervisionDrain,"supervision"=>ActorOperation::Supervision,"supervision_info"=>ActorOperation::SupervisionInfo,"stop_children"=>ActorOperation::StopChildren,
 "supervise_start"=>ActorOperation::SuperviseStart,"supervision_backoff"=>ActorOperation::SupervisionBackoff,"child_info"=>ActorOperation::ChildInfo,"child_ready"=>ActorOperation::ChildReady,"set_child_shutdown"=>ActorOperation::SetChildShutdown,
 "child_status"=>ActorOperation::ChildStatus,"terminate_child"=>ActorOperation::TerminateChild,"restart_child"=>ActorOperation::RestartChild,
 "register"=>ActorOperation::Register,"unregister"=>ActorOperation::Unregister,"whereis"=>ActorOperation::Whereis,
 "trap_exit"=>ActorOperation::TrapExit,"receive_exit"=>ActorOperation::ReceiveExit,_=>return None,
})}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SourceEffect{
    /// Fast submission does not suspend, but still accesses runtime state.
    ActorSubmission,
    /// May need the managed continuation/effect driver.
    Managed,
    /// Compiler-reserved operation intentionally disabled.
    Disabled,
}
pub fn disabled_shared(name:&str)->bool{
    matches!(name,"shared_new"|"shared_get"|"shared_set"|"shared_swap"|"shared_add"|"shared_close")
}
pub fn source_effect(name:&str)->Option<SourceEffect>{
    if disabled_shared(name){return Some(SourceEffect::Disabled);}
    if is_builtin(name)||matches!(name,"select"|"receive_call"){return Some(SourceEffect::Managed);}
    match actor_operation(name){
        Some(ActorOperation::Send|ActorOperation::Request)=>Some(SourceEffect::ActorSubmission),
        Some(_)=>Some(SourceEffect::Managed),
        None=>None,
    }
}
/// Transparent grouping/type wrappers must not hide a direct call.
pub fn direct_callee(mut expr:&super::Expr)->Option<&str>{
    loop{
        match expr{
            super::Expr::Variable(name)=>return Some(name),
            super::Expr::Group(inner)|super::Expr::Typed{expression:inner,..}=>expr=inner,
            _=>return None,
        }
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn primitive_classification_uses_exact_registered_signatures(){
        for name in [SLEEP_MS,FS_SIZE,WAIT_SHUTDOWN,"std::net::tcp_read_timeout","std::table::get","std::atomic::load_u64","try_request","receive_call","monitor"]{
            assert_eq!(source_effect(name),Some(SourceEffect::Managed),"{name}");
        }
        assert_eq!(source_effect("request"),Some(SourceEffect::ActorSubmission));
        assert_eq!(source_effect("send"),Some(SourceEffect::ActorSubmission));
        assert_eq!(source_effect("shared_get"),Some(SourceEffect::Disabled));
        assert_eq!(source_effect("std::fs::not_a_real_primitive"),None);
    }
}
