use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> V {
    let e = evaluate(source, Mode::Program, Options::default()).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    e.outcome.reply.unwrap()
}
#[test]
fn associated_trait_generic_impl_defaults_and_multiple_constraints_suspend() {
    let source = r#"
trait Positive{positive(value:Self):bool.}
trait Twice{twice(value:Self):u64.}
impl Positive for u64{positive(value:Self):bool -> return value>0.}
impl Twice for u64{twice(value:Self):u64 -> return value+value.}
trait Source{type Item:Positive+Twice.take(source:Self):Self::Item.
 measured(source:Self):u64 -> return Twice::twice(Source::take(source)).}
struct Box<T>{value:T}
impl<T:Positive+Twice> Source for Box<T>{type Item=T.take(source:Self):Self::Item -> std::time::sleep_ms(0),return source.value.}
extract<T:Source>(source:T):T::Item -> return Source::take(source).
use_value<T:Positive+Twice>(value:T):u64 -> assert(Positive::positive(clone(value))),return Twice::twice(value).
main():u64 -> value:u64=extract(Box::<u64>{value:7}),return use_value(value)+Source::measured(Box::<u64>{value:3}).
"#;
    assert_eq!(run(source), V::U64(20));
}
#[test]
fn associated_trait_actor_fields_messages_and_reordered_projection_arguments() {
    let source = r#"
trait Decode{type Item.decode(codec:Self,text:String):Result<Self::Item,String>.}
trait Check{check(codec:Self):bool.}
struct Number{base:u64}
impl Decode for Number{type Item=u64.decode(codec:Self,text:String):Result<Self::Item,String> -> case std::json::as_u64(std::json::parse(text)?) of Some(n) -> begin return Ok(codec.base+n) end; None -> begin return Err("number required") end end.}
impl Check for Number{check(codec:Self):bool -> return codec.base<100.}
struct Packet<T:Decode+Check>{codec:T,item:T::Item}
enum Wrapped<T:Decode+Check>{Value(Packet<T>)}
actor Worker<T:Decode+Check>{state{codec:Option<T>=None,last:Option<T::Item>=None}
 Put(codec:T,item:T::Item):bool -> state.codec=Some(codec),state.last=Some(item),return true.
 Get():Option<T::Item> -> return clone(state.last).}
first<T:Decode+Check>(item:T::Item,codec:T):T::Item -> assert(Check::check(codec)),std::time::sleep_ms(0),return item.
main():Result<u64,String> -> codec=Number{base:2},value=Decode::decode(clone(codec),"5")?,
 packet:Packet<Number>=Packet{codec:codec,item:first(value,Number{base:2})},
 worker=spawn(Worker::<Number>),p=request(worker,Worker::<Number>::Put(packet.codec,packet.item)),
 case receive(p,Worker::<Number>::Put,1000)? of Some(done) -> begin assert(done) end; None -> begin return Err("put timeout") end end,
 next=request(worker,Worker::<Number>::Get()),r=receive(next,Worker::<Number>::Get,1000),stop(worker,Worker::<Number>),
 case r? of Some(reply) -> begin case reply of Some(n) -> begin return Ok(n) end; None -> begin return Err("empty") end end end; None -> begin return Err("timeout") end end.
"#;
    assert_eq!(run(source), V::Ok(Box::new(V::U64(7))));
}
#[test]
fn associated_trait_aliases_and_generic_forwarding_are_resolved() {
    let source = r#"
trait Source{type Item.type Output.take(value:Self):Self::Output.}
struct Scalar{n:u64}
impl Source for Scalar{type Item=u64.type Output=Option<Self::Item>.take(value:Self):Self::Output -> return Some(value.n).}
struct Forward<T>{source:T}
impl<T:Source> Source for Forward<T>{type Item=T::Item.type Output=T::Output.take(value:Self):Self::Output -> return Source::take(value.source).}
extract<T:Source>(value:T):T::Output -> return Source::take(value).
main():Option<u64> -> return extract(Forward{source:Scalar{n:17}}).
"#;
    assert_eq!(run(source), V::Some(Box::new(V::U64(17))));
}
#[test]
fn associated_trait_rejects_invalid_contracts_and_false_projection_hints() {
    for source in [
        "trait Integer{type Item.}impl Integer for String{type Item=String.}main():u64 -> return 1.",
        "trait A{type Item.}impl A for u64{}main():u64 -> return 1.",
        "trait A{type Item.}impl A for u64{type Item=u64.type Extra=bool.}main():u64 -> return 1.",
        "trait A{type Item.}impl A for u64{type Item=Unknown.}main():u64 -> return 1.",
        "trait A{type Item.}impl A for u64{type Item=Self::Item.}main():u64 -> return 1.",
        "trait A{type Item.type Other.}impl A for u64{type Item=Vec<Self::Other>.type Other=Self::Item.}main():u64 -> return 1.",
        "trait A{type Item:Integer.}impl A for u64{type Item=String.}main():u64 -> return 1.",
        "trait A{type Item.}trait B{type Item.}bad<T:A+B>(value:T):T::Item -> return value. main():u64 -> return 1.",
        "trait A{type Item.}bad<T>(value:T):T::Item -> return value. main():u64 -> return 1.",
        "trait A{type Item.get(value:Self):Self::Item.}impl A for u64{type Item=String.get(value:Self):u64 -> return value.}main():u64 -> return 1.",
        "trait A{type Item.get(value:Self):Self::Item.}impl A for u64{type Item=u64.get(value:Self):Self::Item -> return value.}get<T:A>(value:T):T::Item -> return A::get(value). main():String -> n:u64=1,return get(n).",
        "trait A{a(value:Self):bool.}trait B{b(value:Self):bool.}impl A for u64{a(value:Self):bool -> return true.}use_it<T:A+B>(value:T):bool -> return A::a(value). main():bool -> n:u64=1,return use_it(n).",
        "bad<T:Integer+Unknown>(value:T):T -> return value. main():u64 -> return 1.",
    ] {
        assert!(
            evaluate(source, Mode::Program, Options::default()).is_err(),
            "accepted {source}"
        );
    }
}
#[test]
fn associated_trait_default_closure_and_function_value_keep_dependent_result() {
    let source = r#"
trait Source{type Item.take(source:Self):Self::Item.
 callback(source:Self):Fn<Self::Item> -> return fn[source:Self]():Self::Item -> return Source::take(source) end.}
struct Number{value:u64}
impl Source for Number{type Item=u64.take(source:Self):Self::Item -> std::time::sleep_ms(0),return source.value.}
take<T:Source>(source:T):T::Item -> return Source::take(source).
main():u64 -> callback=Source::callback(Number{value:5}),direct:Fn<Number,u64>=fn_ref(take),return callback()+direct(Number{value:7}).
"#;
    assert_eq!(run(source), V::U64(12));
}
#[test]
fn associated_trait_shell_preserves_values_and_rejects_live_projection_layout_changes() {
    let mut session = shell::Session::new(shell::Config::default()).unwrap();
    let submit = |s: &mut shell::Session, source: &str| {
        let r = s
            .submit(source)
            .unwrap_or_else(|e| panic!("{source}: {e:?}"));
        assert_eq!(r.outcome.error, None, "{:?}", r.outcome);
        r
    };
    submit(
        &mut session,
        "trait Source{type Item.take(source:Self):Self::Item.}struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}struct Packet<T:Source>{source:T,item:T::Item}read<T:Source>(packet:Packet<T>):T::Item -> std::time::sleep_ms(0),return packet.item.",
    );
    submit(
        &mut session,
        "packet:Packet<Number>=Packet{source:Number{value:3},item:9}",
    );
    submit(
        &mut session,
        "callback=fn[packet:Packet<Number>=clone(packet)]():u64 -> return read(packet) end",
    );
    assert_eq!(
        submit(&mut session, "callback()").outcome.reply,
        Some(V::U64(9))
    );
    assert!(session.submit("impl Source for Number{type Item=String.take(source:Self):Self::Item -> return \"changed\".}").is_err());
    assert_eq!(
        submit(&mut session, "callback()").outcome.reply,
        Some(V::U64(9))
    );
    assert!(session.drop_binding("packet"));
    assert!(session.drop_binding("callback"));
    submit(
        &mut session,
        "impl Source for Number{type Item=String.take(source:Self):Self::Item -> return \"changed\".}",
    );
    assert_eq!(
        submit(&mut session, "Source::take(Number{value:1})")
            .outcome
            .reply,
        Some(V::Text("changed".into()))
    );
}
#[test]
fn associated_trait_recursive_contracts_and_instantiated_associated_bounds() {
    assert_eq!(
        run(
            "trait Chain{type Next:Chain.}impl Chain for u64{type Next=Self.}keep<T:Chain>(value:T):T -> return value. main():u64 -> return keep(1)."
        ),
        V::U64(1)
    );
    let source = "trait Source{type Item:Integer.}struct Box<T>{value:T}impl<T:Scalar> Source for Box<T>{type Item=T.}keep<T:Source>(value:T):T -> return value. main():bool -> value=keep(Box{value:true}),return value.value.";
    assert!(evaluate(source, Mode::Program, Options::default()).is_err());
}
#[test]
fn associated_trait_heap_schema_resolves_data_and_rejects_hidden_capabilities() {
    let source = r#"
trait Source{type Item.take(source:Self):Self::Item.}
struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}
struct Packet<T:Source>{source:T,item:T::Item}
main():Result<u64,String> -> node:Heap<Packet<Number>>=heap_new(Packet{source:Number{value:1},item:9})?,
 return Ok(heap_unbox(node)?.item).
"#;
    assert_eq!(run(source), V::Ok(Box::new(V::U64(9))));
    let hidden = r#"actor Worker{Ping():u64 -> return 1.}trait Source{type Item.}struct Number{value:u64}impl Source for Number{type Item=ActorRef<Worker>.}struct Packet<T:Source>{source:T,item:T::Item}
main():Result<Heap<Packet<Number>>,String> -> return heap_new(Packet{source:Number{value:1},item:spawn(Worker)})."#;
    let error = evaluate(hidden, Mode::Program, Options::default())
        .err()
        .expect("hidden capability accepted");
    assert!(
        error.iter().any(|e| e.message.contains("data-only")),
        "{error:?}"
    );
}
#[test]
fn associated_trait_concrete_nominals_in_generic_signatures_keep_the_registry() {
    let source = r#"trait Source{type Item.}impl Source for u64{type Item=String.}
struct Packet<T:Source>{key:T,item:T::Item}
consume<U>(value:U,packet:Packet<u64>):U -> assert(str_eq(packet.item,"kept")),return value.
main():bool -> return consume(true,Packet::<u64>{key:1,item:"kept"})."#;
    assert_eq!(run(source), V::Bool(true));
}
