use super::*;
use std::sync::{Arc,atomic::AtomicBool};
use celc_mir::sum_layout::Value;

#[test]
fn std_network_modules_exchange_packets_and_http_on_one_tcp_stream() {
    let source = r#"
        main(): Result<bool, String> ->
            addresses = std_dns:resolve_timeout("localhost", 80, 2000)?,
            assert(len(addresses) > 0),
            listener = std_tcp:listen_timeout("127.0.0.1:0", 2000)?,
            address = std_tcp:sockname(listener)?,
            client = std_tcp:connect_timeout(address, 2000)?,
            server = std_tcp:accept_timeout(listener, 2000)?,
            peer = std_tcp:peername(server)?,
            assert(str_contains(peer, "127.0.0.1:")),
            assert(std_tcp:send_packet_timeout(client, std_tcp::Packet::Packet2, <<7, 8>>, 2000)? == 2),
            packet = std_tcp:recv_packet_or_shutdown_timeout(server, std_tcp::Packet::Packet2, 64, 2000)?,
            assert(case packet of Some(<<7, 8>>) -> true; _ -> false end),
            assert(std_tcp:send_packet_timeout(server, std_tcp::Packet::Packet4, <<>>, 2000)? == 0),
            empty = std_tcp:recv_packet(client, std_tcp::Packet::Packet4, 64)?,
            assert(case empty of Some(<<>>) -> true; _ -> false end),
            std_http1:send_request(client, "POST", "/echo", "localhost", std_json:parse("{}")?, <<1, 2>>, 2000)?,
            request = std_http1:recv_request_head(server, 2000)?,
            assert(std_option:is_some(request)),
            request_body = std_tcp:recv_exact_timeout(server, 2, 2000)?,
            assert(case request_body of <<1, 2>> -> true; _ -> false end),
            std_http1:send_response(server, 200, std_json:parse("{}")?, <<2, 1>>, 2000)?,
            response = std_http1:recv_response_head(client, 2000)?,
            assert(std_option:is_some(response)),
            response_body = std_tcp:recv_exact_timeout(client, 2, 2000)?,
            assert(case response_body of <<2, 1>> -> true; _ -> false end),
            assert(std_tcp:close(client)?),
            assert(std_tcp:close(server)?),
            return std_tcp:close(listener)
        .
    "#;
    let runtime = Runtime { io: Some(Default::default()), ..Default::default() };
    let result = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime)
        .unwrap_or_else(|diagnostics| panic!("{diagnostics:?}"));
    assert_eq!(result.outcome.error, None);
    assert_eq!(result.outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn service_lifecycle_arguments_and_shutdown_are_service_scoped_without_io(){
 let context=cel_nested_vm::process::Context::new(vec!["hello world".into(),"你好".into(),"--json".into()],Arc::new(AtomicBool::new(false))).unwrap();
 let other=cel_nested_vm::process::Context::default();
 let runtime=Runtime{process:context.clone(),..Default::default()};
 let source=r#"actor Signal{async Notify() -> await std::time::sleep_ms(5),await std::process::request_shutdown().}
 async main():Vec<String> -> values:Vec<String>=await std::env::args(),signal:ActorRef<Signal>=await spawn(Signal),
 await send(signal,Signal::Notify()),await std::process::wait_shutdown(),assert(await std::process::shutdown_requested()),await stop(signal,Signal),return values."#;
 let result=evaluate_with_runtime(source,Mode::Program,Options::default(),runtime).unwrap();
 assert_eq!(result.outcome.error,None);assert_eq!(result.outcome.reply,Some(Value::Vector{elements:vec![Value::Text("hello world".into()),Value::Text("你好".into()),Value::Text("--json".into())].into(),capacity:3}));
 assert!(context.requested());assert!(!other.requested());
 assert!(cel_nested_vm::process::Context::new(vec!["\0".into()],Arc::new(AtomicBool::new(false))).is_err());
 assert!(cel_nested_vm::process::Context::new(vec!["x".repeat(4097)],Arc::new(AtomicBool::new(false))).is_ok());
}
#[test]
fn service_lifecycle_only_controller_can_transfer_and_final_owner_exit_releases_socket(){
 let source=r#"actor Holder{
 async Open():u64 -> case await std::net::tcp_listen("127.0.0.1:0") of Ok(socket) -> begin return socket end; Err(error) -> begin return 0 end end.
 async Give(target:ActorRef<Holder>,socket:u64):Result<bool,String> -> return await controlling_process(target,Holder,socket).}
 async main():String ->
 first:ActorRef<Holder>=await spawn(Holder),second:ActorRef<Holder>=await spawn(Holder),gone:ActorRef<Holder>=await spawn(Holder),
 socket:u64=await call(first,Holder::Open()),assert(socket!=0),
 case await controlling_process(second,Holder,socket) of Ok(changed) -> begin assert(false) end; Err(error) -> begin assert(str_contains(error,"current socket controller")) end end,
 case await call(first,Holder::Give(second,socket)) of Ok(changed) -> begin assert(changed) end; Err(error) -> begin assert(false) end end,
 await stop(first,Holder),
 address:String="",case await std::net::tcp_local_addr(socket) of Ok(value) -> begin address=value end; Err(error) -> begin assert(false) end end,
 await stop(gone,Holder),
 case await call(second,Holder::Give(gone,socket)) of Ok(changed) -> begin assert(false) end; Err(error) -> begin end end,
 await stop(second,Holder),await std::time::sleep_ms(25),
 case await std::net::tcp_local_addr(socket) of Ok(value) -> begin assert(false) end; Err(error) -> begin end end,
 return address."#;
 let runtime=Runtime{io:Some(Default::default()),..Default::default()};
 let result=evaluate_with_runtime(source,Mode::Program,Options::default(),runtime).unwrap();
 assert_eq!(result.outcome.error,None);
 let Some(Value::Text(address))=result.outcome.reply else{panic!("address")};
 let listener=std::net::TcpListener::bind(address).unwrap();drop(listener);
 // Capability/I/O checks still run before VM creation.
 assert!(evaluate(source,Mode::Program,Options::default()).err().unwrap().iter().any(|d|d.code=="E_IO_DISABLED"));
}
