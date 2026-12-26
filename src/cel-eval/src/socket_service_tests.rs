use super::*;
use std::{io::{Read,Write},net::TcpListener,time::{Duration,Instant}};
fn config()->resident::Config{let mut config=resident::Config::default();config.runtime.io=Some(cel_nested_vm::std_io::Config::default());config}
fn value(session:&mut resident::Session,source:&str)->celc_mir::sum_layout::Value{let result=session.request(source).unwrap();assert_eq!(result.outcome.error,None);result.outcome.reply.unwrap()}
#[test]
fn packet4_permission_is_checked_after_inline_lowering(){
 for callee in ["std::net::tcp_read_frames","std_node_message:recv_batch"]{
  let source=format!(r#"import std.node_message.
  actor Reader{{Run(socket:u64):Result<Option<Vec<Binary>>,String> -> return {callee}(socket,1024,8).}}"#);
  let runtime=Runtime{actor:Some(ActorEntry{actor:"Reader".into(),handler:"Run".into(),arguments:vec!["1".into()]}),check_only:true,..Default::default()};
  let Err(errors)=evaluate_with_runtime(&source,Mode::Program,Options::default(),runtime.clone())else{panic!("{callee} must require I/O permission")};
  assert_eq!(errors[0].code,"E_IO_DISABLED");
  let allowed=evaluate_with_runtime(&source,Mode::Program,Options::default(),Runtime{io:Some(Default::default()),..runtime}).unwrap();
  assert!(allowed.checked_only);
 }
}
#[test]
fn ordinary_actor_output_limit_rejects_print_before_the_next_effect(){
 let root=std::env::temp_dir().join(format!("cel-actor-output-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
 std::fs::create_dir(&root).unwrap();
 let file=root.join("side-effect.txt");
 std::fs::write(&file,"").unwrap();
 let source=r#"actor Worker{Log():Result<u64,String> -> print("123456"),return std::fs::append_text("side-effect.txt","x").}
 main():Result<u64,String> -> worker=spawn(Worker),a=call(worker,Worker::Log())?,b=call(worker,Worker::Log())?,return Ok(a+b)."#;
 let io=cel_nested_vm::std_io::Config{root:root.clone(),..Default::default()};
 let result=evaluate_with_runtime(source,Mode::Program,Options{max_output_bytes:8,..Default::default()},Runtime{io:Some(io),..Default::default()}).unwrap();
 let effects=std::fs::read(&file).unwrap();
 std::fs::remove_file(file).unwrap();
 std::fs::remove_dir(root).unwrap();
 assert_eq!(result.outcome.error,Some(cel_nested_vm::eval::Error::OutputExceeded));
 assert_eq!(result.outcome.output,b"123456");
 assert_eq!(effects,b"x");
}
#[test]
fn direct_message_batches_run_through_the_cer_socket_driver(){
 use celc_mir::sum_layout::Value;
 let source=r#"import std.node_message.
 actor Node {
  Run(address:String):Result<u64,String> ->
   socket=std::net::tcp_connect(address)?,
   frames:Vec<Binary>=vec_new(),
   vec_push(frames,<<1,2,3>>),
   vec_push(frames,<<>>),
   written=std_node_message:send_batch_timeout(socket,frames,1000)?,
   received:u64=0,
   while true {
    case std_node_message:recv_batch_timeout(socket,128,8,1000)? of
     Some(batch) -> begin received+=len(batch) end;
     None -> begin break end
    end
   },
   std::net::tcp_close(socket)?,
   return Ok(written+received)
  .
 }"#;
 let listener=TcpListener::bind("127.0.0.1:0").unwrap();
 let address=listener.local_addr().unwrap();
 let peer=std::thread::spawn(move||{
  let(mut socket,_)=listener.accept().unwrap();
  socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let mut wire=[0;11];socket.read_exact(&mut wire).unwrap();
  assert_eq!(&wire,b"\0\0\0\x03\x01\x02\x03\0\0\0\0");
  socket.write_all(&wire).unwrap();
  socket.shutdown(std::net::Shutdown::Write).unwrap();
 });
 let mut session=resident::Plan::compile(source,"Node",config()).unwrap().start().unwrap();
 assert_eq!(value(&mut session,&format!("Run(\"{address}\")")),Value::Ok(Box::new(Value::U64(5))));
 peer.join().unwrap();
}
#[test]
fn cer_service_socket_handles_are_vm_scoped_and_actor_stop_closes_owned_listener(){
 use celc_mir::sum_layout::Value;
 let source=r#"actor SocketOwner{async Open():u64 -> case await std::net::tcp_listen("127.0.0.1:0") of Ok(socket) -> begin return socket end; Err(error) -> begin return 0 end end.}
 actor Control{state{owner:Option<ActorRef<SocketOwner>>=None}
 async Open():u64 -> owner:ActorRef<SocketOwner>=await spawn(SocketOwner),state.owner=Some(owner),return await call(owner,SocketOwner::Open()).
 async Address(socket:u64):Result<String,String> -> return await std::net::tcp_local_addr(socket).
 async Stop() -> case clone(state.owner) of Some(owner) -> begin await stop(owner,SocketOwner),state.owner=None end; None -> begin end end.}"#;
 let mut a=resident::Plan::compile(source,"Control",config()).unwrap().start().unwrap();let mut b=resident::Plan::compile(source,"Control",config()).unwrap().start().unwrap();
 let Value::U64(handle)=value(&mut a,"Open()")else{panic!("handle")};assert_ne!(handle,0);
 let Value::U64(other)=value(&mut b,"Open()")else{panic!("handle")};assert_ne!(other,handle);
 assert!(matches!(value(&mut b,&format!("Address({handle})")),Value::Err(_)));
 let Value::Ok(address)=value(&mut a,&format!("Address({handle})"))else{panic!("address")};let Value::Text(address)=*address else{panic!("String")};
 let result=a.request("Stop()").unwrap();assert_eq!(result.outcome.error,None);
 let until=Instant::now()+Duration::from_secs(1);loop{match TcpListener::bind(&address){Ok(listener)=>{drop(listener);break;},Err(_)=>{assert!(Instant::now()<until,"stopped owner leaked listener");std::thread::sleep(Duration::from_millis(2));}}}
 assert!(matches!(value(&mut a,&format!("Address({handle})")),Value::Err(_)));a.shutdown();b.shutdown();
}
#[test]
fn cer_service_existing_file_and_exchange_effects_share_the_socket_driver(){
 use celc_mir::sum_layout::Value;
 let root=std::env::temp_dir().join(format!("cel-cer-service-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));std::fs::create_dir(&root).unwrap();
 let mut config=config();config.runtime.io.as_mut().unwrap().root=root.clone();
 let source=r#"actor Io{
 async Save():Result<String,String> -> await std::fs::write_text("message.txt","kept"),return await std::fs::read_text("message.txt",64).
 async Exchange(address:String):Result<Binary,String> -> return await std::net::tcp_exchange(address,<<112,105,110,103>>,64).}"#;
 let mut session=resident::Plan::compile(source,"Io",config).unwrap().start().unwrap();assert_eq!(value(&mut session,"Save()"),Value::Ok(Box::new(Value::Text("kept".into()))));
 let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();let peer=std::thread::spawn(move||{let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();let mut bytes=vec![];socket.read_to_end(&mut bytes).unwrap();assert_eq!(bytes,b"ping");socket.write_all(b"pong").unwrap();});
 assert_eq!(value(&mut session,&format!("Exchange(\"{address}\")")),Value::Ok(Box::new(Value::Bytes(b"pong".to_vec().into()))));peer.join().unwrap();session.shutdown();std::fs::remove_file(root.join("message.txt")).unwrap();std::fs::remove_dir(root).unwrap();
}
