use super::*;
use celc_mir::sum_layout::Value as V;
fn run(source: &str) -> Outcome {
    let e = evaluate(source, Mode::Program, Options::default()).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    e.outcome
}
#[test]
fn heap_trait_static_bounds_generic_impl_and_default_suspend() {
    let source = r#"
 trait Render{fn render(value:Self)->String;fn label(value:Self)->String{return str_concat("item:",Render::render(value));}}
 impl Render for String{fn render(value:Self)->String{std::time::sleep_ms(0);return value;}}
 struct Envelope<T>{value:T}
 impl<T:Render> Render for Envelope<T>{fn render(value:Self)->String{return Render::render(value.value);}}
 fn format<T:Render>(value:T)->String{return Render::label(value);}
 fn main()->String{return format(Envelope{value:"kept"});}
 "#;
    assert_eq!(run(source).reply, Some(V::Text("item:kept".into())));
}
#[test]
fn heap_trait_recursive_generic_list_builds_and_unboxes_beyond_inline_depth() {
    let source = r#"
 struct Link<T>{head:T,tail:Heap<List<T>>}
 enum List<T>{Empty,Next(Link<T>)}
 fn main()->Result<u64,String>{
  nodes:Heap<List<u64>>=heap_new(List::Empty)?;i:u64=0;
  while i<80{nodes=heap_new(List::Next(Link{head:i,tail:nodes}))?,i+=1}
  sum:u64=0;done:bool=false;
  while not done{case heap_unbox(nodes)? of List::Empty -> begin done=true;nodes=heap_new(List::Empty)?; end; List::Next(link) -> begin sum+=link.head;nodes=link.tail; end end}
  return Ok(sum);
 }"#;
    let e = evaluate(
        source,
        Mode::Program,
        Options::default(),
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    assert_eq!(e.outcome.reply, Some(V::Ok(Box::new(V::U64(3160)))));
}
#[test]
fn heap_trait_nongeneric_tree_snapshots_and_recursive_helpers() {
    let source = r#"
 enum Tree{Leaf(u64),Branch(Children)}struct Children{left:Heap<Tree>,right:Heap<Tree>}
 fn sum(tree:Heap<Tree>)->Result<u64,String>{case heap_unbox(tree)? of Tree::Leaf(n) -> begin return Ok(n); end; Tree::Branch(children) -> begin return Ok(sum(clone(children.left))?+sum(children.right)?); end end}
 fn main()->Result<u64,String>{root=heap_new(Tree::Branch(Children{left:heap_new(Tree::Leaf(2))?,right:heap_new(Tree::Leaf(3))?}))?;
  snapshot=clone(root);assert(sum(snapshot)?==5);return sum(root);
 }"#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(5)))));
}
#[test]
fn heap_trait_rejects_incoherent_incomplete_or_invalid_contracts_and_hidden_capabilities() {
    for source in [
  "trait Show{fn show(value:Self)->String;}fn main()->String{return Show::show(1);}",
  "trait Show{fn show(value:Self)->String;}impl Show for u64{}fn main()->u64{return 1;}",
  "trait Show{fn show(value:Self)->String;}impl Show for u64{fn show(value:Self)->u64{return value;}}fn main()->u64{return 1;}",
  "trait Show{fn show(value:Self)->String;}impl Show for String{fn show(value:Self)->String{return value;}}impl Show for Text{fn show(value:Self)->String{return value;}}fn main()->u64{return 1;}",
  "trait Show{fn show(value:Self)->String;}impl<T> Show for T{fn show(value:Self)->String{return \"x\";}}impl Show for String{fn show(value:Self)->String{return value;}}fn main()->u64{return 1;}",
  "trait Show{fn show(value:Self)->String;}impl<T:Show> Show for T{fn show(value:Self)->String{return \"x\";}}fn main()->String{return Show::show(1);}",
  "trait Bad{fn bad(value:Self)->Unknown;}fn main()->u64{return 1;}",
  "fn main()->Result<bool,String>{cell:Shared<u64>=shared_new(1)?;hidden:Heap<Shared<u64>>=heap_new(cell)?;return Ok(true);}",
  "fn main()->Result<bool,String>{f:Fn<u64>=fn()->u64{return 1;};hidden=heap_new(f)?;return Ok(true);}",
  "actor Probe{on Ping()->u64{return 1;}}fn main()->Result<bool,String>{p=spawn(Probe);hidden=heap_new(p)?;return Ok(true);}",
  "fn main()->Result<u64,String>{node:Heap<u64>=heap_new(1)?;heap_unbox(node)?;return heap_unbox(node);}",
  "fn main()->Result<Heap<u64>,String>{return heap_new(1);}fn access(value:Heap<u64>)->Binary{return value.__cel_heap_bytes;}",
  "fn heap_new(value:u64)->u64{return value;}fn main()->u64{return 1;}",
 ]{assert!(evaluate(source,Mode::Program,Options::default()).is_err(),"accepted {source}");}
}
#[test]
fn heap_trait_nominal_and_actor_trait_constraints_are_enforced() {
    let source = r#"trait Score{fn score(value:Self)->u64;}impl Score for u64{fn score(value:Self)->u64{return value;}}
 struct Item<T:Score>{value:T}actor Worker<T:Score>{on Read(item:Item<T>)->u64{return Score::score(item.value);}}
 fn main()->Result<u64,String>{w=spawn(Worker::<u64>);p=request(w,Worker::<u64>::Read(Item{value:9}));r=receive(p,Worker::<u64>::Read,1000);stop(w,Worker::<u64>);case r? of Some(value) -> begin return Ok(value); end; None -> begin return Err("timeout"); end end}"#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(9)))));
    let bad = source
        .replace("Worker::<u64>", "Worker::<String>")
        .replace("Item{value:9}", "Item{value:\"bad\"}");
    assert!(evaluate(&bad, Mode::Program, Options::default()).is_err());
}
#[test]
fn heap_trait_shell_keeps_heap_values_and_rejects_reachable_schema_changes() {
    let mut s = shell::Session::new(shell::Config::default()).unwrap();
    let submit = |s: &mut shell::Session, source: &str| {
        let r = s
            .submit(source)
            .unwrap_or_else(|e| panic!("{source}: {e:?}"));
        assert_eq!(r.outcome.error, None, "{:?}", r.outcome);
        r
    };
    submit(&mut s,"struct Item{value:u64}trait Score{fn score(value:Self)->Result<u64,String>;}impl Score for Heap<Item>{fn score(value:Self)->Result<u64,String>{return Ok(heap_unbox(value)?.value);}}");
    submit(
        &mut s,
        "node:Result<Heap<Item>,String>=heap_new(Item{value:9});",
    );
    submit(&mut s,"callback=fn[node:Result<Heap<Item>,String>=clone(node)]()->Result<u64,String>{return Score::score(node?);};");
    assert_eq!(
        submit(&mut s, "callback()").outcome.reply,
        Some(V::Ok(Box::new(V::U64(9))))
    );
    assert!(s.drop_binding("node"));
    assert!(s.submit("struct Item{value:u64,revision:u64}").is_err());
    submit(&mut s,"impl Score for Heap<Item>{fn score(value:Self)->Result<u64,String>{std::time::sleep_ms(0);return Ok(heap_unbox(value)?.value+1);}}");
    assert_eq!(
        submit(&mut s, "callback()").outcome.reply,
        Some(V::Ok(Box::new(V::U64(10))))
    );
    assert!(s.drop_binding("callback"));
}
#[test]
fn heap_trait_heap_payload_inside_actor_state_roundtrips_and_stops_cleanly() {
    let source = r#"struct Item{value:u64,next:Option<Heap<Item>>}
 actor Holder{state{item:Option<Heap<Item>>=None;}
  on Put(value:Heap<Item>)->Result<bool,String>{state.item=Some(value);return Ok(true);}
  on Read()->Result<u64,String>{case clone(state.item) of Some(data) -> begin return Ok(heap_unbox(data)?.value); end; None -> begin return Err("empty"); end end}
 }
 actor Root{state{holder:Option<ActorRef<Holder>>=None;}
  on Init()->Result<bool,String>{h=spawn(Holder);data:Heap<Item>=heap_new(Item{value:9,next:None})?;pending=request(h,Holder::Put(data));case receive(pending,Holder::Put,1000)? of Some(result) -> begin result?;state.holder=Some(h);return Ok(true); end; None -> begin return Err("timeout"); end end}
  on Read()->Result<u64,String>{case state.holder of Some(h) -> begin pending=request(h,Holder::Read());case receive(pending,Holder::Read,1000)? of Some(result) -> begin return result; end; None -> begin return Err("timeout"); end end end; None -> begin return Err("missing"); end end}
  on Clear(){case state.holder of Some(h) -> begin stop(h,Holder);state.holder=None; end; None -> begin end end}
 }"#;
    let mut session = resident::Plan::compile(source, "Root", Default::default())
        .unwrap_or_else(|e| panic!("{e:?}"))
        .start()
        .unwrap();
    assert_eq!(
        session.request("Init()").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::Bool(true))))
    );
    assert_eq!(
        session.request("Read()").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::U64(9))))
    );
    assert_eq!(session.request("Clear()").unwrap().outcome.error, None);
}
#[test]
fn heap_trait_default_closure_captures_concrete_self() {
    let source = r#"trait Factory{fn callback(value:Self)->Fn<Self>{return fn[value:Self]()->Self{return value;};}}impl Factory for String{}
 fn main()->String{callback=Factory::callback("kept");return callback();}"#;
    assert_eq!(run(source).reply, Some(V::Text("kept".into())));
}
