use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> Outcome {
    evaluate(source, Mode::Program, Options::default())
        .unwrap()
        .outcome
}
#[test]
fn suspending_collection_list_nested_generators_and_filters_keep_order() {
    let r = run(
        r#"source(label:String,n:u64):Vec<u64> -> print(label),std::time::sleep_ms(0),return vec_from([n,n+1]).
 keep(n:u64):bool -> print_u64(n),std::time::sleep_ms(0),return n%2==0.
 head(a:u64,b:u64):u64 -> print("h"),std::time::sleep_ms(0),return a+b.
 main():Vec<u64> -> return [head(a,b)||a<-source("a",1),keep(a),b<-source("b",10),keep(b)]."#,
    );
    assert_eq!(r.error, None);
    assert!(matches!(r.reply,Some(V::Vector{elements,..})if elements==vec![V::U64(12)]));
    assert_eq!(r.output, b"a12b10h11");
}
#[test]
fn suspending_collection_map_and_binary_generators_and_outputs() {
    let r = run(r#"value(n:u64):u64 -> std::time::sleep_ms(0),return n+1.
 accept(n:u64):bool -> std::time::sleep_ms(0),return n!=66.
 source():Map<String,u64> -> std::time::sleep_ms(0),return #{"a"=>1,"b"=>2}.
 main():u64 -> mapped:Map<String,u64>=#{key=>value(n)||key:=n<-source(),accept(n)},
 bytes:Binary=<<value(byte),byte || <<byte>><=<<65,66,67>>,accept(byte)>>,
 read:Vec<u64>=[value(byte)||<<byte>><=bytes],return len(mapped)+len(read)+read[0]+read[3]."#);
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::U64(141)));
}
#[test]
fn suspending_collection_question_in_head_filter_and_generator_exits_original_function() {
    for expression in [
        "[checked(n)?||n<-numbers]",
        "[n||n<-numbers,allowed(n)?]",
        "[n||n<-input()?]",
    ] {
        let source = format!(
            r#"checked(n:u64):Result<u64,String> -> print_u64(n),std::time::sleep_ms(0),if n==2 -> begin return Err("stop") end end, return Ok(n).
 allowed(n:u64):Result<bool,String> -> checked(n)?,return Ok(true).
 input():Result<Vec<u64>,String> -> std::time::sleep_ms(0),return Err("stop").
 main():Result<Vec<u64>,String> -> numbers:[u64;3]=[1,2,3],values:Vec<u64>={expression},print("late"),return Ok(values)."#
        );
        let r = run(&source);
        assert_eq!(r.error, None);
        assert_eq!(r.reply, Some(V::Err(Box::new(V::Text("stop".into())))));
        assert!(!r.output.ends_with(b"late"));
    }
}
#[test]
fn suspending_collection_function_values_dispatch_across_waits_and_complex_callees() {
    let r = run(r#"struct Pipeline{step:Fn<u64,Result<u64,String>>}
 inc(n:u64):Result<u64,String> -> print("i"),std::time::sleep_ms(0),return Ok(n+1).
 double(n:u64):Result<u64,String> -> print("d"),std::time::sleep_ms(0),return Ok(n*2).
 choose(flag:bool):Fn<u64,Result<u64,String>> -> std::time::sleep_ms(0),if flag -> begin return fn_ref(inc) end end, return fn_ref(double).
 apply(step:Fn<u64,Result<u64,String>>,n:u64):Result<u64,String> -> return step(n).
 main():Result<u64,String> -> step=choose(true),pipeline:Pipeline=Pipeline{step:choose(false)},
 numbers:[u64;2]=[1,2],values:Vec<u64>=[apply(step,n)?||n<-numbers],next:u64=pipeline.step(values[0])?,
 functions:Vec<Fn<u64,Result<u64,String>>>=vec_new(),vec_push(functions,fn_ref(inc)),
 final:u64=functions[0](next)?,return Ok(final+choose(false)(values[1])?)."#);
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::Ok(Box::new(V::U64(11)))));
    assert_eq!(r.output, b"iidid");
}
#[test]
fn suspending_collection_actor_receive_and_owned_results() {
    let r = run(
        r#"label(n:u64):String -> std::time::sleep_ms(0),return std::json::stringify(std::json::unsigned(n)).
 actor Store{state{count:u64=0, transform:Fn<u64,String>=fn_ref(label)}
 Batch(values:Vec<u64>):Vec<String> -> texts:Vec<String>=[state.transform(n)||n<-values],state.count+=len(texts),return texts.
 Count():u64 -> return state.count.}
 main():Result<u64,String> -> store=spawn(Store),n:u64=3,pending=request(store,Store::Batch(vec_from([n,n+1]))),
 case receive(pending,Store::Batch,1000)? of Some(texts) -> begin assert(str_eq(texts[0],"3")),assert(str_eq(texts[1],"4")) end; None -> begin return Err("timeout") end end,
 count=request(store,Store::Count()),result=receive(count,Store::Count,1000),stop(store,Store),case result? of Some(total) -> begin return Ok(total) end; None -> begin return Err("timeout") end end."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::Ok(Box::new(V::U64(2)))));
}
#[test]
fn suspending_collection_callable_sync_unit_and_signature_errors() {
    let r = run(
        r#"log(n:u64) -> print_u64(n). apply(f:Fn<u64,void>) -> f(7). main():u64 -> apply(fn_ref(log)),return 1."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.output, b"7");
    assert_eq!(r.reply, Some(V::U64(1)));
    for source in [
        "f(n:u64):u64 -> return n. main():u64 -> g:Fn<String,u64>=fn_ref(f),return g(1).",
        "f(n:u64):u64 -> return n. main():u64 -> g=fn_ref(f),return g().",
        "f<T>(n:T):T -> return n. main():u64 -> g=fn_ref(f),return g(1).",
        "main():u64 -> g=fn_ref(missing),return g(1).",
    ] {
        assert!(evaluate(source, Mode::Program, Options::default()).is_err());
    }
}
#[test]
fn suspending_collection_owned_callback_and_option_failure_preserve_source_rules() {
    let r = run(
        r#"transform(text:String):Option<String> -> print(text),std::time::sleep_ms(0),if str_eq(text,"bad") -> begin return None end end, return Some(str_concat(text,"!")).
 main():Option<Vec<String>> -> callback:Fn<String,Option<String>>=fn_ref(transform),input:Vec<String>=vec_new(),vec_push(input,"ok"),vec_push(input,"bad"),vec_push(input,"late"),return Some([callback(text)?||text<-input])."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::None));
    assert_eq!(r.output, b"okbad");
    let invalid = r#"transform(text:String):String -> std::time::sleep_ms(0),return text.
 main():u64 -> callback:Fn<String,String>=fn_ref(transform),text:String="moved",callback(text),return len(text)."#;
    assert!(evaluate(invalid, Mode::Program, Options::default()).is_err());
    let r = run(
        r#"echo(text:string):string -> return text. apply(f:Fn<String,String>):String -> return f("alias"). main():String -> return apply(fn_ref(echo))."#,
    );
    assert_eq!(r.error, None);
    assert_eq!(r.reply, Some(V::Text("alias".into())));
}
