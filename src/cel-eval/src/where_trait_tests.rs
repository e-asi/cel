use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> V {
    let e = evaluate(source, Mode::Program, Options::default()).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    e.outcome.reply.unwrap()
}
#[test]
fn where_trait_equalities_infer_rhs_and_merge_inline_requirements() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}trait Score{score(value:Self):u64.}
impl Score for u64{score(value:Self):u64 -> return value.}
struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> std::time::sleep_ms(0),return source.value.}
take<C:Source,U>(source:C):C::Item where C:Source<Item=U>,U:Integer+Score -> return Source::take(source).
main():u64 -> return take(Number{value:9})."#;
    assert_eq!(run(source), V::U64(9));
}
#[test]
fn where_trait_projection_and_aggregate_predicates_are_proved() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}trait Score{score(value:Self):u64.}
impl Score for u64{score(value:Self):u64 -> return value.}
impl<T> Score for Vec<T> where T:Integer{score(value:Self):u64 -> return len(value).}
struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}
read<C>(source:C):u64 where C:Source,C::Item:Score -> return Score::score(Source::take(source)).
collect<T>(value:T):u64 where Vec<T>:Score -> items:Vec<T>=vec_new(),vec_push(items,value),return Score::score(items).
main():u64 -> return read(Number{value:7})+collect(3)."#;
    assert_eq!(run(source), V::U64(8));
}
#[test]
fn where_trait_generic_impl_forwards_associated_equality() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}struct Number{value:u64}
impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}
struct Forward<T>{inner:T}
impl<T> Source for Forward<T> where T:Source<Item=u64>{type Item=T::Item.take(source:Self):Self::Item -> std::time::sleep_ms(0),return Source::take(source.inner).}
main():u64 -> return Source::take(Forward{inner:Number{value:11}})."#;
    assert_eq!(run(source), V::U64(11));
}
#[test]
fn where_trait_actor_fields_enum_and_messages_use_checked_projections() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}struct Number{value:u64}
impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}
struct Packet<C> where C:Source<Item=u64>{codec:C,value:C::Item}
enum Event<C> where C:Source<Item=u64>{Value(Packet<C>)}
actor Store<C> where C:Source<Item=u64>,C::Item:Integer{state{last:Option<C::Item>=None}
 Put(event:Event<C>):bool -> case event of Event::Value(packet) -> begin state.last=Some(packet.value),return true end end.
 Get():Option<C::Item> -> return clone(state.last).}
