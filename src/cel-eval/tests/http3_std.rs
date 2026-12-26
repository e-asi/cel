use std::path::Path;
use cel_eval::{evaluate_with_runtime, Mode, Options, Runtime};
use cel_nested_vm::std_io::Config;
use celc_mir::sum_layout::Value;

#[test]
fn cer_actors_exchange_an_http3_request_over_verified_quic() {
    let source = r#"
        actor Server {
            async Serve(listener:u64): Result<bool,String> ->
                session=std_http3:accept_timeout(listener,4000)?,
                request_id=std_http3:accept_request_timeout(session,4000)?,
                message:Vec<Binary>=std_http3:read_request(request_id)?,
                assert(len(message)==5),
                assert(case clone(message)[0] of <<80,79,83,84>> -> true; _ -> false end),
                assert(case clone(message)[2] of <<0,255,7>> -> true; _ -> false end),
                assert(case message[4] of <<118>> -> true; _ -> false end),
                fields:Vec<Binary>=vec_new(),
                std_http3:respond(request_id,201,fields,<<7,255,0>>)?,
                return Ok(true)
            .
        }
        async main():Result<bool,String> ->
            cert=std::fs::read_text("cert.pem",65536)?,
            key=std::fs::read_text("key.pem",65536)?,
            ca=std::fs::read_text("ca.pem",65536)?,
            listener=std_http3:listen("127.0.0.1:0",cert,key)?,
            timed_out=std_http3:accept_timeout(listener,20),
            assert(case timed_out of Err(reason) -> str_contains(reason,"timed out"); _ -> false end),
            address=std_http3:local_addr(listener)?,
            server=await spawn(Server),
            pending=await request(server,Server::Serve(listener)),
            client=std_http3:connect_timeout(address,"localhost",ca,4000)?,
            fields:Vec<Binary>=vec_new(),
            vec_push(fields,<<120>>), vec_push(fields,<<118>>),
            response:Vec<Binary>=std_http3:send_request_timeout(client,"POST","https://localhost/echo",fields,<<0,255,7>>,4000)?,
            assert(case clone(response)[0] of <<50,48,49>> -> true; _ -> false end),
            assert(case response[1] of <<7,255,0>> -> true; _ -> false end),
            assert(std_http3:close(client)?),
            assert(not std_http3:close(client)?),
            case std_http3:local_addr(client) of
                Ok(_) -> begin assert(false) end;
                Err(_) -> begin end
            end,
            response_received:Option<Result<bool,String>>=(await receive(pending,Server::Serve,4000))?,
            assert(case response_received of Some(Ok(true)) -> true; _ -> false end),
            await stop(server,Server),
            return std_http3:close(listener)
        .
    "#;
    let io = Config {
        root: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/http-service/tls"),
        ..Default::default()
    };
    let runtime = Runtime {
        io: Some(io),
        ..Default::default()
    };
    let execution = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime)
        .unwrap_or_else(|errors| panic!("{errors:?}"));
    assert_eq!(execution.outcome.error, None, "{:?}", execution.outcome);
    assert_eq!(
        execution.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}

#[test]
fn http3_requires_io_permission() {
    let source = r#"main():Result<u64,String> ->
        return std_http3:listen("127.0.0.1:0", "", "")
    ."#;
    let Err(diagnostics) = cel_eval::evaluate(source, Mode::Program, Options::default()) else {
        panic!("HTTP/3 ran without I/O permission");
    };
    assert!(diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == "E_IO_DISABLED"));
}
