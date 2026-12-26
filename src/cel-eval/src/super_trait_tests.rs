use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> V {
    let e = evaluate(source, Mode::Program, Options::default()).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    e.outcome.reply.unwrap()
}
#[test]
fn super_trait_inherited_methods_associated_types_and_trait_where_suspend() {
    let src = r#"trait Score{score(value:Self):u64.}impl Score for u64{score(value:Self):u64 -> return value.}
trait Source{type Item.take(value:Self):Self::Item.}
trait Info{name(value:Self):String.}
trait Service:Source<Item=u64>+Info where Self::Item:Score{
 total(value:Self):u64 -> return Score::score(Service::take(value)).}
struct Number{value:u64}
impl Source for Number{type Item=u64.take(value:Self):Self::Item -> std::time::sleep_ms(0),return value.value.}
impl Info for Number{name(value:Self):String -> return "number".}impl Service for Number{}
take<T:Service>(value:T):T::Item -> return Service::take(value).
main():u64 -> assert(str_eq(Service::name(Number{value:1}),"number")),return Service::total(Number{value:7})+take(Number{value:5})."#;
    assert_eq!(run(src), V::U64(12));
}
#[test]
fn super_trait_generic_blankets_and_concrete_generic_impl_defaults() {
    let src = r#"trait Source{type Item.take(value:Self):Self::Item.}
trait Service:Source{read(value:Self):Self::Item -> return Service::take(value).}
struct Box<T>{value:T}
impl<T> Source for Box<T>{type Item=T.take(value:Self):Self::Item -> return value.value.}
impl<T> Service for Box<T>{}
main():String -> return Service::read(Box{value:"kept"})."#;
    assert_eq!(run(src), V::Text("kept".into()));
    let blanket = src.replace(
        "impl<T> Service for Box<T>{}",
        "impl<T> Service for T where T:Source{}",
    );
    assert_eq!(run(&blanket), V::Text("kept".into()));
    let renamed = r#"trait Source{type Item.take(v:Self):Self::Item.}trait Service:Source{read(v:Self):Self::Item -> return Service::take(v).}
struct Number{value:u64}impl Source for Number{type Item=u64.take(v:Self):Self::Item -> return v.value.}
struct Box<T>{value:T}impl<T:Source> Source for Box<T>{type Item=T::Item.take(v:Self):Self::Item -> return Source::take(v.value).}
impl<U:Source> Service for Box<U>{}main():u64 -> return Service::read(Box{value:Number{value:7}})."#;
    assert_eq!(run(renamed), V::U64(7));
}
#[test]
fn super_trait_diamonds_deduplicate_original_members() {
    let src = r#"trait Base{type Item.take(value:Self):Self::Item.}
trait Left:Base{}trait Right:Base{}trait Both:Left+Right{}
impl Base for u64{type Item=u64.take(value:Self):Self::Item -> return value.}
impl Left for u64{}impl Right for u64{}impl Both for u64{}
read<T:Both+Left>(value:T):T::Item -> return Both::take(value).
main():u64 -> n:u64=9,return read(n)."#;
    assert_eq!(run(src), V::U64(9));
}
#[test]
fn super_trait_where_self_normalizes_and_aliases_inherited_items() {
    let src = r#"trait Source{type Item.take(value:Self):Self::Item.}
trait Check where Self:Source<Item=u64>,Self::Item:Integer{
 type Output.get(value:Self):Self::Output.}
struct Number{value:u64}impl Source for Number{type Item=u64.take(value:Self):Self::Item -> return value.value.}
impl Check for Number{type Output=Self::Item.get(value:Self):Self::Output -> return Check::take(value).}
main():u64 -> return Check::get(Number{value:13})."#;
    assert_eq!(run(src), V::U64(13));
}
#[test]
fn super_trait_rejects_cycles_missing_parents_ambiguous_members_and_false_contracts() {
    for src in [
        "trait Parent{f(v:Self):bool.}trait Child:Parent{}impl<T> Parent for T where T:Child{f(v:Self):bool -> return true.}impl Child for u64{}main():u64 -> return 1.",
        "trait A:B{}trait B:A{}main():u64 -> return 1.",
        "trait A where Self:A{}main():u64 -> return 1.",
        "trait A:Unknown{}main():u64 -> return 1.",
        "trait A{a(value:Self):bool.}trait B:A{}impl B for u64{}main():u64 -> return 1.",
        "trait Source{type Item.}trait Child:Source<Item=u64>{}impl Source for u64{type Item=String.}impl Child for u64{}main():u64 -> return 1.",
        "trait Source{type Item.}trait Child:Source where Self::Item:Integer{}impl Source for u64{type Item=bool.}impl Child for u64{}main():u64 -> return 1.",
        "trait A{run(v:Self):u64.}trait B{run(v:Self):u64.}trait C:A+B{}impl A for u64{run(v:Self):u64 -> return 1.}impl B for u64{run(v:Self):u64 -> return 2.}impl C for u64{}main():u64 -> n:u64=1,return C::run(n).",
        "trait A{type Item;}trait B{type Item;}trait C:A+B{}fn read<T:C>(value:T)->T::Item{return value;}fn main()->u64{return 1;}",
        "trait A{type Item.}trait B:A{type Item.}main():u64 -> return 1.",
        "trait A:Integer{}impl A for String{}main():u64 -> return 1.",
        "trait A{type Item.}trait B:A{}impl A for u64{type Item=u64.}main():u64 -> n:u64=1,return B::missing(n).",
        "trait A{get(v:Self):u64.}trait B:A{}impl A for u64{get(v:Self):u64 -> return v.}main():u64 -> n:u64=1,return B::get(n).",
    ] {
        assert!(
            evaluate(src, Mode::Program, Options::default()).is_err(),
            "accepted {src}"
        );
    }
}
#[test]
fn super_trait_default_closures_capture_inherited_projections_and_conditions() {
    let src = r#"trait Source{type Item.take(value:Self):Self::Item.}
trait Service:Source where Self::Item:Integer{saved(value:Self):Fn<Self::Item> -> return fn[value:Self]():Self::Item -> std::time::sleep_ms(0),return Service::take(value) end.}
struct Box<T>{value:T}impl<T> Source for Box<T>{type Item=T.take(value:Self):Self::Item -> return value.value.}
impl<T:Integer> Service for Box<T>{}
main():u64 -> callback=Service::saved(Box::<u64>{value:17}),return callback()."#;
    assert_eq!(run(src), V::U64(17));
}
#[test]
fn super_trait_nearest_declaration_shadows_ancestor_without_replacing_its_impl() {
    let src = r#"trait A{get(v:Self):u64.}trait B:A{get(v:Self):u64.}trait C:B{}
impl A for u64{get(v:Self):u64 -> return 1.}impl B for u64{get(v:Self):u64 -> return 2.}impl C for u64{}
main():u64 -> n:u64=0,return C::get(n)+A::get(n)."#;
    assert_eq!(run(src), V::U64(3));
}
#[test]
fn super_trait_shell_rejects_stricter_trait_contract_and_keeps_saved_callback() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    let submit = |s: &mut shell::Session, src: &str| {
        let r = s.submit(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        assert_eq!(r.outcome.error, None, "{:?}", r.outcome);
        r
    };
    submit(
        &mut s,
        "trait Source{type Item.take(v:Self):Self::Item.}trait Service:Source where Self::Item:Integer{read(v:Self):Self::Item -> return Service::take(v).}struct Number{value:u64}impl Source for Number{type Item=u64.take(v:Self):Self::Item -> return v.value.}impl Service for Number{}",
    );
    submit(
        &mut s,
        "saved=fn[v:Number=Number{value:9}]():u64 -> return Service::read(v) end",
    );
    assert_eq!(submit(&mut s, "saved()").outcome.reply, Some(V::U64(9)));
    submit(
        &mut s,
        "impl Source for Number{type Item=u64.take(v:Self):Self::Item -> return v.value+1.}",
    );
    assert_eq!(submit(&mut s, "saved()").outcome.reply, Some(V::U64(10)));
    assert!(s.submit("trait Service:Source where Self::Item:Bool{read(v:Self):Self::Item -> return Service::take(v).}").is_err());
    assert_eq!(submit(&mut s, "saved()").outcome.reply, Some(V::U64(10)));
    assert!(s.drop_binding("saved"));
}
