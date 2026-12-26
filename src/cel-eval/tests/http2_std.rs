use std::time::{Duration, Instant};
use cel_eval::{evaluate_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

const ROUND_TRIP: &str = r#"
import std_http2.
actor Client {
    Fetch(address:String):Result<bool,String> ->
        session=std_http2:connect_timeout(address,"","",2000)?,
        fields:Vec<Binary>=vec_new(),
        vec_push(fields,std::text::encode_utf8("x-test")),
        vec_push(fields,std::text::encode_utf8("request-value")),
        reply=std_http2:send_request(session,"POST","http://localhost/echo",fields,<<0,255>>)?,
        assert(str_eq(std::text::decode_utf8(clone(reply[0]))?,"201")),
        assert(str_eq(std::binary::hex_encode(clone(reply[1])),"00ff")),
        assert(str_eq(std::text::decode_utf8(clone(reply[2]))?,"x-reply")),
        assert(str_eq(std::text::decode_utf8(clone(reply[3]))?,"response-value")),
        assert(std_http2:close(session)?),
        return Ok(true)
    .
}
main():Result<bool,String> ->
    listener=std_http2:listen("127.0.0.1:0","","")?,
    case std_http2:accept_timeout(listener,10) of
        Err(reason) -> begin assert(str_contains(reason,"timed out")) end;
        Ok(unexpected) -> begin return Err("unexpected connection") end
    end,
    address=std_http2:local_addr(listener)?,
    client=spawn(Client),
    pending=request(client,Client::Fetch(address)),
    session=std_http2:accept_timeout(listener,2000)?,
    stream=std_http2:accept_request_timeout(session,2000)?,
    req=std_http2:read_request(stream)?,
    assert(str_eq(std::text::decode_utf8(clone(req[0]))?,"POST")),
    assert(str_eq(std::text::decode_utf8(clone(req[1]))?,"http://localhost/echo")),
    assert(str_eq(std::text::decode_utf8(clone(req[3]))?,"x-test")),
    assert(str_eq(std::text::decode_utf8(clone(req[4]))?,"request-value")),
    headers:Vec<Binary>=vec_new(),
    vec_push(headers,std::text::encode_utf8("x-reply")),
    vec_push(headers,std::text::encode_utf8("response-value")),
    assert(std_http2:respond_timeout(stream,201,headers,clone(req[2]),2000)?),
    case receive(pending,Client::Fetch,2000)? of
        Some(result) -> begin assert(result?) end;
        None -> begin return Err("client did not receive the response") end
    end,
    assert(std_http2:close(session)?),
    assert(std_http2:close(listener)?),
    assert(not std_http2:close(listener)?),
    stop(client,Client),
    return Ok(true)
."#;

#[test]
fn cer_http2_io_requires_opt_in() {
    let diagnostics = evaluate_with_runtime(
        ROUND_TRIP,
        Mode::Program,
        Options::default(),
        Runtime::default(),
    )
    .err()
    .expect("network access must require the I/O driver");
    assert!(
        diagnostics.iter().any(|d| d.code == "E_IO_DISABLED"),
        "{diagnostics:?}"
    );
}

#[test]
fn cer_http2_actors_exchange_headers_and_binary_body_after_accept_timeout() {
    let runtime = Runtime {
        io: Some(Default::default()),
        ..Default::default()
    };
    let options = Options {
        deadline: Some(Instant::now() + Duration::from_secs(10)),
        ..Default::default()
    };
    let execution = evaluate_with_runtime(ROUND_TRIP, Mode::Program, options, runtime).unwrap();
    assert_eq!(execution.outcome.error, None);
    assert_eq!(
        execution.outcome.reply,
        Some(Value::Ok(Box::new(Value::Bool(true))))
    );
}