main():Result<u64,String> -> store=spawn(Store::<Number>),pending=request(store,Store::<Number>::Put(Event::<Number>::Value(Packet{codec:Number{value:1},value:13}))),
 case receive(pending,Store::<Number>::Put,1000)? of Some(done) -> begin assert(done) end; None -> begin return Err("put timeout") end end,
 next=request(store,Store::<Number>::Get()),reply=receive(next,Store::<Number>::Get,1000),stop(store,Store::<Number>),
 case reply? of Some(item) -> begin case item of Some(n) -> begin return Ok(n) end; None -> begin return Err("empty") end end end; None -> begin return Err("timeout") end end."#;
    assert_eq!(run(source), V::Ok(Box::new(V::U64(13))));
}
#[test]
fn where_trait_closures_and_function_values_preserve_obligations() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}struct Number{value:u64}
impl Source for Number{type Item=u64.take(source:Self):Self::Item -> std::time::sleep_ms(0),return source.value.}
take<C>(source:C):C::Item where C:Source<Item=u64> -> return Source::take(source).
callback<C,U>(source:C):Fn<C::Item> where C:Source<Item=U>,U:Integer,C::Item:Integer -> return fn[source:C]():C::Item -> return Source::take(source) end.
main():u64 -> saved=callback(Number{value:5}),direct:Fn<Number,u64>=fn_ref(take),return saved()+direct(Number{value:7})."#;
    assert_eq!(run(source), V::U64(12));
}
#[test]
fn where_trait_rejects_conflicts_unknowns_unproved_predicates_and_cycles() {
    for source in [
        "trait A{type Item;}fn bad<T:A<Item=U>,U:A<Item=T>>()->bool{return true;}fn main()->u64{return 1;}",
        "trait A{type Item;}fn bad<T:A>()->bool where Vec<T::Item>:A<Item=T>{return true;}fn main()->u64{return 1;}",
        "trait Source{type Item;}impl Source for u64{type Item=u64;}fn f<T:Source<Item=String>>(value:T)->T{return value;}fn main()->u64{return f(1);}",
        "trait Source{type Item;}fn bad<T:Source<Missing=u64>>(value:T)->T{return value;}fn main()->u64{return 1;}",
        "trait Source{type Item;}fn bad<T:Source<Item=Unknown>>(value:T)->T{return value;}fn main()->u64{return 1;}",
        "trait Source{type Item;}impl Source for u64{type Item=bool;}fn f<T>(value:T)->T where T:Source,T::Item:Integer{return value;}fn main()->u64{return f(1);}",
        "fn bad<T>(value:T)->T where Vec<T>:Integer{return value;}fn main()->u64{return bad(1);}",
        "main():u64 where bool:Integer -> return 1.",
        "struct Invalid where bool:Integer{value:u64}main():u64 -> return 1.",
        "fn bad<T>(value:T)->T where Unknown:Scalar{return value;}fn main()->u64{return 1;}",
        "trait A{type Item;}impl<T> A for T where T:A{type Item=u64;}fn f<T:A>(value:T)->T{return value;}fn main()->u64{return f(1);}",
        "trait A{type Item.}impl A for u64{type Item=bool.}actor Store<T> where T:A<Item=String>{Ping():u64 -> return 1.}main():bool -> s=spawn(Store::<u64>),stop(s,Store::<u64>),return true.",
    ] {
        assert!(
            evaluate(source, Mode::Program, Options::default()).is_err(),
            "accepted {source}"
        );
    }
}
#[test]
fn where_trait_impl_self_and_associated_contract_equalities_are_checked() {
    let source = r#"trait Source{type Item.take(source:Self):Self::Item.}trait Check{check(value:Self):bool.}
struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}
struct Forward<T>{inner:T}impl<T> Check for Forward<T>{check(value:Self):bool -> return true.}
impl<T> Source for Forward<T> where T:Source<Item=u64>,Self:Check,Self::Item:Integer{type Item=T::Item.take(source:Self):Self::Item -> return Source::take(source.inner).}
trait Outer{type Item.type Nested:Source<Item=Self::Item>.}
impl Outer for Number{type Item=u64.type Nested=Number.}
keep<T:Outer>(value:T):T -> return value.
main():u64 -> return Source::take(Forward::<Number>{inner:keep(Number{value:19})})."#;
    assert_eq!(run(source), V::U64(19));
    assert!(
        evaluate(
            &source.replace(
                "impl Outer for Number{type Item=u64.",
                "impl Outer for Number{type Item=String."
            ),
            Mode::Program,
            Options::default()
        )
        .is_err()
    );
}
#[test]
fn where_trait_shell_retains_closures_and_rejects_tightened_contracts_atomically() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    let submit = |s: &mut shell::Session, src: &str| {
        let r = s.submit(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        assert_eq!(r.outcome.error, None, "{:?}", r.outcome);
        r
    };
    submit(
        &mut s,
        "trait Source{type Item.take(source:Self):Self::Item.}struct Number{value:u64}impl Source for Number{type Item=u64.take(source:Self):Self::Item -> return source.value.}take<C>(source:C):C::Item where C:Source<Item=u64>,C::Item:Integer -> std::time::sleep_ms(0),return Source::take(source).",
    );
    submit(
        &mut s,
        "saved=fn[source:Number=Number{value:9}]():u64 -> return take(source) end",
    );
    assert_eq!(submit(&mut s, "saved()").outcome.reply, Some(V::U64(9)));
    assert!(s.submit("take<C>(source:C):C::Item where C:Source<Item=String> -> return Source::take(source).").is_err());
    assert_eq!(submit(&mut s, "saved()").outcome.reply, Some(V::U64(9)));
    assert!(s.drop_binding("saved"));
}
