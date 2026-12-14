//! Targeted regression coverage for async control flow and prepared execution.
use super::*;
#[path = "scalar_fuzz_tests.rs"]
mod scalar_fuzz_tests;
fn frame(source:&str,parameters:&[Value],options:Options)->Frame{
    let ast=celc_parser::parse(source).unwrap();
    let program=Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap());
    Frame::with_program(Arc::new(CodeImage::new(1,[0;32],1,())),program,parameters,options).unwrap()
}
#[test]
fn async_binary_readers_fit_a_small_budget_after_await() {
    let options = Options { max_memory_bytes: 64 * 1024, ..Options::default() };
    let data = Value::Bytes(vec![65; 4096].into());
    for check in [
        "std::binary::read_i64(data, 0, 8, false) == 65",
        "std::binary::read_f64(data, 0, 32, false) > 0.0",
        "case std::binary::read_utf8_char(data, 0) of Some(_) -> true; _ -> false end",
    ] {
        let source = format!("async fn entry(data: Binary)->bool {{ await std::time::sleep_ms(0); return {check}; }}");
        let mut run = frame(&source, std::slice::from_ref(&data), options.clone());
        assert_eq!(drive(&mut run), (Poll::Complete(Some(Value::Bool(true))), 1), "{check}");
    }
}

#[test]
fn async_match_generic_payloads_and_loop_transfers_follow_selected_arms(){
 let source=r#"enum Event{Data(String),Empty}
 async fn echo<T>(value:T)->T{await std::time::sleep_ms(0);return value;}
 async fn entry()->i64{
  event=await echo(Event::Data("kept"));count=0;total=0;
  case event of Event::Data(text) -> begin saved_text=await echo(text);print(saved_text); end; Event::Empty -> begin await std::time::sleep_ms(0); end end
  while count<4{count+=1;case count of 1 -> begin await std::time::sleep_ms(0);continue; end; 3 -> begin await std::time::sleep_ms(0);break; end; _ -> begin total+=await echo(count); end end}
  result:Result<Vec<i64>,String>=Ok(vec_from([2,3]));
  case await echo(result) of Ok(values) -> begin saved=await echo(values);if len(saved)==2 -> begin return total+2; end end return -2; end; Err(message) -> begin print(message);return -1; end end
 }"#;
 let mut frame=frame(source,&[],Options::default());let(result,waits)=drive(&mut frame);
 assert_eq!(result,Poll::Complete(Some(Value::I64(4))));assert_eq!(waits,7);assert_eq!(frame.take_output(),b"kept");
}
#[test]
fn async_expression_owned_reads_mutation_targets_and_unsigned_context_survive_waits(){
 let source=r#"async fn text()->String{await std::time::sleep_ms(0);return "same";}
 async fn number()->u64{await std::time::sleep_ms(0);return 3;}
 fn sum(a:u64,b:u64)->u64{return a+b;}
 async fn entry()->u64{
  value="same";first:u64=1;values:Vec<u64>=vec_from([first]);
  if value==await text() -> begin print(value); end end
  vec_push(values,await number());
  return sum(1,await number())+len(values);
 }"#;
 let mut frame=frame(source,&[],Options::default());assert_eq!(drive(&mut frame),(Poll::Complete(Some(Value::U64(6))),3));assert_eq!(frame.take_output(),b"same");
}
#[test]
fn async_expression_arithmetic_arguments_and_compound_assignments_preserve_order(){
 let source=r#"
 fn mark(label:String,value:i64)->i64{print(label);return value;}
 fn pair(a:i64,b:i64)->i64{return a*10+b;}
 async fn number(label:String,value:i64)->i64{print(label);await std::time::sleep_ms(0);return value;}
 async fn entry()->i64{
  value=mark("a",2)+await number("b",3)*await number("c",4);
  value+=await number("d",1);
  nested=await number("g",pair(mark("e",1),await number("f",2)));
  if await number("h",value)>10 andalso pair(await number("i",1),2)==12 -> begin
   return value+nested+pair(mark("j",2),await number("k",3));
   end end return 0;
 }"#;
 let mut frame=frame(source,&[],Options::default());
 let(result,waits)=drive(&mut frame);
 assert_eq!(result,Poll::Complete(Some(Value::I64(50))));assert_eq!(waits,8);
 assert_eq!(frame.take_output(),b"abcdefghijk");
 let mut failed=super::control_tests::frame(r#"fn explode(value:i64)->i64{return 10/value;}
 fn pair(a:i64,b:i64)->i64{return a+b;} async fn number()->i64{print("unexpected");await std::time::sleep_ms(0);return 1;}
 async fn entry()->i64{return pair(explode(0),await number());}"#,&[],Options::default());
 let(result,waits)=drive(&mut failed);assert!(matches!(result,Poll::Failed(_)));assert_eq!(waits,0);assert!(failed.take_output().is_empty());
}
#[test]
fn async_composition_preserves_short_circuit_order_and_loop_rechecks(){
 let source=r#"
 async fn flag(label:String,value:bool)->bool{print(label);await std::time::sleep_ms(0);return value;}
 async fn entry()->bool{
  accepted=false andalso await flag("skip1",true);
  accepted=await flag("a",true) andalso not await flag("b",false);
  if accepted orelse await flag("skip2",false) -> begin  end end
  count=0;while count<2 andalso await flag("c",true){count+=1;continue;}
  return await flag("d",false) orelse await flag("e",true);
 }"#;
 for slice in [1,32]{
  let mut execution=frame(source,&[],Options::default());let mut waits=0;
  let result=loop{match execution.poll(slice){
   Poll::Yielded=>{},Poll::Awaiting(ticket)=>{execution.take_request().unwrap();waits+=1;execution.resume(ticket,None).unwrap();},
   result=>break result,
  }};
  assert_eq!(result,Poll::Complete(Some(Value::Bool(true))));assert_eq!(waits,6);assert_eq!(execution.take_output(),b"abccde");
 }
}
#[test]
fn awaited_inputs_repeat_conditions_and_evaluate_iterables_once(){
 let source=r#"
 async fn ready(value:i64)->bool{print_i64(value);await std::time::sleep_ms(0);return value<3;}
 async fn values()->Vec<i64>{print("load");await std::time::sleep_ms(0);return vec_from([1,2,3]);}
 async fn entry()->i64{
  count=0;total=0;
  while await ready(count){count+=1;if count==2 -> begin continue; end end total+=count;}
  if await ready(0) -> begin total+=10; end; _ -> begin total=100; end end
  for value in await values(){total+=value;}
  return total;
 }"#;
 for slice in [1,32]{
  let mut execution=frame(source,&[],Options::default());let mut waits=0;
  let result=loop{match execution.poll(slice){
   Poll::Yielded=>{},Poll::Awaiting(ticket)=>{let request=execution.take_request().unwrap();assert_eq!(request.callee,"std::time::sleep_ms");waits+=1;execution.resume(ticket,None).unwrap();},
   result=>break result,
  }};
  assert_eq!(result,Poll::Complete(Some(Value::I64(20))));assert_eq!(waits,6);assert_eq!(execution.take_output(),b"01230load");
 }
}
#[test]
fn awaited_inputs_execute_empty_bodies_and_preserve_cancellation(){
 let source="async fn check()->bool{print(\"check\");await std::time::sleep_ms(0);return false;} async fn values()->Vec<i64>{print(\"load\");return vec_from([1,2]);} async fn entry(){if (await check()) -> begin  end end while (await check()){}for _ in await values(){}}";
 let mut execution=frame(source,&[],Options::default());assert_eq!(drive(&mut execution),(Poll::Complete(None),2));assert_eq!(execution.take_output(),b"checkcheckload");
 let flag=Arc::new(AtomicBool::new(false));
 let mut execution=frame(source,&[],Options{cancel:Some(Arc::clone(&flag)),..Default::default()});
 let ticket=loop{match execution.poll(32){Poll::Yielded=>{},Poll::Awaiting(ticket)=>break ticket,other=>panic!("{other:?}")}};
 execution.take_request().unwrap();flag.store(true,Ordering::Release);assert!(execution.resume(ticket,None).is_err());
}
#[test]
fn nested_sum_projection_reuses_only_the_destination_box_and_keeps_clone_costs() {
    use celc_mir::sum_layout::SumVariant;
    let source="async fn entry(a:Result<Option<String>,String>,b:Option<String>)->bool{return true;}";
    let some=|s:&str| Value::Some(Box::new(Value::Text(s.to_owned())));
    let initial=Value::Ok(Box::new(some("source")));
    let mut f=frame(source,&[initial,some("old")],Options::default());
    let m=f.machine.as_mut().unwrap().for_jit();
    let (src,dest)=(m.function.parameters[0],m.function.parameters[1]);
    let address=|v:&Value| match v {
        Value::Some(child)=>std::ptr::from_ref(child.as_ref()) as usize,
        _=>panic!("expected a boxed Option"),
    };
    let old_box=address(m.read_ref(dest).unwrap());
    let mut padded=String::with_capacity(128);
    padded.push_str("fresh");
    m.write(src,Value::Ok(Box::new(Value::Some(Box::new(Value::Text(padded)))))).unwrap();
    let source_bytes=m.register_bytes(src).unwrap();
    let op=nested::Op::Extract{dest,source:src,variant:SumVariant::Ok};
    m.operation_moving(&op,false).unwrap();
    assert_eq!(address(m.read_ref(dest).unwrap()),old_box);
    assert_eq!(m.read(dest).unwrap(),some("fresh"));
    assert_eq!(m.register_bytes(dest).unwrap(),crate::eval::logical_value_bytes(&some("fresh")).unwrap());
    assert_eq!(m.register_bytes(src).unwrap(),source_bytes);
    let Value::Ok(inner)=m.read_ref(src).unwrap() else {unreachable!()};
    assert_ne!(address(inner),old_box);
    assert_eq!(m.operation_moving(&nested::Op::Extract{dest,source:src,variant:SumVariant::Err},false),Err(Fault::WrongVariant));
    assert_eq!(address(m.read_ref(dest).unwrap()),old_box);

    // Exercise failure before changing the destination or its shared budget.
    m.write(src,Value::Ok(Box::new(some("larger replacement")))).unwrap();
    m.memory.as_mut().unwrap().live=usize::MAX;
    let old_bytes=m.register_bytes(dest).unwrap();
    assert!(matches!(m.operation_moving(&op,false),Err(Fault::InvalidValue(_))));
    assert_eq!(m.read(dest).unwrap(),some("fresh"));
    assert_eq!(address(m.read_ref(dest).unwrap()),old_box);
    assert_eq!(m.register_bytes(dest).unwrap(),old_bytes);
    assert_eq!(m.memory.as_ref().unwrap().live,usize::MAX);
}

#[test]
fn borrowed_projection_keeps_aggregate_sources_and_copy_outputs_independent(){
 let source="struct Item{values:[i64;3],label:String} async fn entry(item:Item)->i64{saved:[i64;3]=item.values;item.values[1]+=10;if item.label!=\"same\" -> begin return 0; end end return saved[1]+item.values[1]+item.values[0];}";
 let argument=Value::Record(vec![Value::Array(vec![Value::I64(1),Value::I64(2),Value::I64(3)]),Value::Text("same".into())]);
 for slice in [1,64]{
  let mut execution=frame(source,std::slice::from_ref(&argument),Options::default());
  let result=loop{match execution.poll(slice){Poll::Yielded=>{},done=>break done}};
  assert_eq!(result,Poll::Complete(Some(Value::I64(15))));
 }
 assert_eq!(argument,Value::Record(vec![Value::Array(vec![Value::I64(1),Value::I64(2),Value::I64(3)]),Value::Text("same".into())]));
}
#[test]
fn slice_pin_tracks_recursive_helpers_and_segment_changes(){
 let source="fn sum(value:i64)->i64{if value==0 -> begin return 0; end end return value+sum(value-1);} async fn child(value:i64)->i64{return sum(value);} async fn entry(value:i64)->i64{first:i64=await child(value);return sum(first);}";
 let mut expected=None;
 for slice in [1,2,17,64,16384]{
  let mut execution=frame(source,&[Value::I64(3)],Options::default());
  execution.set_strict_audit(true);
  let outcome=loop{match execution.poll(slice){Poll::Yielded=>{},terminal=>break terminal}};
  assert_eq!(outcome,Poll::Complete(Some(Value::I64(21))));
  let stats=execution.statistics();let cost=(stats.steps,stats.fuel_used,stats.max_depth,stats.peak_memory_bytes);
  if let Some(expected)=expected{assert_eq!(cost,expected);}else{expected=Some(cost);}
 }
}
#[test]
fn parallel_phi_rotations_survive_small_and_large_merge_sets(){
 for count in [2,6]{
  let names=(0..count).map(|index|format!("x{index}")).collect::<Vec<_>>();
  let declarations=names.iter().enumerate().map(|(index,name)|format!("{name}:i64={};",index+1)).collect::<String>();
  let assignments=(0..count-1).map(|index|format!("{}={};",names[index],names[index+1])).collect::<String>();
  let result=names.iter().enumerate().map(|(index,name)|format!("{name}*{}",10i64.pow(index as u32))).collect::<Vec<_>>().join("+");
  let source=format!("async fn entry()->i64{{{declarations}i:i64=0;while i<3{{saved:i64=x0;{assignments}{}=saved;i+=1;}}return {result};}}",names.last().unwrap());
  let mut values=(1..=count as i64).collect::<Vec<_>>();values.rotate_left(3%count);
  let expected=values.iter().enumerate().map(|(index,value)|value*10i64.pow(index as u32)).sum();
  let mut execution=frame(&source,&[],Options::default());
  assert_eq!(drive(&mut execution),(Poll::Complete(Some(Value::I64(expected))),0));
 }
}
#[test]
fn prepared_program_matches_checked_calls_and_await_boundaries(){
 let source="fn bump(value:i64)->i64{return value+1;} async fn child(value:i64)->i64{await std::time::sleep_ms(0);return bump(value);} async fn entry(value:i64)->i64{result:i64=await child(value);return bump(result);}";
 let ast=celc_parser::parse(source).unwrap();
 let program=Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap());
 let executable=Executable::prepare(Arc::clone(&program)).unwrap();
 let image=Arc::new(CodeImage::new(9,[4;32],1,()));
 for input in [0,10,100]{
  let mut checked=Frame::with_program(Arc::clone(&image),Arc::clone(&program),&[Value::I64(input)],Options::default()).unwrap();
  let mut cached=Frame::with_executable(Arc::clone(&image),Arc::clone(&executable),&[Value::I64(input)],Options::default()).unwrap();
  assert_eq!(drive(&mut checked),drive(&mut cached));
  assert_eq!(cached.statistics().fuel_used,checked.statistics().fuel_used);
  assert_eq!(cached.statistics().peak_memory_bytes,checked.statistics().peak_memory_bytes);
  assert_eq!(cached.code_image().version,9);
 }
}
#[test]
fn prepared_program_retains_per_invocation_controls_and_values(){
 let ast=celc_parser::parse("async fn entry(value:i64)->i64{return value+1;}").unwrap();
 let executable=Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap())).unwrap();
 let image=Arc::new(CodeImage::new(1,[0;32],1,()));
 let make=|values:&[Value],options|Frame::with_executable(Arc::clone(&image),Arc::clone(&executable),values,options);
 assert!(matches!(make(&[Value::Bool(true)],Options::default()),Err(Error::ReplyType(_))));
 assert!(matches!(make(&[Value::I64(1)],Options{max_memory_bytes:1,..Options::default()}),Err(Error::MemoryExceeded)));
 assert!(matches!(make(&[Value::I64(1)],Options{deadline:Some(Instant::now()),..Options::default()}),Err(Error::DeadlineExceeded)));
 let flag=Arc::new(AtomicBool::new(false));
 let mut cancelled=make(&[Value::I64(1)],Options{cancel:Some(Arc::clone(&flag)),..Options::default()}).unwrap();
 flag.store(true,Ordering::Release);assert_eq!(cancelled.poll(32),Poll::Failed(Error::Cancelled));
 let mut healthy=make(&[Value::I64(9)],Options::default()).unwrap();
 assert_eq!(drive(&mut healthy),(Poll::Complete(Some(Value::I64(10))),0));
}
fn drive(frame:&mut Frame)->(Poll,usize){
    let mut waits=0;
    for _ in 0..10_000{
        match frame.poll(32){
            Poll::Yielded=>{},
            Poll::Awaiting(ticket)=>{
                let request=frame.take_request().unwrap();assert_eq!(request.callee,"std::time::sleep_ms");assert_eq!(request.ticket,ticket);
                waits+=1;frame.resume(ticket,None).unwrap();
            },
            terminal=>return (terminal,waits),
        }
    }
    panic!("async graph did not terminate within test bound")
}
#[test]
fn branch_loop_and_early_return_follow_exact_edges(){
    let mut frame=frame("async fn entry(value:i64)->i64{if value<0 -> begin return value; end end while value<4{value+=1;if value==2 -> begin continue; end end await std::time::sleep_ms(0);if value==3 -> begin break; end end }return value;}",&[Value::I64(0)],Options::default());
    let (result,waits)=drive(&mut frame);
    assert_eq!(result,Poll::Complete(Some(Value::I64(3))));assert_eq!(waits,2);
    assert_eq!(frame.stats.max_depth,1);
}
#[test]
fn loop_wait_generations_reject_previous_ticket(){
    let mut frame=frame("async fn entry(value:i64)->i64{while value<2{await std::time::sleep_ms(0);value+=1;}return value;}",&[Value::I64(0)],Options::default());
    fn waiting(frame:&mut Frame)->AwaitRequest{
        for _ in 0..100{match frame.poll(32){Poll::Yielded=>{},Poll::Awaiting(_)=>return frame.take_request().unwrap(),other=>panic!("expected wait, got {other:?}")}}
        panic!("missing wait")
    }
    let first=waiting(&mut frame);frame.resume(first.ticket,None).unwrap();let second=waiting(&mut frame);
    assert_ne!(first.ticket,second.ticket);assert_eq!(frame.resume(first.ticket,None),Err(Error::StaleTicket));
    frame.resume(second.ticket,None).unwrap();assert_eq!(drive(&mut frame).0,Poll::Complete(Some(Value::I64(2))));
}

#[test]
fn resumable_nif_uses_the_declared_native_symbol_after_await(){
 let source="fn __cel_nif__fast_math__add(a:i64,b:i64)->i64{return -91;} async fn entry()->i64{await std::time::sleep_ms(0);return __cel_nif__fast_math__add(12,30);}";
 let root=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
 let dir=root.join("target/resumable-nif-tests").join(std::process::id().to_string());
 std::fs::create_dir_all(&dir).unwrap();
 let library=dir.join(format!("{}fast_math{}",std::env::consts::DLL_PREFIX,std::env::consts::DLL_SUFFIX));
 let output=std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(||"rustc".into()))
  .args(["--edition=2021","--crate-type=cdylib","--crate-name=fast_math"]).arg(root.join("examples/rust-nif/native/fast_math/src/lib.rs"))
  .arg("-o").arg(&library).output().unwrap();
 assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
 crate::nif::register_library("fast_math",&library).unwrap();
 let mut run=frame(source,&[],Options::default());
 assert_eq!(drive(&mut run),(Poll::Complete(Some(Value::I64(42))),1));
 assert_eq!(run.statistics().backend,"cranelift-jit");
 let mut text=frame(r#"fn __cel_nif__fast_math__reverse_str(input:String)->String{return "";} async fn entry()->String{await std::time::sleep_ms(0);return __cel_nif__fast_math__reverse_str("abc");}"#,&[],Options::default());
 assert_eq!(drive(&mut text),(Poll::Complete(Some(Value::Text("cba".into()))),1));
 let mut wrong_type=frame("fn __cel_nif__fast_math__add(a:i64,b:i64)->bool{return false;} async fn entry()->bool{return __cel_nif__fast_math__add(1,2);}",&[],Options::default());
 assert!(matches!(drive(&mut wrong_type),(Poll::Failed(Error::Machine(Fault::InvalidValue(_))),0)));
 let mut missing=frame(&source.replace("fast_math","missing_fast_math"),&[],Options::default());
 assert!(matches!(drive(&mut missing),(Poll::Failed(Error::Machine(Fault::InvalidPlan(reason))),1) if reason.contains("not loaded")));
 // Each NIF call site has its own ABI. The final call must reach the real
 // library with argc=1, even after a successful argc=2 call to the same symbol.
 let ordinary=celc_parser::parse(r#"fn entry()->i64 {
  sum:i64=nif_call("fast_math","add",20,22);print_i64(sum);
  text:String=nif_call("fast_math","reverse_str","cba");print(text);
  bad:i64=nif_call("fast_math","add",20);return bad;
 }"#).unwrap();
 let program=crate::eval::Program::new(celc_mir::nested::lower(&ordinary).unwrap()).unwrap();
 let outcome=program.run("entry",&[],crate::eval::Options::default());
 assert_eq!(outcome.stats.backend,"cranelift-jit");
 assert_eq!(outcome.output,b"42abc");
 assert!(matches!(outcome.error,Some(crate::eval::Error::InvalidPlan(reason)) if reason.contains("expects 2 i64 args")));
}

#[test]
fn an_ordinary_call_after_await_keeps_its_guest_fuel_across_slices() {
 let helper="fn sum(n:u64)->u64 {if n==0 -> begin return 0; end end return n+sum(n-1);}";
 let src=format!("{helper} async fn entry(n:u64)->u64 {{ a=sum(n); await std::time::sleep_ms(0); return a+sum(n); }}");
 let exe=Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&celc_parser::parse(&src).unwrap(),"entry").unwrap())).unwrap();
 let ordinary=crate::eval::Program::new(celc_mir::nested::lower(&celc_parser::parse(helper).unwrap()).unwrap()).unwrap();
 let native=|n|ordinary.run("sum",&[Value::U64(n)],Default::default()).stats.fuel_used;
 let run=|n,slice|{
  let ledger=Arc::new(SharedBudget::new(64));
  let mut f=Frame::with_executable(Arc::new(CodeImage::new(1,[0;32],1,())),exe.clone(),&[Value::U64(n)],
      Options{shared:Some(ledger.clone()),..Default::default()}).unwrap();
  f.set_strict_audit(true);
  let mut awaits=0;
  let mut yields=0;
  let result=loop{match f.poll(slice){
   Poll::Yielded=>yields+=1,
   Poll::Awaiting(ticket)=>{f.take_request().unwrap();f.resume(ticket,None).unwrap();awaits+=1;},
   end=>break end,
  }};
  (result,f.statistics().fuel_used,awaits,yields)
 };
 let overhead=run(0,1).1;
 let expected=overhead+2*(native(64)-native(0));
 for slice in [1,16,64] {
  let (result,used,awaits,yields)=run(64,slice);
  assert_eq!(result,Poll::Complete(Some(Value::U64(4160))));
  assert_eq!((used,awaits),(expected,1));
  assert!(yields>0);
 }
}

#[test]
fn cooperative_word_loops_match_single_step_costs_and_precise_faults(){
 let source="async fn entry(n:u64,seed:u64)->u64{i:u64=0;total:u64=seed;while i<n{total+=i;i+=1;}return total;}";
 let ast=celc_parser::parse(source).unwrap();
 let exe=Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap())).unwrap();
 let image=Arc::new(CodeImage::new(1,[0;32],1,()));
 for seed in [3,u64::MAX-6]{
  let run=|slice,shared:bool|{
   let shared=shared.then(||Arc::new(SharedBudget::new(64)));
   let mut f=Frame::with_executable(image.clone(),exe.clone(),&[Value::U64(70),Value::U64(seed)],
    Options{shared:shared.clone(),..Default::default()}).unwrap();
   f.set_strict_audit(true);
   let end=if slice==0{
    // Execute only the general compiled body as the reference. The optimized
    // loop supports mid-block resume, so even poll(1) can use word registers.
    f.stats.backend="cranelift-jit";
    let body=f.machine.as_mut().unwrap().take_jit_body().unwrap().1;
    loop{
     let mut host=FrameHost{frame:&mut f,error:None,send_host:None,poll_budget:1};let mut one=1;
     match body.run(&mut host,&mut one){
      Ok(crate::resumable_jit::Stop::Complete(done))=>break f.complete_segment(done.reply,None).unwrap(),
      Ok(crate::resumable_jit::Stop::Yielded|crate::resumable_jit::Stop::Switched)=>{},
      Ok(crate::resumable_jit::Stop::Await)=>panic!("unexpected inline await"),
      Err(error)=>break Poll::Failed(host.error.unwrap_or(Error::Machine(error))),
     }
    }
   }else{loop{match f.poll(slice){Poll::Yielded=>continue,done=>break done}}};
   let stats=f.statistics();assert_eq!(stats.backend,"cranelift-jit");
   (end,stats.steps,stats.fuel_used,stats.peak_memory_bytes)
  };
  let reference=run(0,false);
  if seed==3{assert_eq!(reference.0,Poll::Complete(Some(Value::U64(2418))));}
  for slice in [1,4,16,256,16384]{for shared in [false,true]{assert_eq!(run(slice,shared),reference);}}
 }
}

#[test]
fn scalar_batches_match_the_single_step_jit_at_every_yield() {
    let source = "async fn entry(n:u64,seed:u64)->u64 {
        i:u64=0; acc:u64=seed; while i<n {
          if i%2==0 -> begin acc+=i; end; _ -> begin acc+=2; end end
          i+=1;
        } return acc; }";
    check_scalar_yields(source, 25, &[1, u64::MAX-25],
        &[1, 2, 3, 7, 16, 31, 256]);
}

#[test]
fn funded_nested_loops_preserve_each_resume_and_fault_prefix() {
    // Two headers, unequal branch lengths, and both forward and backward Phis.
    let source = "async fn entry(n:u64,seed:u64)->u64 {
        i:u64=0; acc:u64=seed; while i<n {
            j:u64=0; while j<4 {
                if j%2==0 -> begin acc+=1; end; _ -> begin acc+=j*2; end end
                j+=1;
            }
            i+=1;
        } return acc; }";
    check_scalar_yields(source, 40, &[7, u64::MAX-175],
        &[7, 31, 32, 63, 256, 257, 16_384]);
}

fn check_scalar_yields(source: &str, n: u64, cases: &[u64], slices: &[u32]) {
    let ast = celc_parser::parse(source).unwrap();
    let exe = Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap())).unwrap();
    let image = Arc::new(CodeImage::new(1, [0;32], 1, ()));
    for &seed in cases {
        for &slice in slices {
            let new_frame = || Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(n), Value::U64(seed)],
                Options { cancel: Some(Arc::new(AtomicBool::new(false))), ..Default::default() }).unwrap();
            let mut fast = new_frame();
            fast.set_strict_audit(true);
            let mut reference = new_frame();
            reference.set_strict_audit(true);
            let body = reference.machine.as_mut().unwrap().take_jit_body().unwrap().1;
            assert!(body.scalar.is_some());
            loop {
                let actual = fast.poll(slice);
                let mut expected = Poll::Yielded;
                for _ in 0..slice {
                    let mut host = FrameHost { frame: &mut reference, error: None, send_host: None, poll_budget: 0 };
                    match body.run(&mut host, &mut 1) {
                        Ok(crate::resumable_jit::Stop::Yielded) => (),
                        Ok(crate::resumable_jit::Stop::Complete(done)) => {
                            expected = reference.complete_segment(done.reply,None).unwrap(); break;
                        }
                        Err(e) => { expected = Poll::Failed(host.error.unwrap_or(Error::Machine(e))); break; }
                        Ok(crate::resumable_jit::Stop::Switched) => panic!("unexpected guest call"),
                        Ok(crate::resumable_jit::Stop::Await) => panic!("unexpected inline await"),
                    }
                }
                assert_eq!(actual, expected);
                let a = fast.statistics(); let b = reference.statistics();
                assert_eq!((a.steps,a.fuel_used,a.peak_memory_bytes), (b.steps,b.fuel_used,b.peak_memory_bytes));
                if actual != Poll::Yielded { break; }
                let a = fast.machine.as_ref().unwrap(); let b = reference.machine.as_ref().unwrap();
                assert_eq!((a.cursor,&a.registers), (b.cursor,&b.registers));
            }
        }
    }
}

#[test]
fn scalar_resume_revalidates_the_file_after_mutable_access() {
    let mut frame = frame(
        "async fn entry(n:u64)->u64{i:u64=0;while i<n{i+=1;}return i;}",
        &[Value::U64(8192)], Options::default(),
    );
    frame.set_strict_audit(true);
    assert_eq!(frame.poll(256), Poll::Yielded);
    let machine = frame.machine.as_mut().unwrap();
    let body = machine.take_jit_body().unwrap().1;
    let kernel = body.scalar.as_ref().unwrap();
    let mut quantum = 256;
    kernel.run(machine, &mut frame.options, None, 0, 0, &mut quantum, &mut frame.stats).unwrap();
    assert_eq!(quantum, 0);
    let n = machine.function.parameters[0];
    machine.registers[n.0] = Some(Value::I64(-1));
    let before = (machine.cursor, frame.stats.fuel_used, frame.stats.steps);
    quantum = 256;
    kernel.run(machine, &mut frame.options, None, 0, 0, &mut quantum, &mut frame.stats).unwrap();
    assert_eq!(quantum, 256);
    assert_eq!((machine.cursor, frame.stats.fuel_used, frame.stats.steps), before);
}

#[test]
fn partial_scalar_phi_edges_preserve_signed_and_boolean_registers_at_yield() {
    let source = "async fn entry(n:u64,seed:i64)->i64 {
        i:u64=0; acc:i64=seed; flag=false; while i<n {
            if i==17 -> begin flag=true; end end
            if flag -> begin acc-=3; end; _ -> begin acc+=2; end end
            i+=1;
        } return acc; }";
    for slice in [1, 7, 256] {
        let args = [Value::U64(33), Value::I64(-41)];
        let mut actual = frame(source, &args, Options::default());
        let mut reference = frame(source, &args, Options::default());
        let body = reference.machine.as_mut().unwrap().take_jit_body().unwrap().1;
        assert!(body.scalar.is_some());
        loop {
            let result = actual.poll(slice);
            let mut expected = Poll::Yielded;
            for _ in 0..slice {
                let mut host = FrameHost { frame: &mut reference, error: None, send_host: None, poll_budget: 0 };
                match body.run(&mut host, &mut 1).unwrap() {
                    crate::resumable_jit::Stop::Yielded => (),
                    crate::resumable_jit::Stop::Complete(done) => {
                        expected = reference.complete_segment(done.reply,None).unwrap();
                        break;
                    }
                    crate::resumable_jit::Stop::Switched => panic!("unexpected guest call"),
                    crate::resumable_jit::Stop::Await => panic!("unexpected inline await"),
                }
            }
            assert_eq!(result, expected);
            assert_eq!((actual.stats.steps, actual.stats.fuel_used), (reference.stats.steps, reference.stats.fuel_used));
            if result != Poll::Yielded {
                assert_eq!(result, Poll::Complete(Some(Value::I64(-55))));
                break;
            }
            let a = actual.machine.as_ref().unwrap();
            let b = reference.machine.as_ref().unwrap();
            assert_eq!((a.cursor, &a.registers), (b.cursor, &b.registers));
        }
    }
}

#[test]
fn funded_scalar_block_observes_cancellation_before_charging_entry() {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut frame = frame(
        "async fn entry(n:u64)->u64{i:u64=0; total:u64=0; while i<n{total+=i; i+=1;}return total;}",
        &[Value::U64(8192)],
        Options { cancel: Some(cancel.clone()), ..Default::default() },
    );
    frame.set_strict_audit(true);
    assert_eq!(frame.poll(256), Poll::Yielded);
    while frame.machine.as_ref().unwrap().cursor.entered {
        assert_eq!(frame.poll(1), Poll::Yielded);
    }
    let machine = frame.machine.as_mut().unwrap();
    let body = machine.take_jit_body().unwrap().1;
    let kernel = body.scalar.as_ref().unwrap();
    let before = (machine.cursor, frame.stats.fuel_used, frame.stats.steps);
    cancel.store(true, Ordering::Release);
    let mut quantum = 256;
    // Enter the compiled kernel directly so the outer poll's precheck
    // cannot mask a missing cancellation check in the funded block.
    let result = kernel.run(machine, &mut frame.options, None, 0, 0, &mut quantum, &mut frame.stats);
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(quantum, 256);
    assert_eq!((machine.cursor, frame.stats.fuel_used, frame.stats.steps), before);
}

#[test]
fn cooperative_word_loop_observes_shared_cancellation_while_running(){
 let source="async fn entry(n:u64)->u64{i:u64=0;while i<n{i+=1;}return i;}";
 let cancel=Arc::new(AtomicBool::new(false));let ledger=Arc::new(SharedBudget::new(64));
 let mut f=frame(source,&[Value::U64(u64::MAX)],Options{cancel:Some(cancel.clone()),shared:Some(ledger.clone()),..Default::default()});
 let polls=Arc::new(std::sync::atomic::AtomicU64::new(0));
 let seen=Arc::clone(&polls);
 let worker=std::thread::spawn(move||loop{match f.poll(16384){Poll::Yielded=>{seen.fetch_add(1,Ordering::Release);continue},done=>return (done,f.statistics().fuel_used)}});
 let until=Instant::now()+std::time::Duration::from_secs(3);
 while polls.load(Ordering::Acquire)<2 && Instant::now()<until{std::thread::yield_now();}
 cancel.store(true,Ordering::Release);
 let (done,used)=worker.join().unwrap();
 assert_eq!(done,Poll::Failed(Error::Cancelled));
 assert!(used>=600);
}

#[test]
fn mixed_frame_word_loop_preserves_live_text_and_large_register_sets() {
    // The additions force the same block to write across two initialization masks.
    let adds = "total+=1;".repeat(40);
    let source = format!("async fn entry(n:u64,text:String)->u64{{
        i:u64=0; total:u64=0; while i<n{{{adds}i+=1;}} return total+len(text);}}");
    let ast = celc_parser::parse(&source).unwrap();
    let executable = Executable::prepare(Arc::new(
        celc_async_mir::owned::lower_program(&ast, "entry").unwrap(),
    )).unwrap();
    let run = |slice: u32| {
        let mut frame = Frame::with_executable(Arc::new(CodeImage::new(1, [0;32], 1, ())),
            executable.clone(), &[Value::U64(7), Value::Text("alive".repeat(40))], Options::default()).unwrap();
        frame.set_strict_audit(true);
        let body = frame.machine.as_mut().unwrap().take_jit_body().unwrap().1;
        assert!(body.scalar.is_some());
        let result = if slice == 0 {
            frame.stats.backend = "cranelift-jit";
            loop {
                let mut host = FrameHost {frame: &mut frame, error: None, send_host: None, poll_budget: 0};
                match body.run(&mut host, &mut 1).unwrap() {
                    crate::resumable_jit::Stop::Complete(done) => break frame.complete_segment(done.reply,None).unwrap(),
                    crate::resumable_jit::Stop::Yielded => (),
                    _ => panic!("unexpected frame switch"),
                }
            }
        } else {
            loop { match frame.poll(slice) { Poll::Yielded => (), done => break done } }
        };
        assert_eq!(result, Poll::Complete(Some(Value::U64(480))));
        let stats = frame.statistics();
        (stats.steps, stats.fuel_used, stats.peak_memory_bytes)
    };
    let reference = run(0);
    for slice in [1, 17, 256, 16384] { assert_eq!(run(slice), reference); }
}

#[test]
fn machine_poll_one_yields_at_every_site_inside_ordinary_helper() {
    let source = "fn work(x:u64)->u64{a=x+1;b=a*2;c=b+3;d=c*4;e=d+5;return e+6;}
        fn entry(x:u64)->u64{return work(x);}";
    let ast = celc_parser::parse(source).unwrap();
    let functions: std::collections::HashMap<String, Arc<nested::Function>> = nested::lower(&ast)
        .unwrap()
        .into_iter()
        .map(|f| (f.name.clone(), Arc::new(f)))
        .collect();
    let entry = Arc::clone(&functions["entry"]);
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let mut machine = Machine::with_functions(image, entry, Arc::new(functions), &[Value::U64(10)]).unwrap();
    let mut helper_yields = 0usize;
    let mut total_yields = 0usize;
    loop {
        match machine.poll(1) {
            crate::Poll::Yielded => {
                total_yields += 1;
                if machine.function.name == "work" {
                    helper_yields += 1;
                }
            }
            crate::Poll::Complete(done) => {
                assert_eq!(done.reply, Some(Value::U64(111)));
                break;
            }
            crate::Poll::Failed(fault) => panic!("unexpected fault: {fault:?}"),
        }
    }
    assert!(helper_yields >= 6, "expected per-site yields inside helper, got {helper_yields} (total {total_yields})");
}

#[test]
fn value_builtin_waits_for_slice_credit_and_charges_its_input_once() {
    let source = "async fn entry(text:String)->u64{
        data:Binary=std::text::encode_utf8(text); return len(data); }";
    let new_frame = || frame(source, &[Value::Text("abcdefgh".into())], Options::default());
    let mut f = new_frame();
    let loaded = f.statistics().fuel_used;

    assert_eq!(f.poll(1), Poll::Yielded);
    assert_eq!(f.statistics().fuel_used - loaded, 1, "only the block entry ran");

    assert_eq!(f.poll(1), Poll::Yielded);
    assert_eq!(f.statistics().fuel_used - loaded, 38, "the encoding ran once");

    assert_eq!(f.poll(1), Poll::Complete(Some(Value::U64(8))));
    assert_eq!(f.statistics().fuel_used - loaded, 38);

    let mut funded = new_frame();
    funded.set_strict_audit(true);
    let loaded = funded.statistics().fuel_used;
    assert_eq!(funded.poll(4096), Poll::Complete(Some(Value::U64(8))));
    assert_eq!(funded.statistics().fuel_used - loaded, 38);
}

#[test]
fn async_call_to_ordinary_helper_charges_large_argument_copies() {
    let source = "fn measure(s:String)->u64{return len(s);}
        async fn entry(s:String)->u64{
            return measure(s);
        }";
    let run = |text: String| {
        let mut f = frame(source, &[Value::Text(text)], Options::default());
        f.set_strict_audit(true);
        let after_load = f.statistics().fuel_used;
        loop {
            match f.poll(4096) {
                Poll::Yielded => (),
                Poll::Complete(Some(Value::U64(total))) => {
                    return (total, f.statistics().fuel_used - after_load);
                }
                other => panic!("unexpected poll outcome: {other:?}"),
            }
        }
    };
    let (short_total, short_call_fuel) = run("a".repeat(8));
    let (long_total, long_call_fuel) = run("a".repeat(8192));
    assert_eq!(short_total, 8);
    assert_eq!(long_total, 8192);
    // Copying an 8 KiB string into the helper frame must charge ~128 more fuel than 8 B.
    assert!(
        long_call_fuel >= short_call_fuel + 100,
        "large argument copy was not charged: short={short_call_fuel}, long={long_call_fuel}"
    );
}

#[test]
fn async_call_charges_combined_small_array_arguments() {
    let one_arg = "fn take1(a:[u64;4])->u64{return a[0];}
        async fn entry(a:[u64;4])->u64{return take1(a);}";
    let many_args = "fn take4(a:[u64;4],b:[u64;4],c:[u64;4],d:[u64;4])->u64{return a[0]+b[1]+c[2]+d[3];}
        async fn entry(a:[u64;4])->u64{return take4(a,a,a,a);}";
    let arr = Value::Array(vec![Value::U64(1), Value::U64(2), Value::U64(3), Value::U64(4)]);
    let run = |src: &str| {
        let mut f = frame(src, std::slice::from_ref(&arr), Options::default());
        f.set_strict_audit(true);
        let after_load = f.statistics().fuel_used;
        loop {
            match f.poll(4096) {
                Poll::Yielded => (),
                Poll::Complete(Some(Value::U64(v))) => return (v, f.statistics().fuel_used - after_load),
                other => panic!("unexpected poll outcome: {other:?}"),
            }
        }
    };
    let (v1, fuel1) = run(one_arg);
    let (v4, fuel4) = run(many_args);
    assert_eq!((v1, v4), (1, 10));
    assert!(
        fuel4 > fuel1,
        "combined small-array arguments were not charged: take1={fuel1}, take4={fuel4}"
    );
}

#[test]
fn fast_path_gate_keeps_hot_ordinary_and_async_loops_on_compiled_fast_paths() {
    // 1. Ordinary hot functions (scalar loop, array/binary/vec) must stay on `native-stack`.
    let ordinary_src = "fn sum_loop(n:u64)->u64{i:u64=0;acc:u64=0;while i<n{acc=acc+i*3+1;i=i+1;}return acc;}
        fn array_sum(a:[u64;4])->u64{i:u64=0;acc:u64=0;while i<4{acc=acc+a[i];i=i+1;}return acc;}";
    let ast = celc_parser::parse(ordinary_src).unwrap();
    let program = crate::eval::Program::new(nested::lower(&ast).unwrap()).unwrap();
    let out = program.run("sum_loop", &[Value::U64(100)], crate::eval::Options::default());
    assert_eq!(out.error, None);
    assert_eq!(out.stats.backend, "cranelift-jit");
    assert_eq!(out.stats.jit_frames, "native-stack");
    let arr = Value::Array(vec![Value::U64(1), Value::U64(2), Value::U64(3), Value::U64(4)]);
    let out2 = program.run("array_sum", &[arr], crate::eval::Options::default());
    assert_eq!(out2.error, None);
    assert_eq!(out2.reply, Some(Value::U64(10)));
    assert_eq!(out2.stats.jit_frames, "native-stack");

    // 2. Async scalar loop must compile a `scalar::Kernel`.
    let async_scalar_src = "async fn entry(n:u64)->u64{i:u64=0;acc:u64=0;while i<n{acc=(acc+i)%65521;i=i+1;}return acc;}";
    let mut f = frame(async_scalar_src, &[Value::U64(200)], Options::default());
    let pin = f.machine.as_mut().unwrap().take_jit_body().unwrap();
    assert!(
        pin.1.has_scalar_kernel(),
        "hot async scalar loop should compile scalar::Kernel; skip reasons: {:?}",
        crate::resumable_jit::explain_scalar_skip(&pin.0)
    );
    f.machine.as_mut().unwrap().keep_jit_body(pin);

    // 3. Async array-index loop now ALSO compiles a `scalar::Kernel`.
    let async_index_src = "async fn entry(a:[u64;4])->u64{i:u64=0;acc:u64=0;while i<4{acc=acc+a[i];i=i+1;}return acc;}";
    let mut f_idx = frame(
        async_index_src,
        &[Value::Array(vec![Value::U64(1), Value::U64(2), Value::U64(3), Value::U64(4)])],
        Options::default(),
    );
    let pin_idx = f_idx.machine.as_mut().unwrap().take_jit_body().unwrap();
    assert!(
        pin_idx.1.has_scalar_kernel(),
        "async array index loop should compile scalar::Kernel; skip reasons: {:?}",
        crate::resumable_jit::explain_scalar_skip(&pin_idx.0)
    );
    f_idx.machine.as_mut().unwrap().keep_jit_body(pin_idx);

    // 4. Diagnostic helpers accurately explain why call-containing loops skip `scalar::Kernel`.
    let async_call_src = "fn bump(x:u64)->u64{return x+1;}
        async fn entry(n:u64)->u64{i:u64=0;acc:u64=0;while i<n{acc=bump(acc);i=i+1;}return acc;}";
    let mut f_call = frame(async_call_src, &[Value::U64(5)], Options::default());
    let pin_call = f_call.machine.as_mut().unwrap().take_jit_body().unwrap();
    let reasons = crate::resumable_jit::explain_scalar_skip(&pin_call.0);
    assert!(
        reasons.iter().any(|r| r.contains("Call(bump)")),
        "expected Call(bump) skip reason, got {reasons:?}"
    );
    f_call.machine.as_mut().unwrap().keep_jit_body(pin_call);
}

#[test]
fn scalar_kernel_extended_types_and_readonly_views_match_across_slices() {
    let run_slices = |src: &str, args: &[Value], expect_kernel: bool| -> Value {
        let mut baseline: Option<(Value, u64)> = None;
        for slice in [1u32, 7, 4096] {
            let mut f = frame(src, args, Options::default());
            f.set_strict_audit(true);
            if slice == 4096 && expect_kernel {
                let pin = f.machine.as_mut().unwrap().take_jit_body().unwrap();
                assert!(
                    pin.1.has_scalar_kernel(),
                    "expected scalar::Kernel for {src}; reasons={:?}",
                    crate::resumable_jit::explain_scalar_skip(&pin.0)
                );
                f.machine.as_mut().unwrap().keep_jit_body(pin);
            }
            let reply = loop {
                match f.poll(slice) {
                    Poll::Yielded => (),
                    Poll::Complete(Some(v)) => break v,
                    other => panic!("unexpected poll outcome (slice={slice}): {other:?}"),
                }
            };
            let fuel_used = f.statistics().fuel_used;
            if let Some((ref expected, exp_fuel)) = baseline {
                assert_eq!(&reply, expected, "reply mismatch at slice={slice}");
                assert_eq!(fuel_used, exp_fuel, "fuel mismatch at slice={slice}");
            } else {
                baseline = Some((reply, fuel_used));
            }
        }
        baseline.unwrap().0
    };

    // 1. Narrow integers (u32, i32, u8) with shifts, bitwise, and arithmetic.
    let narrow_src = "async fn entry(n:u32)->u32{
        i:u32=0; acc:u32=1;
        while i<n {
            acc = (acc bxor (i bsl 1)) + ((bnot i) band 15);
            i = i + 1;
        }
        return acc;
    }";
    let narrow_out = run_slices(narrow_src, &[Value::U64(40)], true);
    assert!(matches!(narrow_out, Value::U64(_)));

    // 2. Float (f64 and f32) loops with arithmetic, remainder, negation, and comparisons.
    let f64_src = "async fn entry(n:u64)->f64{
        i:u64=0; acc:f64=0.5;
        while i<n {
            acc = acc + 1.25;
            if acc > 10.0 -> begin acc = (acc % 7.5) + (-0.25); end end
            i = i + 1;
        }
        return acc;
    }";
    let f64_out = run_slices(f64_src, &[Value::U64(50)], true);
    assert!(matches!(f64_out, Value::Float(_)));

    let f32_src = "async fn entry(n:u64)->f32{
        i:u64=0; acc:f32=1.0;
        while i<n {
            acc = acc + 0.5;
            if acc == 5.0 -> begin acc = 1.5; end end
            i = i + 1;
        }
        return acc;
    }";
    let f32_out = run_slices(f32_src, &[Value::U64(30)], true);
    assert!(matches!(f32_out, Value::Float(_)));

    // 3. Read-only Binary Len + Index checksum loop.
    let bin_src = "async fn entry(data:Binary)->u64{
        n:u64=len(data); i:u64=0; acc:u64=0;
        while i<n {
            acc = (acc * 31 + data[i]) % 65521;
            i = i + 1;
        }
        return acc;
    }";
    let payload: Vec<u8> = (0u8..=200).collect();
    let expected_bin = payload.iter().fold(0u64, |acc, &b| (acc * 31 + u64::from(b)) % 65521);
    let bin_out = run_slices(bin_src, &[Value::Bytes(payload.into())], true);
    assert_eq!(bin_out, Value::U64(expected_bin));

    // 4. Read-only Array & Vec Len + Index loops.
    let arr_src = "async fn entry(a:[u64;4])->u64{
        n:u64=len(a); i:u64=0; acc:u64=0;
        while i<n { acc = acc + a[i]; i = i + 1; }
        return acc;
    }";
    let arr_out = run_slices(
        arr_src,
        &[Value::Array(vec![Value::U64(10), Value::U64(20), Value::U64(30), Value::U64(40)])],
        true,
    );
    assert_eq!(arr_out, Value::U64(100));

    // 5. Read-only Struct scalar Field reads inside loop.
    let struct_src = "struct Cfg{step:u64,modulus:u64}
        async fn entry(c:Cfg, n:u64)->u64{
            i:u64=0; acc:u64=0;
            while i<n { acc = (acc + c.step) % c.modulus; i = i + 1; }
            return acc;
        }";
    let struct_out = run_slices(
        struct_src,
        &[Value::Record(vec![Value::U64(7), Value::U64(97)]), Value::U64(50)],
        true,
    );
    assert_eq!(struct_out, Value::U64((50 * 7) % 97));

    // 6. Char array scan + comparisons inside scalar::Kernel.
    let char_src = "async fn entry(cs:[char;4], target:char)->u64{
        i:u64=0; count:u64=0;
        while i<4 {
            c:char = cs[i];
            if c >= target -> begin count = count + 1; end end
            i = i + 1;
        }
        return count;
    }";
    let char_out = run_slices(
        char_src,
        &[
            Value::Array(vec![Value::Char('a'), Value::Char('d'), Value::Char('b'), Value::Char('z')]),
            Value::Char('c'),
        ],
        true,
    );
    assert_eq!(char_out, Value::U64(2));

    // 7. Out-of-bounds Binary index cleanly side-exits and raises exact InvalidValue fault.
    let oob_src = "async fn entry(data:Binary)->u64{
        i:u64=0; acc:u64=0;
        while i<10 { acc = acc + data[i]; i = i + 1; }
        return acc;
    }";
    let mut f_oob = frame(oob_src, &[Value::Bytes(vec![1, 2, 3].into())], Options::default());
    let outcome = loop {
        match f_oob.poll(4096) {
            Poll::Yielded => (),
            done => break done,
        }
    };
    assert!(
        matches!(outcome, Poll::Failed(Error::Machine(Fault::InvalidValue(_)))),
        "expected InvalidValue on OOB binary index, got {outcome:?}"
    );
}

#[test]
fn readonly_container_loops_enter_scalar_kernel_and_skip_redundant_vec_scans() {
    use crate::resumable_jit::scalar_test_counters as counters;
    let run_to_done = |src: &str, args: &[Value], slice: u32| -> (Value, u64) {
        let mut f = frame(src, args, Options::default());
        f.set_strict_audit(true);
        let reply = if slice == 0 {
            let body = f.machine.as_mut().unwrap().take_jit_body().unwrap().1;
            loop {
                let mut host = FrameHost { frame: &mut f, error: None, send_host: None, poll_budget: 0 };
                match body.run(&mut host, &mut 1).unwrap() {
                    crate::resumable_jit::Stop::Complete(done) => {
                        break match f.complete_segment(done.reply,None).unwrap() {
                            Poll::Complete(Some(v)) => v,
                            other => panic!("unexpected generic outcome: {other:?}"),
                        };
                    }
                    crate::resumable_jit::Stop::Yielded | crate::resumable_jit::Stop::Switched => (),
                    crate::resumable_jit::Stop::Await => panic!("unexpected inline await"),
                }
            }
        } else {
            loop {
                match f.poll(slice) {
                    Poll::Yielded => (),
                    Poll::Complete(Some(v)) => break v,
                    other => panic!("unexpected poll outcome (slice={slice}): {other:?}"),
                }
            }
        };
        (reply, f.statistics().fuel_used)
    };

    // 1. Fixed-index Vec<u64> loop (512 iterations) must actually execute Op::Index inside scalar::Kernel.
    let vec_src = "async fn entry(a:Vec<u64>, n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + a[0]; i = i + 1; }
        return acc;
    }";
    let vec_512 = Value::Vector {
        elements: (1u64..=512).map(Value::U64).collect(),
        capacity: 512,
    };
    counters::reset();
    let (v_out, _) = run_to_done(vec_src, &[vec_512.clone(), Value::U64(512)], 4096);
    assert_eq!(v_out, Value::U64(512));
    let vec_hits = counters::index_executions();
    counters::reset();
    assert_eq!(run_to_done(vec_src, &[vec_512.clone(), Value::U64(512)], 1).0, v_out);
    assert!(counters::index_executions() >= 500);
    assert!(
        vec_hits >= 500,
        "Vec<u64> index loop did not execute Op::Index inside scalar::Kernel (hits={vec_hits})"
    );

    // 2. Fixed-array [u64; 4] loop (512 iterations) must actually execute Op::Index inside scalar::Kernel.
    let arr_src = "async fn entry(a:[u64;4], n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + a[i % 4]; i = i + 1; }
        return acc;
    }";
    let arr_arg = Value::Array(vec![Value::U64(1), Value::U64(2), Value::U64(3), Value::U64(4)]);
    counters::reset();
    let (a_out, _) = run_to_done(arr_src, &[arr_arg, Value::U64(512)], 4096);
    assert_eq!(a_out, Value::U64(128 * 10));
    let arr_hits = counters::index_executions();
    assert!(
        arr_hits >= 500,
        "[u64; 4] index loop did not execute Op::Index inside scalar::Kernel (hits={arr_hits})"
    );

    // 3. Nested loop with view-Phi side-exit must charge identical fuel across
    //    generic JIT, poll(1), and poll(4096).
    let nested_src = "async fn entry(a:Vec<u64>, n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n {
            i += 1;
            if i % 4 != 0 -> begin continue; end end
            j:u64=0;
            while j<3 { acc += a[0]; b:Vec<u64>=vec_new(); vec_push(b,acc); j+=1; }
        }
        return acc;
    }";
    let (r_gen, f_gen) = run_to_done(nested_src, &[vec_512.clone(), Value::U64(256)], 0);
    let (r_1, f_1) = run_to_done(nested_src, &[vec_512.clone(), Value::U64(256)], 1);
    let (r_4096, f_4096) = run_to_done(nested_src, &[vec_512.clone(), Value::U64(256)], 4096);
    assert_eq!((r_gen, r_1, r_4096), (Value::U64(192), Value::U64(192), Value::U64(192)));
    assert_eq!(f_1, f_gen, "poll(1) fuel drifted from generic JIT");
    assert_eq!(f_4096, f_gen, "poll(4096) fuel drifted from generic JIT");

    // 4. Same-loop Vec read + ordinary scalar helper call must scan the Vec at most ONCE (O(N), not O(N^2)).
    let same_loop_src = "fn bump(x:u64)->u64{i:u64=0;while i<2{i+=1;}return x+i-1;}
        async fn entry(a:Vec<u64>, n:u64)->u64{
            i:u64=0; acc:u64=0;
            while i<n {
                acc = acc + a[0];
                if i % 2 == 0 -> begin acc = bump(acc); b:Vec<u64>=vec_new(); vec_push(b,acc); end end
                i = i + 1;
            }
            return acc;
        }";
    let vec_256 = Value::Vector {
        elements: (1u64..=256).map(Value::U64).collect(),
        capacity: 256,
    };
    counters::reset();
    let (sl_out, _) = run_to_done(same_loop_src, &[vec_256.clone(), Value::U64(256)], 4096);
    assert_eq!(sl_out, Value::U64(256 + 128));
    let sl_checks = counters::seq_elem_checks();
    assert!(
        sl_checks <= 256,
        "same-loop helper repeatedly re-scanned unmodified Vec<u64>: elem_checks={sl_checks}"
    );
    let sl_hits = counters::index_executions();
    assert!(
        sl_hits >= 120,
        "same-loop Vec<u64> index did not run inside scalar::Kernel (hits={sl_hits})"
    );

    // 5. Untaken Index branch must report 0 Index executions and 0 element scans.
    let untaken_src = "async fn entry(a:Vec<u64>, n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n {
            if i > len(a) -> begin acc = acc + a[0]; end end
            acc = acc + 1;
            i = i + 1;
        }
        return acc;
    }";
    counters::reset();
    let (ut_out, _) = run_to_done(untaken_src, &[vec_256, Value::U64(256)], 4096);
    assert_eq!(ut_out, Value::U64(256));
    assert_eq!(
        counters::index_executions(),
        0,
        "untaken Index branch should record 0 Index executions"
    );
    assert_eq!(
        counters::seq_elem_checks(),
        0,
        "untaken Index branch should perform 0 Vec element scans"
    );
}

/// Compare the real scheduler, including switches into and out of helper frames.
fn compare_kernel(source: &str, args: &[Value], options: Options, slice: u32) -> Poll {
    let ast = celc_parser::parse(source).unwrap();
    let executable = Executable::prepare(Arc::new(
        celc_async_mir::owned::lower_program(&ast, "entry").unwrap(),
    ))
    .unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let new_frame =
        || Frame::with_executable(image.clone(), executable.clone(), args, options.clone()).unwrap();
    use crate::resumable_jit::scalar_test_counters as hits;
    hits::reset();
    let outcome = compare_frames(new_frame(), new_frame(), slice);
    if crate::jit_fuel::diag_enabled() && slice == 4096 {
        eprintln!("kernel ops in {source}: leaves={} rows={} native_updates={} managed_updates={} sum_or_capacity={}", hits::LEAVES.get(), hits::ROWS.get(), hits::UPDATES.get(), hits::MANAGED_UPDATES.get(), hits::READS.get());
    }
    outcome
}

fn compare_frames(fast: Frame, reference: Frame, slice: u32) -> Poll {
    compare_frames_metered(fast, reference, slice).0
}

fn compare_frames_metered(mut fast: Frame, mut reference: Frame, slice: u32) -> (Poll, u64) {
    fast.set_strict_audit(true);
    reference.set_strict_audit(true);
    reference.generic_jit_only = true;
    fast.trace_terminal = true;
    reference.trace_terminal = true;
    loop {
        let result = fast.poll(slice);
        assert_eq!(result, reference.poll(slice), "slice {slice}");
        let a = fast.statistics();
        let b = reference.statistics();
        if let (Some(a), Some(b)) = (&fast.options.shared, &reference.options.shared) {
            assert_eq!(a.failure(), b.failure());
        }
        assert_eq!(
            (a.fuel_used, a.steps, a.peak_memory_bytes, a.max_depth),
            (b.fuel_used, b.steps, b.peak_memory_bytes, b.max_depth),
            "slice {slice}"
        );
        let locations = |f: &Frame| {
            f.diagnostic_stack()
                .into_iter()
                .map(|l| (l.function, l.block, l.operation))
                .collect::<Vec<_>>()
        };
        assert_eq!(locations(&fast), locations(&reference));
        if result != Poll::Yielded {
            return (result, a.fuel_used);
        }
        let a = fast.machine.as_ref().unwrap();
        let b = reference.machine.as_ref().unwrap();
        assert!(a.parent_registers().eq(b.parent_registers()), "parent registers at slice {slice}");
        let budget = a.memory.as_ref().unwrap();
        let reference_budget = b.memory.as_ref().unwrap();
        assert_eq!((budget.live, &budget.costs), (reference_budget.live, &reference_budget.costs), "register costs at slice {slice}");
        assert_eq!(
            (a.cursor, &a.registers),
            (b.cursor, &b.registers),
            "slice {slice}"
        );
    }
}

#[test]
fn scalar_shared_budget_and_deadline_policy_checks_match_reference() {
    use crate::resumable_jit::scalar_test_counters as hits;

    let source = "async fn entry(n:u64)->u64{i:u64=0;x:u64=3;while i<n{x=x+i;i+=1;}return x;}";
    let program = celc_async_mir::owned::lower_program(&celc_parser::parse(source).unwrap(), "entry").unwrap();
    let executable = Executable::prepare(Arc::new(program)).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let new_frame = |deadline| Frame::with_executable(
        image.clone(), executable.clone(), &[Value::U64(64)],
        Options { shared: Some(Arc::new(SharedBudget::new(0))), deadline, ..Options::default() },
    ).unwrap();

    hits::reset();
    assert_eq!(compare_frames(new_frame(None), new_frame(None), 7),
        Poll::Complete(Some(Value::U64(2019))));
    assert_eq!(hits::POLICY_CALLS.get(), 0);

    hits::reset();
    let deadline = Some(Instant::now() + std::time::Duration::from_secs(30));
    assert_eq!(compare_frames(new_frame(deadline), new_frame(deadline), 7),
        Poll::Complete(Some(Value::U64(2019))));
    assert_eq!(hits::POLICY_CALLS.get(), 0);

    // A deadline expiring mid-loop is caught immediately at the next slice entry.
    let mut fast_d = new_frame(deadline);
    let mut ref_d = new_frame(deadline);
    assert_eq!(fast_d.poll(20), Poll::Yielded);
    assert_eq!(ref_d.poll(20), Poll::Yielded);
    let expired = Some(Instant::now());
    fast_d.options.deadline = expired;
    ref_d.options.deadline = expired;
    assert_eq!(
        compare_frames(fast_d, ref_d, 20),
        Poll::Failed(Error::DeadlineExceeded)
    );

    // A failed SharedBudget interrupts the funded loop at the next header.
    let shared = Arc::new(SharedBudget::new(0));
    let mut fast = Frame::with_executable(
        image.clone(), executable.clone(), &[Value::U64(64)],
        Options { shared: Some(shared.clone()), deadline, ..Options::default() },
    ).unwrap();
    let mut reference = Frame::with_executable(
        image.clone(), executable.clone(), &[Value::U64(64)],
        Options { shared: Some(shared.clone()), deadline, ..Options::default() },
    ).unwrap();
    assert_eq!(fast.poll(20), Poll::Yielded);
    assert_eq!(reference.poll(20), Poll::Yielded);
    shared.fail(Fault::Cancelled);
    assert_eq!(
        compare_frames(fast, reference, 20),
        Poll::Failed(Error::Machine(Fault::Cancelled))
    );
}

#[test]
fn scalar_send_loop_resumes_dynamic_payloads_and_preserves_the_effect_prefix() {
    use crate::resumable_jit::scalar_test_counters as hits;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Host {
        messages: RefCell<Vec<Vec<Value>>>,
        fail_at: Option<usize>,
    }
    impl DirectSendHost for Host {
        fn send_inline(&self, _: &str, domain: u64, slot: u64, payload: DirectArgs, _: &Options) -> Result<(), Fault> {
            assert_eq!((domain, slot), (9, 13));
            let mut messages = self.messages.borrow_mut();
            if Some(messages.len()) == self.fail_at {
                return Err(Fault::InvalidValue("mailbox full".into()));
            }
            messages.push(payload.as_slice().to_vec());
            Ok(())
        }
    }

    let source = r#"actor Receiver { on Push(v:u64,label:String) {} }
        actor Sender {
          state { total:u64 = 0; }
          on Blast(target:ActorRef<Receiver>,n:u64,label:String)->u64 {
            i:u64=0;
            while i<n {
              if i%2==0 -> begin state.total+=i; end end
              send(target,Receiver::Push(state.total,clone(label)));
              i+=1;
            }
            return state.total;
          }
        }"#;
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
    let catalog = crate::local_actor::Catalog::compile(&ast, image.clone()).unwrap();
    let executable = Executable::prepare(Arc::new(catalog.plans()["Sender"].handler_program(1).unwrap().clone())).unwrap();
    assert!(executable.local_loop.is_none());
    let label = Value::Text("hello".into());
    let args = [Value::U64(10), Value::Record(vec![Value::U64(9), Value::U64(13)]), Value::U64(6), label.clone()];
    let new_frame = || Frame::with_executable(image.clone(), executable.clone(), &args,
        Options { shared: Some(Arc::new(SharedBudget::new(0))), ..Options::default() }).unwrap();

    for (slice, fail_at) in [(1, None), (32, None), (32, Some(3))] {
        let mut fast = new_frame();
        let mut reference = new_frame();
        reference.generic_jit_only = true;
        let host = Host { fail_at, ..Host::default() };
        let reference_host = Host { fail_at, ..Host::default() };
        hits::reset();
        loop {
            let result = fast.poll_with_send(slice, Some(&host));
            assert_eq!(result, reference.poll_with_send(slice, Some(&reference_host)));
            assert_eq!(*host.messages.borrow(), *reference_host.messages.borrow());
            let a = fast.statistics();
            let b = reference.statistics();
            assert_eq!((a.fuel_used, a.steps, a.peak_memory_bytes), (b.fuel_used, b.steps, b.peak_memory_bytes));
            if result != Poll::Yielded { break; }
        }
        let expected: Vec<_> = [10, 10, 12, 12, 16, 16].into_iter().take(fail_at.unwrap_or(6))
            .map(|n| vec![Value::U64(n), label.clone()]).collect();
        assert_eq!(*host.messages.borrow(), expected);
        if slice > 1 {
            assert!(hits::SEND_BLOCKS.get() > 0, "slice {slice}");
        }
    }
}

#[test]
fn scalar_inline_sends_preserve_metering_payload_order_and_fault_cursor() {
    use crate::resumable_jit::scalar_test_counters as hits;
    use std::cell::RefCell;

    struct Host {
        messages: RefCell<Vec<Vec<Value>>>,
        panic_at: Option<usize>,
        shared: Arc<SharedBudget>,
    }
    impl DirectSendHost for Host {
        fn send_inline(&self, _: &str, domain: u64, slot: u64, payload: DirectArgs, options: &Options) -> Result<(), Fault> {
            assert_eq!((domain, slot), (9, 13));
            assert!(Arc::ptr_eq(options.shared.as_ref().unwrap(), &self.shared));
            let mut messages = self.messages.borrow_mut();
            assert_ne!(Some(messages.len()), self.panic_at, "injected host panic");
            messages.push(payload.into_vec());
            Ok(())
        }
    }

    let source = r#"actor Receiver { on Push(v:i64) {} on Marker() {} }
        actor Sender {
          on Blast(target:ActorRef<Receiver>,n:i64)->i64 {
            i:i64=0;
            while i<n {
              send(target,Receiver::Push(i-7));
              send(target,Receiver::Marker());
              i+=1;
            }
            return i;
          }
        }"#;
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
    let catalog = crate::local_actor::Catalog::compile(&ast, image.clone()).unwrap();
    let executable = Executable::prepare(Arc::new(catalog.plans()["Sender"].handler_program(1).unwrap().clone())).unwrap();
    assert!(executable.local_loop.is_none());
    let args = [Value::Record(vec![Value::U64(9), Value::U64(13)]), Value::I64(6)];
    let make = |panic_at| {
        let shared = Arc::new(SharedBudget::new(0));
        let mut frame = Frame::with_executable(image.clone(), executable.clone(), &args,
            Options { shared: Some(shared.clone()), ..Options::default() }).unwrap();
        frame.trace_terminal = true;
        (frame, Host { messages: RefCell::default(), panic_at, shared })
    };

    for (slice, panic_at) in [(1, None), (32, None), (32, Some(5))] {
        let (mut fast, host) = make(panic_at);
        let (mut reference, reference_host) = make(panic_at);
        reference.generic_jit_only = true;
        hits::reset();
        let terminal = loop {
            let result = fast.poll_with_send(slice, Some(&host));
            assert_eq!(result, reference.poll_with_send(slice, Some(&reference_host)));
            assert_eq!(*host.messages.borrow(), *reference_host.messages.borrow());
            assert_eq!(host.shared.failure(), reference_host.shared.failure());
            let a = fast.statistics();
            let b = reference.statistics();
            assert_eq!((a.fuel_used, a.steps, a.peak_memory_bytes), (b.fuel_used, b.steps, b.peak_memory_bytes));
            let stack = |f: &Frame| f.diagnostic_stack().into_iter().map(|l| (l.function, l.block, l.operation)).collect::<Vec<_>>();
            assert_eq!(stack(&fast), stack(&reference));
            if result != Poll::Yielded { break result; }
        };
        if let Some(sent) = panic_at {
            assert_eq!(host.messages.borrow().len(), sent);
            assert_eq!(terminal, Poll::Failed(Error::Machine(Fault::InvalidPlan("panic in resumable native primitive".into()))));
        } else {
            assert!(matches!(terminal, Poll::Complete(_)));
            let expected: Vec<_> = (0..6).flat_map(|i| [vec![Value::I64(i - 7)], Vec::new()]).collect();
            assert_eq!(*host.messages.borrow(), expected);
        }
        assert!(hits::INLINE_SENDS.get() > 0, "slice {slice}");
    }
}

#[test]
fn scalar_handoff_after_local_waits_preserves_tickets_and_effect_order() {
    use crate::resumable_jit::scalar_test_counters as hits;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Effect { Request(u64), Receive(u64) }
    enum Pending { Resume, Cancel, Expire }

    fn reference(i: u64) -> Value {
        Value::Record(vec![Value::U64(1), Value::U64(2), Value::U64(i + 1)])
    }
    fn reply(i: u64) -> Value {
        Value::Ok(Box::new(Value::Some(Box::new(Value::U64(10 + i)))))
    }
    struct Host {
        effects: RefCell<Vec<Effect>>,
        suspend: Option<Effect>,
    }
    impl Host {
        fn finish(&self, effect: Effect, value: Value) -> InlineOpOutcome {
            self.effects.borrow_mut().push(effect);
            if Some(effect) == self.suspend { InlineOpOutcome::Suspend }
            else { InlineOpOutcome::Done(Some(value)) }
        }
    }
    impl DirectSendHost for Host {
        fn send_inline(&self, _: &str, _: u64, _: u64, _: DirectArgs, _: &Options) -> Result<(), Fault> {
            unreachable!()
        }
        fn request_inline(&self, _: &str, address: &Value, args: &mut DirectArgs, _: &Options) -> Result<InlineOpOutcome, Fault> {
            assert_eq!(address, &Value::Record(vec![Value::U64(9), Value::U64(13)]));
            let [Value::U64(i)] = args.as_slice() else { panic!("invalid request payload") };
            Ok(self.finish(Effect::Request(*i), reference(*i)))
        }
        fn receive_inline(&self, _: &str, key: &Value, timeout: &Value, _: &Options) -> Result<InlineOpOutcome, Fault> {
            assert_eq!(timeout, &Value::U64(5000));
            let Value::Record(fields) = key else { panic!("invalid receive reference") };
            let [Value::U64(1), Value::U64(2), Value::U64(serial)] = fields.as_slice() else { panic!("invalid receive reference fields") };
            let i = serial - 1;
            Ok(self.finish(Effect::Receive(i), reply(i)))
        }
    }

    let source = r#"actor Receiver { on Read(v:u64)->u64 { return v; } }
        actor Relay {
          on Forward(target:ActorRef<Receiver>, bytes:Binary, count:u64)->Result<u64,String> {
            i:u64=0;
            total:u64=0;
            while i<count {
              pending=request(target,Receiver::Read(i));
              case receive(pending,Receiver::Read,5000)? of
                Some(value) -> begin total+=value+bytes[i]; end;
                None -> begin return Err("timeout"); end
              end
              i+=1;
            }
            return Ok(total);
          }
        }"#;
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
    let catalog = crate::local_actor::Catalog::compile(&ast, image.clone()).unwrap();
    let plan = catalog.plans()["Relay"].handler_program(1).unwrap().clone();
    let executable = Executable::prepare(Arc::new(plan)).unwrap();
    let args = [Value::Record(vec![Value::U64(9), Value::U64(13)]), Value::bytes(vec![2; 6]), Value::U64(6)];
    let make = |suspend| {
        let options = Options { cancel: Some(Arc::new(AtomicBool::new(false))), ..Options::default() };
        let frame = Frame::with_executable(image.clone(), executable.clone(), &args, options).unwrap();
        (frame, Host { effects: RefCell::default(), suspend })
    };

    for (slice, suspend, pending) in [
        (128, None, Pending::Resume),
        (128, Some(Effect::Request(2)), Pending::Resume),
        (1, Some(Effect::Receive(2)), Pending::Resume),
        (128, Some(Effect::Receive(2)), Pending::Cancel),
        (128, Some(Effect::Receive(2)), Pending::Expire),
    ] {
        let (mut fast, host) = make(suspend);
        let (mut baseline, baseline_host) = make(suspend);
        baseline.generic_jit_only = true;
        hits::reset();
        let mut suspended = 0;
        let terminal = loop {
            let actual = fast.poll_with_send(slice, Some(&host));
            let expected = baseline.poll_with_send(slice, Some(&baseline_host));
            assert_eq!(*host.effects.borrow(), *baseline_host.effects.borrow());
            let cursor = |frame: &Frame| frame.machine.as_ref().map(|machine| machine.cursor);
            assert_eq!(cursor(&fast), cursor(&baseline));
            let stats = |frame: &Frame| {
                let s = frame.statistics();
                (s.fuel_used, s.steps, s.peak_memory_bytes, s.max_depth)
            };
            assert_eq!(stats(&fast), stats(&baseline));
            match (actual, expected) {
                (Poll::Yielded, Poll::Yielded) => {}
                (Poll::Awaiting(ticket), Poll::Awaiting(baseline_ticket)) => {
                    suspended += 1;
                    let request = fast.take_request().unwrap();
                    let baseline_request = baseline.take_request().unwrap();
                    assert_eq!(request.ticket, ticket);
                    assert_eq!(baseline_request.ticket, baseline_ticket);
                    assert_eq!(request.callee, baseline_request.callee);
                    assert_eq!(request.arguments, baseline_request.arguments);
                    assert_eq!(request.result_shape, baseline_request.result_shape);
                    assert_eq!(fast.poll_with_send(slice, Some(&host)), Poll::Awaiting(ticket));
                    assert!(fast.take_request().is_none());
                    match pending {
                        Pending::Resume => {
                            let response = match suspend.unwrap() {
                                Effect::Request(i) => reference(i),
                                Effect::Receive(i) => reply(i),
                            };
                            assert_eq!(fast.resume(baseline_ticket, Some(response.clone())), Err(Error::StaleTicket));
                            fast.resume(ticket, Some(response.clone())).unwrap();
                            baseline.resume(baseline_ticket, Some(response)).unwrap();
                        }
                        Pending::Cancel => for frame in [&mut fast, &mut baseline] {
                            frame.options.cancel.as_ref().unwrap().store(true, Ordering::Release);
                        },
                        Pending::Expire => for frame in [&mut fast, &mut baseline] {
                            frame.options.deadline = Some(Instant::now());
                        },
                    }
                }
                (actual, expected) => { assert_eq!(actual, expected); break actual; }
            }
        };
        assert_eq!(suspended, usize::from(suspend.is_some()));
        let expected = match pending {
            Pending::Resume => Poll::Complete(Some(Value::Record(vec![Value::Ok(Box::new(Value::U64(87)))]))),
            Pending::Cancel => Poll::Failed(Error::Cancelled),
            Pending::Expire => Poll::Failed(Error::DeadlineExceeded),
        };
        assert_eq!(terminal, expected);
        let effect_count = if matches!(pending, Pending::Resume) { 12 } else { 6 };
        let expected: Vec<_> = (0..6).flat_map(|i| [Effect::Request(i), Effect::Receive(i)]).take(effect_count).collect();
        assert_eq!(*host.effects.borrow(), expected);
        if suspend.is_none() {
            assert!(hits::index_executions() > 0, "synchronous receive never handed back to scalar");
        }
    }
}

#[test]
fn scalar_leaf_slices_faults_and_frame_limits() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let source = "fn mix(x:u64,i:u64)->u64{return (x*33+i)%1000000007;}
        async fn entry(n:u64)->u64{i:u64=0;x:u64=7;while i<n{x=mix(x,i);i+=1;}return x;}";
    let expected = (0..64).fold(7, |a, i| (a * 33 + i) % 1000000007);
    for slice in [1, 2, 7, 4096] {
        hits::reset();
        assert_eq!(
            compare_kernel(source, &[Value::U64(64)], Options::default(), slice),
            Poll::Complete(Some(Value::U64(expected)))
        );
        if slice == 4096 {
            assert!(hits::LEAVES.get() >= 60, "{}", hits::LEAVES.get());
        }
    }
    let bad = "fn div(x:u64,i:u64)->u64{return x/(13-i);}
        async fn entry(n:u64)->u64{i:u64=0;x:u64=64;while i<n{x=div(x,i);i+=1;}return x;}";
    for slice in [1, 7, 4096] {
        assert_eq!(
            compare_kernel(bad, &[Value::U64(16)], Options::default(), slice),
            Poll::Failed(Error::Machine(Fault::Arithmetic))
        );
    }
    {
        let opts = Options {
            max_depth: 1,
            ..Default::default()
        };
        assert!(matches!(
            compare_kernel(source, &[Value::U64(64)], opts, 7),
            Poll::Failed(_)
        ));
    }
}

#[test]
fn scalar_records_result_enters_both_hot_blocks() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let kernels = include_str!("../../../tests/performance/four-language/kernels.cer");
    let (kernels, _) = kernels.split_once("fn binary_roundtrip").unwrap();
    let src = format!("{kernels}\nasync fn entry(n:u64)->u64{{return records_result(n,7);}}");
    for (n, slice) in [(64, 1), (64, 7), (64, 4096), (1024, 4096)] {
        let expected = (0..n).fold(0, |acc, i| {
            let x = (i * 73 + 7 * 29 + (i % 13) * 11) % 257;
            let y = i % 19;
            (acc * 33 + if (i + 7) % 5 != 0 { x + y } else { 1025 + y }) % 1000000007
        });
        assert_eq!(compare_kernel(&src, &[Value::U64(n)], Options::default(), slice),
                   Poll::Complete(Some(Value::U64(expected))));
        if slice == 4096 {
            // Each loop has exactly n calls, so this lower bound requires at
            // least n/4 inline hits in each even with intervening slice yields.
            assert!(hits::LEAVES.get() > n + n / 4, "leaf hits {}", hits::LEAVES.get());
            assert!(hits::ROWS.get() >= n - 2, "row hits {}", hits::ROWS.get());
            assert!(hits::RESULT_PRODUCERS.get() >= n - 4);
            assert!(hits::RESULT_CONSUMERS.get() >= n - 4);
            eprintln!("records_result n={n} records={} pushes={} normalize={} outcome={}", hits::RECORD_BUILDS.get(), hits::RECORD_PUSHES.get(), hits::RESULT_PRODUCERS.get(), hits::RESULT_CONSUMERS.get());
            assert!(hits::RECORD_BUILDS.get() >= n * 9 / 10);
            assert!(hits::RECORD_PUSHES.get() >= n * 8 / 10);
            assert_eq!(hits::MAX_VIEWS.get(), 5);
            assert_eq!(hits::VIEW_ALLOCS.get(), 0);
            assert_eq!(hits::REBASES.get(), 0);
        }
    }
    let faulting = src.replace("Ok(entry.x + entry.y)", "Ok(entry.x / (18 - entry.y))");
    for slice in [1, 7, 4096] {
        assert_eq!(compare_kernel(&faulting, &[Value::U64(64)], Options::default(), slice),
                   Poll::Failed(Error::Machine(Fault::Arithmetic)));
    }
}

#[test]
fn scalar_validate_case_reads_the_current_result_across_slices() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let kernels = include_str!("../../../tests/performance/four-language/kernels.cer");
    let prefix = kernels.split_once("fn integer_branch").unwrap().0;
    let samples = kernels.split_once("struct Sample").unwrap().1.split_once("struct ONode").unwrap().0;
    for (name, expected) in [("ok_path", 152961915), ("error_path", 912972941)] {
        let src = format!("{prefix}struct Sample{samples} async fn entry(n:u64)->u64{{return {name}(n,7);}}");
        let ast = celc_parser::parse(&src).unwrap();
        let exe = Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap())).unwrap();
        let image = Arc::new(CodeImage::new(1,[0;32],1,()));
        for (n, slice) in [(33,1), (33,2), (33,3), (33,4), (33,7), (33,31), (1024,4096)] {
            let build = || Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(n)], Options::default()).unwrap();
            hits::reset();
            let (result, fuel) = compare_frames_metered(build(), build(), slice);
            assert!(matches!(result, Poll::Complete(_)));
            if n == 1024 {
                assert_eq!(result, Poll::Complete(Some(Value::U64(expected))));
                assert_eq!(fuel, 4100);
                eprintln!("{name} n={n} records={} validate={} writebacks={}", hits::RECORD_BUILDS.get(), hits::RESULT_PRODUCERS.get(), hits::RESULT_WRITEBACKS.get());
                assert!(hits::RECORD_BUILDS.get() >= 1020 && hits::RESULT_PRODUCERS.get() >= 1020);
            }
        }
    }
}

#[test]
fn scalar_record_append_preserves_budget_at_commit_boundaries() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "struct Pair{a:u64,b:u64} async fn entry(n:u64)->u64{
        rows:Vec<Pair>=vec_with_capacity(n);i:u64=0;while i<n{
        row=Pair{a:i,b:i};vec_push(rows,row);i+=1;}return rows[n-1].b;}";
    let ast = celc_parser::parse(src).unwrap();
    let exe = Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap())).unwrap();
    let image = Arc::new(CodeImage::new(1,[0;32],1,()));
    let build = |memory| Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(32)],
        Options { shared: Some(Arc::new(SharedBudget::new(0))), max_memory_bytes: memory,
        deadline: Some(Instant::now()+std::time::Duration::from_secs(300)), ..Default::default() }).unwrap();
    let limit = Options::default().max_memory_bytes;
    let mut reference = build(limit);
    reference.generic_jit_only = true;
    while reference.poll(4096) == Poll::Yielded {}
    let peak = reference.statistics().peak_memory_bytes;
    // Observe an actual handoff after the record commit and before VecPush.
    let mut split = build(peak);
    let mut saw_pending_push = false;
    while split.poll(1) == Poll::Yielded {
        let m = split.machine.as_ref().unwrap();
        if !m.cursor.entered { continue; }
        if let Some(nested::Op::VecPush { source, value, .. }) = m.function.blocks[m.cursor.block].operations.get(m.cursor.next_op) {
            let Some(Value::Vector { elements, .. }) = &m.registers[source.0] else { panic!("missing source vector") };
            let i = Value::U64(elements.len() as u64);
            assert_eq!(m.registers[value.0], Some(Value::Record(vec![i.clone(),i])));
            saw_pending_push = true;
        }
    }
    assert!(saw_pending_push);
    for slice in [1, 2, 7, 31, 4096] {
        hits::reset();
        assert_eq!(compare_frames(build(peak), build(peak), slice), Poll::Complete(Some(Value::U64(31))));
        if slice == 4096 { assert!(hits::RECORD_PUSHES.get() >= 28); }
        assert_eq!(compare_frames(build(peak-1), build(peak-1), slice), Poll::Failed(Error::MemoryExceeded));
    }
}

#[test]
fn scalar_map_get_and_vec_insert_match_the_original_workloads() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let kernels = include_str!("../../../tests/performance/four-language/kernels.cer");
    let prefix = kernels.split_once("fn text_search").unwrap().0;
    for (name, expected, expected_fuel) in [
        ("map_updates", 80_861_937, 6_045_533),
        ("insertion_sort", 921_767_548, 792_965),
    ] {
        let source =
            format!("{prefix} async fn entry(n:u64,seed:u64)->u64{{return {name}(n,seed);}}");
        let ast = celc_parser::parse(&source).unwrap();
        let exe = Executable::prepare(Arc::new(
            celc_async_mir::owned::lower_program(&ast, "entry").unwrap(),
        ))
        .unwrap();
        let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
        for (n, slice) in [
            (0, 1),
            (1, 1),
            (32, 1),
            (32, 2),
            (32, 7),
            (32, 31),
            (1024, 4096),
        ] {
            let build = || {
                Frame::with_executable(
                    image.clone(),
                    exe.clone(),
                    &[Value::U64(n), Value::U64(7)],
                    Options::default(),
                )
                .unwrap()
            };
            hits::reset();
            let (out, fuel) = compare_frames_metered(build(), build(), slice);
            assert!(matches!(out, Poll::Complete(_)));
            if n == 1024 {
                assert_eq!(out, Poll::Complete(Some(Value::U64(expected))));
                assert_eq!(fuel, expected_fuel);
                eprintln!(
                    "{name} lookups={} present={} writes={} inserts={}",
                    hits::LOOKUPS.get(),
                    hits::OPTION_LEAVES.get(),
                    hits::OPTION_WRITES.get(),
                    hits::INSERTS.get()
                );
                if name == "map_updates" {
                    assert!(hits::LOOKUPS.get() >= 990 && hits::OPTION_LEAVES.get() > 700);
                    eprintln!("native map writes: inserts={} overwrites={} removes={}",
                        hits::MAP_INSERTS.get(), hits::MAP_OVERWRITES.get(), hits::MAP_REMOVES.get());
                    assert!(hits::MAP_INSERTS.get() > 850 && hits::MAP_OVERWRITES.get() > 300 && hits::MAP_REMOVES.get() > 450);
                } else {
                    assert!(hits::INSERTS.get() >= 990);
                    assert_eq!(hits::REBASES.get(), 0);
                }
            }
        }
    }
}

#[test]
fn scalar_map_get_exposes_the_option_on_yield_and_replays_faults() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "fn present(x:Option<u64>)->u64{return case x of Some(v)->v+1;None->0 end;}
        async fn entry(m:Map<u64,u64>,n:u64)->u64{i:u64=0;s:u64=0;while i<n{
        s+=present(map_get(m,i));i+=1;}return s;}";
    let ast = celc_parser::parse(src).unwrap();
    let exe = Executable::prepare(Arc::new(
        celc_async_mir::owned::lower_program(&ast, "entry").unwrap(),
    ))
    .unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let build = |bad: bool, limit: usize| {
        let mut map = celc_mir::ordered_map::OrderedMap::default();
        for i in (1..32).step_by(2) {
            map.put(
                Value::U64(i),
                Value::U64(if bad && i == 17 { u64::MAX } else { i }),
            );
        }
        Frame::with_executable(
            image.clone(),
            exe.clone(),
            &[Value::Map(map), Value::U64(32)],
            Options {
                max_memory_bytes: limit,
                shared: Some(Arc::new(SharedBudget::new(0))),
                deadline: Some(Instant::now() + std::time::Duration::from_secs(300)),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let mut oracle = build(false, 64 << 20);
    oracle.generic_jit_only = true;
    while oracle.poll(1) == Poll::Yielded {}
    let peak = oracle.statistics().peak_memory_bytes;
    let mut one = build(false, peak);
    let mut yielded = [false; 2];
    while one.poll(1) == Poll::Yielded {
        let m = one.machine.as_ref().unwrap();
        if !m.cursor.entered {
            continue;
        }
        if let Some(nested::Op::Call { name, args, .. }) = m.function.blocks[m.cursor.block]
            .operations
            .get(m.cursor.next_op)
        {
            if name == "present" {
                match m.read_ref(args[0]).unwrap() {
                    Value::None => yielded[0] = true,
                    Value::Some(_) => yielded[1] = true,
                    _ => unreachable!(),
                }
            }
        }
    }
    assert_eq!(yielded, [true, true]);
    for slice in [1, 2, 7, 31, 4096] {
        hits::reset();
        assert_eq!(
            compare_frames(build(false, peak), build(false, peak), slice),
            Poll::Complete(Some(Value::U64(272)))
        );
        if slice == 4096 {
            assert!(hits::LOOKUPS.get() >= 30 && hits::OPTION_LEAVES.get() >= 30);
        }
        assert_eq!(
            compare_frames(
                build(true, 64 << 20),
                build(true, 64 << 20),
                slice
            ),
            Poll::Failed(Error::Machine(Fault::Arithmetic))
        );
        assert_eq!(
            compare_frames(
                build(false, peak - 1),
                build(false, peak - 1),
                slice
            ),
            Poll::Failed(Error::MemoryExceeded)
        );
    }
}

#[test]
fn scalar_vec_insert_checks_indices_and_preserves_shifted_values() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src="async fn entry(n:u64,offset:i64)->u64{a:Vec<u64>=vec_with_capacity(n);i:u64=0;
        while i<n{pos:i64=0;if i>11 -> begin pos=offset;end end if i%2==0 -> begin vec_insert(a,len(a),i);end; _ -> begin vec_insert(a,pos,i);end end i+=1;}
        return a[0]*100+a[n-1];}";
    for slice in [1, 7, 4096] {
        let args = [Value::U64(32), Value::I64(0)];
        assert_eq!(
            compare_kernel(src, &args, Options::default(), slice),
            Poll::Complete(Some(Value::U64(3130)))
        );
        if slice == 4096 {
            assert!(hits::INSERTS.get() > 25);
        }
        for offset in [-1, 33] {
            assert!(matches!(
                compare_kernel(
                    src,
                    &[Value::U64(32), Value::I64(offset)],
                    Options::default(),
                    slice
                ),
                Poll::Failed(Error::Machine(Fault::InvalidValue(_)))
            ));
        }
    }
}

#[test]
fn scalar_map_get_replays_wrong_variant_at_the_caller_extract() {
    use crate::resumable_jit::scalar_test_counters as hits;
    // Replace the None arm's constant with a typed but invalid Some extraction.
    // The first miss follows warm Some(0) lookups in the same window.
    let src = "async fn entry(m:Map<u64,u64>,n:u64)->u64{i:u64=0;s:u64=0;while i<n{
        s+=case map_get(m,i) of Some(v)->v;None->71 end;i+=1;}return s;}";
    let build = || {
        let mut map = celc_mir::ordered_map::OrderedMap::default();
        for i in 0..16 {
            map.put(Value::U64(i), Value::U64(0));
        }
        let args = vec![Value::Map(map), Value::U64(32)];
        let mut frame = frame(src, &args, Options::default());
        let mut root = frame.plan.segments()[0].function.clone();
        let result = root
            .blocks
            .iter()
            .flat_map(|b| &b.operations)
            .find_map(|op| match op {
                nested::Op::MapGet { dest, .. } => Some(*dest),
                _ => None,
            })
            .unwrap();
        let op = root
            .blocks
            .iter_mut()
            .flat_map(|b| &mut b.operations)
            .find(|op| {
                matches!(
                    op,
                    nested::Op::Const {
                        value: Value::U64(71),
                        ..
                    }
                )
            })
            .unwrap();
        let nested::Op::Const { dest, .. } = *op else {
            unreachable!()
        };
        *op = nested::Op::Extract {
            dest,
            source: result,
            variant: crate::SumVariant::Some,
        };
        let root = Arc::new(root);
        let functions = HashMap::from([(root.name.clone(), root.clone())]);
        frame.machine = Some(
            Machine::with_output_functions_owned(
                frame.code.clone(),
                root,
                Arc::new(functions),
                args,
            )
            .unwrap()
            .into(),
        );
        frame
    };
    for slice in [1, 7, 4096] {
        hits::reset();
        assert_eq!(
            compare_frames(build(), build(), slice),
            Poll::Failed(Error::Machine(Fault::WrongVariant))
        );
        if slice == 4096 {
            assert!(hits::LOOKUPS.get() >= 15);
        }
    }
}

#[test]
fn scalar_original_records_scan_keeps_reductions_and_continuations() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let kernels = include_str!("../../../tests/performance/four-language/kernels.cer");
    let (helpers, _) = kernels.split_once("fn records_result").unwrap();
    let scan = "fn scan(rows:Vec<Record>)->u64{total:u64=0;for row in rows{total=mix(total,outcome(normalize(row)));}return total;}
                async fn entry(rows:Vec<Record>)->u64{return scan(rows);}";
    let ast = celc_parser::parse(&format!("{helpers}{scan}")).unwrap();
    let program = celc_async_mir::owned::lower_program(&ast, "entry").unwrap();
    let exe = Executable::prepare(Arc::new(program)).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let run = |n:u64, slice, shared:bool, fault_in:Option<&str>| {
        let elements = (0..n).map(|i| {
            let mut x = (i * 73 + 7 * 29 + (i % 13) * 11) % 257;
            let mut y = i % 19;
            let mut enabled = (i + 7) % 5 != 0;
            if i == 8 {
                match fault_in {
                    Some("normalize") => { x = u64::MAX; y = 1; enabled = true; }
                    Some("outcome") => { y = u64::MAX - 1; enabled = false; }
                    _ => (),
                }
            }
            Value::Record(vec![Value::U64(x), Value::U64(y), Value::Bool(enabled)])
        }).collect();
        let args = [Value::Vector { elements, capacity:n as usize }];
        let deadline = Instant::now() + std::time::Duration::from_secs(300);
        let build = || Frame::with_executable(image.clone(), exe.clone(), &args, Options {
            shared: shared.then(|| Arc::new(SharedBudget::new(0))),
            deadline: shared.then_some(deadline), ..Options::default()
        }).unwrap();
        hits::reset();
        compare_frames_metered(build(), build(), slice)
    };
    let (result, fuel) = run(1024, 4096, false, None);
    assert_eq!(result, Poll::Complete(Some(Value::U64(918485761))));
    assert_eq!(fuel, 15_369);
    eprintln!("scan n=1024 fuel={fuel} normalize={} outcome={} writebacks={}", hits::RESULT_PRODUCERS.get(), hits::RESULT_CONSUMERS.get(), hits::RESULT_WRITEBACKS.get());
    assert!(hits::RESULT_WRITEBACKS.get() < 10);
    assert!(hits::RESULT_PRODUCERS.get() >= 1020 && hits::RESULT_CONSUMERS.get() >= 1020);
    for slice in [1, 2, 3, 4, 5, 7, 4096] {
        assert!(matches!(run(32, slice, true, None).0, Poll::Complete(_)));
        if slice == 4096 { assert!(hits::RESULT_PRODUCERS.get() >= 30 && hits::RESULT_CONSUMERS.get() >= 30); }
        for name in ["normalize", "outcome"] {
            assert_eq!(run(32, slice, true, Some(name)).0, Poll::Failed(Error::Machine(Fault::Arithmetic)));
        }
    }
}

#[test]
fn aggregate_leaf_reads_unprojected_records_and_replays_wrong_variant() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "struct Row{x:u64,enabled:bool}
        fn normalize(row:Row)->Result<u64,u64>{if row.enabled -> begin return Ok(row.x);end end return Err(row.x);}
        fn outcome(r:Result<u64,u64>)->u64{return case r of Ok(x)->x;Err(y)->y+1 end;}
        async fn entry(row:Row,n:u64)->u64{i:u64=0;x:u64=0;while i<n{
          if i<4 -> begin x+=row.x;end end if i>=4 -> begin x+=outcome(normalize(row));end end i+=1;
        }return x;}";
    let args = [Value::Record(vec![Value::U64(3),Value::Bool(false)]),Value::U64(32)];
    assert_eq!(compare_kernel(src, &args, Options::default(), 4096), Poll::Complete(Some(Value::U64(124))));
    assert!(hits::RESULT_PRODUCERS.get() > 20 && hits::RESULT_CONSUMERS.get() > 20);
    // Switch variant only after several hot calls have committed in the same window.
    let src = "struct Row{i:u64} fn wrap(r:Row)->Result<u64,u64>{if r.i<8 -> begin return Ok(r.i);end end return Err(r.i);}
        fn outcome(r:Result<u64,u64>)->u64{return case r of Ok(x)->x;Err(y)->y end;}
        async fn entry(rows:Vec<Row>)->u64{x:u64=0;for row in rows{x+=outcome(wrap(row));}return x;}";
    let direct = src.replace("outcome(wrap(row))", "case wrap(row) of Ok(v)->v;Err(e)->e end");
    let force_ok = |f: &mut nested::Function| {
        for op in f.blocks.iter_mut().flat_map(|b| &mut b.operations) {
            if let nested::Op::Extract { variant, .. } = op { *variant = crate::SumVariant::Ok; }
        }
    };
    for (source, caller_case) in [(src, false), (direct.as_str(), true)] {
        let build = || {
            let args = vec![Value::Vector { elements: (0..20).map(|i| Value::Record(vec![Value::U64(i)])).collect(), capacity:20 }];
            let mut execution = frame(source, &args, Options::default());
            let mut root = execution.plan.segments()[0].function.clone();
            if caller_case { force_ok(&mut root); }
            let root = Arc::new(root);
            let mut bodies = HashMap::from([(root.name.clone(), root.clone())]);
            for helper in execution.plan.helpers() {
                let mut helper = helper.clone();
                if !caller_case && helper.name == "outcome" { force_ok(&mut helper); }
                bodies.insert(helper.name.clone(), Arc::new(helper));
            }
            execution.machine = Some(Machine::with_output_functions_owned(
                execution.code.clone(), root, Arc::new(bodies), args).unwrap().into());
            execution
        };
        for slice in [1, 7, 4096] {
            hits::reset();
            assert_eq!(compare_frames(build(), build(), slice), Poll::Failed(Error::Machine(Fault::WrongVariant)));
            if slice == 4096 {
                assert!(hits::RESULT_PRODUCERS.get() > 0);
                if !caller_case { assert!(hits::RESULT_CONSUMERS.get() > 0); }
            }
        }
    }
}

#[test]
fn result_phi_charges_the_selected_input_independently_of_frame_size() {
    for (ty, value, arm) in [
        ("u64", Value::U64(7), "v"),
        ("Binary", Value::Bytes(vec![7; 256].into()), "len(v)"),
    ] {
        let src = format!("async fn entry(pad:Binary,a:Result<{ty},{ty}>,b:Result<{ty},{ty}>,left:bool,n:u64)->u64{{
            i:u64=0; total:u64=0; while i<n {{
                selected:Result<{ty},{ty}>=clone(a); if left -> begin selected=clone(b); end end
                total+=case selected of Ok(v)->{arm};Err(v)->{arm} end;i+=1;
            }} return total+len(pad);}}");
        let ast = celc_parser::parse(&src).unwrap();
        let program = celc_async_mir::owned::lower_program(&ast, "entry").unwrap();
        let exe = Executable::prepare(Arc::new(program)).unwrap();
        let image = Arc::new(CodeImage::new(1, [0;32], 1, ()));
        let run = |pad, n, left| {
            let args = [Value::Bytes(vec![0;pad].into()), Value::Ok(Box::new(value.clone())),
                Value::Err(Box::new(value.clone())), Value::Bool(left), Value::U64(n)];
            let build = || Frame::with_executable(image.clone(), exe.clone(), &args, Options::default()).unwrap();
            let fast = build();
            let body = &fast.plan.segments()[0].function;
            assert!(body.blocks.iter().flat_map(|b| &b.operations).any(|op| matches!(op,
                nested::Op::Phi { dest, sources } if matches!(body.kinds[dest.0], ValueShape::Result(..)) && sources.iter().any(|(_, r)| r != dest))));
            let (result, fuel) = compare_frames_metered(fast, build(), 7);
            assert!(matches!(result, Poll::Complete(_)));
            fuel
        };
        for left in [true, false] {
            assert_eq!(run(0, 8, left)-run(0, 7, left), run(65536, 8, left)-run(65536, 7, left));
        }
    }
}

#[test]
fn scalar_index_and_invariant_vector_phi_keep_fixed_iteration_fuel() {
    let src = "async fn entry(xs:Vec<u64>,n:u64)->u64{i:u64=0;x:u64=0;
        while i<n{x+=xs[0];i+=1;}return x;}";
    let run = |len, n| {
        let mut f = frame(src, &[Value::Vector { elements: vec![Value::U64(1); len].into(), capacity: len },
                                Value::U64(n)], Options::default());
        loop {
            match f.poll(4096) {
                Poll::Yielded => (),
                result => { assert_eq!(result, Poll::Complete(Some(Value::U64(n)))); break; }
            }
        }
        f.statistics().fuel_used
    };
    for len in [1, 1024] {
        assert_eq!(run(len, 33) - run(len, 32), 1);
    }
}

#[test]
fn vector_push_cost_matches_owned_storage_after_moves_and_copies() {
    let src = "struct Row { bytes:Binary }
        fn append(rows:Vec<Row>, row:Row)->Vec<Row>{vec_push(rows,row); return rows;}";
    let functions = nested::lower(&celc_parser::parse(src).unwrap()).unwrap();
    let f = functions.into_iter().find(|f| f.name == "append").unwrap();
    let (dest, source, item) = f.blocks.iter().flat_map(|b| &b.operations).find_map(|op| match *op {
        nested::Op::VecPush { dest, source, value } => Some((dest, source, value)), _ => None,
    }).unwrap();
    let row = || {
        let mut bytes = Vec::with_capacity(128);
        bytes.push(9);
        Value::Record(vec![Value::Bytes(bytes.into())])
    };
    let f = Arc::new(f);
    let signatures = [(f.name.clone(), f.signature.clone())].into_iter().collect();
    for moved in [false, true] {
        for (backing, logical) in [(1, 1), (1, 12), (12, 1)] {
            let mut elements = Vec::with_capacity(backing);
            elements.push(row());
            let rows = Value::Vector { elements: elements.into(), capacity: logical };
            let mut machine = Machine::frame_owned(Arc::new(CodeImage::new(1,[0;32],1,())), f.clone(),
                &signatures, vec![rows, row()], false, false).unwrap();
            machine.push_vector(dest, source, item, moved).unwrap();
            let budget = machine.memory.as_ref().unwrap();
            let costs: Vec<_> = machine.registers.iter().map(|v|
                v.as_ref().map(crate::eval::logical_value_bytes).transpose().unwrap().unwrap_or(0)
            ).collect();
            assert_eq!(budget.costs, costs);
            assert_eq!(budget.live, costs.iter().sum::<usize>());
            assert_eq!(machine.registers[source.0].is_none(), moved);
        }
    }
}

#[test]
fn scalar_controlled_leaves_replay_shared_exhaustion_and_arithmetic_faults() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "fn leaf(a:u64,b:u64,c:u64,d:u64,e:u64,f:u64,g:u64,h:u64,j:u64)->u64{
        return a + 64 / j;
    } async fn entry(n:u64,stop:u64)->u64{i:u64=0;x:u64=0;
        while i<n{x=leaf(x,i,i,i,i,i,i,i,stop-i);i+=1;} return x;}";
    let ast = celc_parser::parse(src).unwrap();
    let exe = Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap())).unwrap();
    let image = Arc::new(CodeImage::new(1, [0;32], 1, ()));
    let deadline = Instant::now() + std::time::Duration::from_secs(300);
    let run = |stop, shared: bool, deadline, slice| {
        let build = || Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(40), Value::U64(stop)],
            Options { deadline, shared: shared.then(|| Arc::new(SharedBudget::new(0))),
                ..Default::default() }).unwrap();
        hits::reset();
        compare_frames(build(), build(), slice)
    };
    for slice in [1, 7, 4096] {
        for (shared, deadline) in [(false, Some(deadline)), (true, None), (true, Some(deadline))] {
            assert!(matches!(run(40, shared, deadline, slice), Poll::Complete(_)));
            if slice == 4096 { assert!(hits::LEAVES.get() >= 38); }
            assert_eq!(run(23, shared, deadline, slice), Poll::Failed(Error::Machine(Fault::Arithmetic)));
        }
    }
    let build = || Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(40), Value::U64(40)],
        Options { deadline: Some(deadline), ..Default::default() }).unwrap();
    let mut fast = build();
    let mut reference = build();
    fast.set_strict_audit(true);
    reference.set_strict_audit(true);
    reference.generic_jit_only = true;
    hits::reset();
    assert_eq!(fast.poll(75), Poll::Yielded);
    assert_eq!(reference.poll(75), Poll::Yielded);
    assert!(hits::LEAVES.get() > 0);
    let expired = Some(Instant::now());
    fast.options.deadline = expired;
    reference.options.deadline = expired;
    assert_eq!(compare_frames(fast, reference, 75), Poll::Failed(Error::DeadlineExceeded));
}

#[test]
fn scalar_record_projection_and_sum_views() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "struct Row { x:u64, y:u64 }
        async fn entry(rows:Vec<Row>,n:u64)->u64{i:u64=0;acc:u64=0;while i<n{
        row=rows[i%3];acc+=row.x+row.y;i+=1;}return acc;}";
    let rows = Value::Vector {
        elements: (1..=3)
            .map(|i| Value::Record(vec![Value::U64(i), Value::U64(i * 2)]))
            .collect(),
        capacity: 3,
    };
    for slice in [1, 7, 4096] {
        hits::reset();
        assert_eq!(
            compare_kernel(src, &[rows.clone(), Value::U64(60)], Options::default(), slice),
            Poll::Complete(Some(Value::U64(360)))
        );
        assert!(hits::ROWS.get() >= 55, "row projections {}", hits::ROWS.get());
    }
    let sums = "async fn entry(x:Option<u64>,n:u64)->u64{i:u64=0;acc:u64=0;while i<n{acc+=case x of Some(v)->v;None->1 end;i+=1;}return acc;}";
    for (v, result) in [(Value::Some(Box::new(Value::U64(7))), 420), (Value::None, 60)] {
        hits::reset();
        assert_eq!(
            compare_kernel(sums, &[v, Value::U64(60)], Options::default(), 7),
            Poll::Complete(Some(Value::U64(result)))
        );
        assert!(hits::READS.get() > 50);
    }
}

#[test]
fn scalar_owned_collection_updates_and_capacity() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let bodies = [
        (
            "a:Vec<u64>=vec_with_capacity(n);while i<n{vec_push(a,i);i+=1;}return vec_capacity(a)+a[n-1];",
            119,
        ),
        (
            "b:Binary=<<>>;while i<n{binary_push(b,i);i+=1;}return b[n-1];",
            59,
        ),
        (
            "a:Vec<u64>=vec_from([i,i]);while i<n{a[i%2]=i;i+=1;}return a[0]+a[1];",
            117,
        ),
    ];
    for (body, expected) in bodies {
        let src = format!("async fn entry(n:u64)->u64{{i:u64=0;{body}}}");
        hits::reset();
        for slice in [1, 7, 4096] {
            assert_eq!(
                compare_kernel(&src, &[Value::U64(60)], Options::default(), slice),
                Poll::Complete(Some(Value::U64(expected)))
            );
        }
        assert!(hits::UPDATES.get() > 10, "no in-place updates in {body}");
    }
}

#[test]
fn owned_scalar_index_updates_charge_linear_work() {
    let ast = celc_parser::parse(
        "async fn entry(a:Vec<u64>)->u64{i:u64=0;size=len(a);while i<size{a[i]=i+2;i+=1;}return a[size-1];}",
    ).unwrap();
    let plan = celc_async_mir::owned::lower_managed_program(&ast, "entry").unwrap();
    let executable = Executable::prepare(Arc::new(plan)).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let [small, large] = [256usize, 1024].map(|size| {
        let args = [Value::Vector { elements: vec![Value::U64(0); size].into(), capacity: size }];
        let build = |options| Frame::with_executable(
            image.clone(), executable.clone(), &args,
            options,
        ).unwrap();
        let options = Options::default();
        let (outcome, fuel) = compare_frames_metered(build(options.clone()), build(options.clone()), 256);
        assert_eq!(outcome, Poll::Complete(Some(Value::U64(size as u64 + 1))));
        let shared = || Arc::new(SharedBudget::new(0));
        let (left, right) = (shared(), shared());
        let deadline = Some(Instant::now() + std::time::Duration::from_secs(30));
        let controlled = |ledger: &Arc<SharedBudget>| build(Options {
            deadline, shared: Some(ledger.clone()), ..options.clone()
        });
        assert_eq!(compare_frames(controlled(&left), controlled(&right), 256), outcome);
        fuel
    });
    assert!(large <= 4 * small, "{small} fuel for 256 updates, {large} for 1024");
}

#[test]
fn sibling_helper_invocations_validate_their_own_parameters() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let source = "fn calc(a:Vec<u64>,n:u64)->u64{i:u64=0;acc:u64=0;while i<n{acc+=a[0];i+=1;}return acc;}
        async fn entry(a:Vec<u64>,b:Vec<u64>,n:u64)->u64{x=calc(a,n);return x+calc(b,n);}";
    let args = vec![
        Value::Vector {
            elements: vec![Value::U64(1); 64].into(),
            capacity: 64,
        },
        Value::Vector {
            elements: vec![Value::U64(3); 128].into(),
            capacity: 128,
        },
        Value::U64(20),
    ];
    let mut execution = frame(source, &args, Options::default());
    let root = Arc::new(execution.plan.segments()[0].function.clone());
    let mut helper = execution
        .plan
        .helpers()
        .iter()
        .find(|h| h.name == "calc")
        .unwrap()
        .clone();
    // Use the immutable parameter directly. The frontend normally emits an
    // identity Phi for it, whose initial write would invalidate the old proof.
    let vector = helper.parameters[0];
    let limit = helper.parameters[1];
    for block in &mut helper.blocks {
        for op in &mut block.operations {
            match op {
                nested::Op::Phi { dest, sources }
                    if helper.kinds[dest.0] == helper.signature.parameters[0] =>
                {
                    helper.kinds[dest.0] = ValueShape::U64;
                    for (_, source) in sources {
                        *source = limit;
                    }
                }
                nested::Op::Index { source, .. } => *source = vector,
                _ => {}
            }
        }
    }
    let functions = std::collections::HashMap::from([
        (root.name.clone(), root.clone()),
        (helper.name.clone(), Arc::new(helper)),
    ]);
    execution.machine = Some(
        Machine::with_output_functions_owned(execution.code.clone(), root, Arc::new(functions), args)
            .unwrap()
            .into(),
    );
    execution.set_strict_audit(true);
    hits::reset();
    let result = loop {
        let p = execution.poll(4096);
        if p != Poll::Yielded {
            break p;
        }
    };
    assert_eq!(result, Poll::Complete(Some(Value::U64(80))));
    assert_eq!(hits::seq_elem_checks(), 64 + 128);
    assert!(hits::index_executions() >= 36);
}

#[test]
fn native_helper_jit_executes_pure_helpers_without_frame_switch() {
    let source = r#"
        fn sum_vec(n: u64) -> u64 {
            v: Vec<u64> = vec_new();
            i: u64 = 1;
            while i <= n { vec_push(v, i); i += 1; }
            acc: u64 = 0;
            for x in v { acc += x; }
            return acc;
        }
        async fn entry(n: u64) -> u64 {
            return sum_vec(n);
        }
    "#;
    let ast = celc_parser::parse(source).unwrap();
    let program = Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap());
    let control = Executable::prepare_with_actor_native_jit(program.clone(), false).unwrap();
    let exe = Executable::prepare_with_actor_native_jit(program, true).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let mut baseline = Frame::with_executable(image.clone(), control, &[Value::U64(64)], Options::default()).unwrap();
    assert_eq!(baseline.poll(16384), Poll::Complete(Some(Value::U64(2080))));
    assert_eq!(baseline.statistics().jit_frames, "resumable");
    // Only the experimental executable attempts the native-stack path.
    let mut fast = Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(64)], Options::default()).unwrap();
    assert_eq!(fast.poll(16384), Poll::Complete(Some(Value::U64(2080))));
    assert_eq!(fast.statistics().jit_frames, "native-stack");
    // Tiny cooperative slice falls back cleanly to resumable_jit and still completes accurately.
    let mut tiny = Frame::with_executable(image, exe, &[Value::U64(64)], Options::default()).unwrap();
    let out = loop {
        match tiny.poll(5) {
            Poll::Yielded => (),
            other => break other,
        }
    };
    assert_eq!(out, Poll::Complete(Some(Value::U64(2080))));
}

#[test]
fn acyclic_print_async_segment_runs_on_native_stack_with_low_quantum_and_output_limit() {
    let source = r#"
        fn emit(x: u64) -> u64 {
            print("val=");
            print_u64(x);
            return x + 1;
        }
        async fn entry(n: u64) -> u64 {
            return emit(n);
        }
    "#;
    let ast = celc_parser::parse(source).unwrap();
    let program = Arc::new(celc_async_mir::owned::lower_program(&ast, "entry").unwrap());
    let exe = Executable::prepare_with_actor_native_jit(program, true).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));

    // Acyclic segment with print runs on native-stack even at budget = 128 (< 1024).
    let mut fast = Frame::with_executable(image.clone(), exe.clone(), &[Value::U64(41)], Options::default()).unwrap();
    assert_eq!(fast.poll(128), Poll::Complete(Some(Value::U64(42))));
    assert_eq!(fast.statistics().jit_frames, "native-stack");
    assert_eq!(fast.output(), b"val=41");

    // Enforces max_output_bytes and preserves already-emitted prefix without replay.
    let tight = Options { max_output_bytes: 5, ..Options::default() };
    let mut capped = Frame::with_executable(image, exe, &[Value::U64(41)], tight).unwrap();
    assert_eq!(capped.poll(128), Poll::Failed(Error::OutputExceeded));
    assert_eq!(capped.output(), b"val=");
}

#[test]
fn collection_aliases_and_failed_updates_match_the_generic_checkpoint() {
    let src = "async fn entry(n:u64)->u64{i:u64=0;a:Vec<u64>=vec_from([n,n]);total:u64=0;
        while i<n{old=clone(a);a[i%2]=i;total+=old[i%2];i+=1;}return total;}";
    assert!(matches!(
        compare_kernel(src, &[Value::U64(32)], Options::default(), 7),
        Poll::Complete(_)
    ));
    let bad =
        "async fn entry(n:u64)->u64{i:u64=0;b:Binary=<<>>;while i<n{binary_push(b,i);i+=1;}return len(b);}";
    assert!(matches!(
        compare_kernel(bad, &[Value::U64(260)], Options::default(), 7),
        Poll::Failed(Error::Machine(Fault::InvalidValue(_)))
    ));
    let bad = "async fn entry(n:u64)->u64{i:u64=0;a:Vec<u64>=vec_from([n,n]);while i<n{a[i]=i;i+=1;}return len(a);}";
    assert!(matches!(
        compare_kernel(bad, &[Value::U64(4)], Options::default(), 1),
        Poll::Failed(Error::Machine(Fault::InvalidValue(_)))
    ));
}

#[test]
fn scalar_capacity_reads_logical_reservation_and_leaf_respects_memory_pressure() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "async fn entry(a:Vec<u64>,n:u64)->u64{i:u64=0;total:u64=0;while i<n{total+=vec_capacity(a);i+=1;}return total;}";
    hits::reset();
    assert_eq!(
        compare_kernel(
            src,
            &[
                Value::Vector {
                    elements: Default::default(),
                    capacity: 17
                },
                Value::U64(30)
            ],
            Options::default(),
            7
        ),
        Poll::Complete(Some(Value::U64(510)))
    );
    assert!(hits::READS.get() >= 25);
    let src = "fn compute(x:u64)->u64{return (x+1)*3%47;}
        async fn entry(n:u64)->u64{i:u64=0;x:u64=1;while i<n{x=compute(x);i+=1;}return x;}";
    let args = [Value::U64(32)];
    let mut oracle = frame(src, &args, Options::default());
    oracle.generic_jit_only = true;
    while oracle.poll(7) == Poll::Yielded {}
    let peak = oracle.statistics().peak_memory_bytes;
    assert_eq!(
        compare_kernel(
            src,
            &args,
            Options {
                max_memory_bytes: peak - 1,
                ..Default::default()
            },
            7
        ),
        Poll::Failed(Error::MemoryExceeded)
    );
    assert!(matches!(
        compare_kernel(
            src,
            &args,
            Options {
                max_memory_bytes: peak,
                ..Default::default()
            },
            7
        ),
        Poll::Complete(_)
    ));
}

#[test]
fn scalar_extract_preserves_wrong_variant_at_the_original_operation() {
    let src = "async fn entry(x:Result<u64,u64>,n:u64)->u64{i:u64=0;total:u64=0;
        while i<n{total+=case x of Ok(v)->v;Err(e)->e end;i+=1;}return total;}";
    let args = [Value::Ok(Box::new(Value::U64(3))), Value::U64(25)];
    let build = || {
        let mut execution = frame(src, &args, Options::default());
        let mut root = execution.plan.segments()[0].function.clone();
        let mut changed = false;
        // Both variants have the same payload type. An unguarded extraction is
        // valid MIR and must report WrongVariant without writing its destination.
        for op in root.blocks.iter_mut().flat_map(|b| &mut b.operations) {
            if let nested::Op::Extract { variant, .. } = op {
                if *variant == crate::SumVariant::Ok {
                    *variant = crate::SumVariant::Err;
                    changed = true;
                }
            }
        }
        assert!(changed);
        let root = Arc::new(root);
        let functions = Arc::new(HashMap::from([(root.name.clone(), root.clone())]));
        execution.machine = Some(
            Machine::with_output_functions_owned(execution.code.clone(), root, functions, args.to_vec())
                .unwrap()
                .into(),
        );
        execution
    };
    assert_eq!(
        compare_frames(build(), build(), 7),
        Poll::Failed(Error::Machine(Fault::WrongVariant))
    );
}

#[test]
fn scalar_leaf_prices_large_argument_lists_at_the_call_site() {
    let src = "fn f(a:u64,b:u64,c:u64,d:u64,e:u64,f:u64,g:u64,h:u64,j:u64)->u64{return a+j;}
        async fn entry(n:u64)->u64{i:u64=0;x:u64=0;while i<n{x=f(x,i,i,i,i,i,i,i,i);i+=1;}return x;}";
    for slice in [1, 8, 64] {
        assert_eq!(
            compare_kernel(src, &[Value::U64(20)], Options::default(), slice),
            Poll::Complete(Some(Value::U64(190)))
        );
    }
}

#[test]
fn scalar_checkpoint_prices_aggregate_elements_before_updating_the_vector() {
    let src = "struct Row { a:u64, b:u64 } async fn entry(r:Row,n:u64)->u64{
        i:u64=0;rows:Vec<Row>=vec_with_capacity(n);
        while i<n{vec_push(rows,r);i+=1;}rows[0]=r;return rows[n-1].a+len(rows);}";
    let args = [Value::Record(vec![Value::U64(9), Value::U64(4)]), Value::U64(40)];
    for slice in [1, 7, 4096] {
        assert_eq!(
            compare_kernel(src, &args, Options::default(), slice),
            Poll::Complete(Some(Value::U64(49)))
        );
    }
    assert!(crate::resumable_jit::scalar_test_counters::RECORD_PUSHES.get() >= 30);
}

#[test]
fn scalar_named_enum_and_result_select_only_the_active_payload() {
    let cases = [
        ("enum Pair{L(u64),R(u64)} async fn entry(x:Pair,n:u64)->u64{i:u64=0;s:u64=0;while i<n{s+=case x of Pair::L(a)->a;Pair::R(b)->b+1 end;i+=1;}return s;}",
         Value::Variant{tag:1,payload:Some(Box::new(Value::U64(3)))}),
        ("async fn entry(x:Result<u64,u64>,n:u64)->u64{i:u64=0;s:u64=0;while i<n{s+=case x of Ok(a)->a;Err(b)->b+1 end;i+=1;}return s;}",
         Value::Err(Box::new(Value::U64(3)))),
    ];
    for (guest, input) in cases {
        assert_eq!(compare_kernel(guest,&[input,Value::U64(16)],Options::default(),1),Poll::Complete(Some(Value::U64(64))));
        assert!(crate::resumable_jit::scalar_test_counters::READS.get() >= 15);
    }
}
#[test]
fn word_map_updates_preserve_removed_values_and_control_boundaries() {
    let src = "async fn entry(n:u64)->u64{
        m:Map<u64,u64>=#{}; i:u64=0;
        while i<n {map_put(m,i,i+1); i+=1;}
        saved=clone(m); i=0; total:u64=0;
        while i<n {
            map_put(m,i,i+10);
            x=case map_remove(m,i) of Some(v)->v; None->0 end;
            y=case map_remove(m,i) of Some(v)->v; None->1 end;
            total+=x+y; i+=1;
        }
        return total+len(m)+len(saved);
    }";
    let ast=celc_parser::parse(src).unwrap();
    let exe=Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast,"entry").unwrap())).unwrap();
    let image=Arc::new(CodeImage::new(1,[0;32],1,()));
    let deadline=Instant::now()+std::time::Duration::from_secs(300);
    for slice in [1,7,4096] {
        for memory in [64<<20,10_000] {
            let build=|| Frame::with_executable(image.clone(),exe.clone(),&[Value::U64(64)],
                Options{shared:Some(Arc::new(SharedBudget::new(0))),deadline:Some(deadline),
                    max_memory_bytes:memory,..Options::default()}).unwrap();
            let out=compare_frames(build(),build(),slice);
            if memory==10_000 { assert_eq!(out,Poll::Failed(Error::MemoryExceeded)); }
            else { assert_eq!(out,Poll::Complete(Some(Value::U64(2784)))); }
        }
    }
}

#[test]
fn phi_proofs_and_recycled_calls_on_original_workloads() {
    use crate::call_stack::{FRESH_FRAMES, REUSED_FRAMES};
    use crate::resumable_jit::scalar_test_counters as hits;
    let kernels = include_str!("../../../tests/performance/four-language/kernels.cer");
    let prefix = kernels.split_once("struct Node").unwrap().0;
    for (name, result, expected_fuel) in [
        ("binary_search", 792_582_709, 538_890),
        ("recursion", 166_908, 13_626),
    ] {
        let source = format!("{prefix} async fn entry(n:u64,seed:u64)->u64{{return {name}(n,seed);}}");
        let ast = celc_parser::parse(&source).unwrap();
        let exe = Executable::prepare(Arc::new(
            celc_async_mir::owned::lower_program(&ast, "entry").unwrap(),
        )).unwrap();
        let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
        let build = |n, options| Frame::with_executable(
            image.clone(), exe.clone(), &[Value::U64(n), Value::U64(7)], options,
        ).unwrap();
        let mut f = build(1024, Options::default());
        f.set_strict_audit(true);
        hits::reset();
        FRESH_FRAMES.set(0);
        REUSED_FRAMES.set(0);
        loop {
            match f.poll(4096) {
                Poll::Yielded => continue,
                outcome => { assert_eq!(outcome, Poll::Complete(Some(Value::U64(result)))); break; }
            }
        }
        assert_eq!(f.statistics().fuel_used, expected_fuel);
        if name == "binary_search" {
            assert_eq!((hits::SEQ_SCANS.get(), hits::seq_elem_checks()), (1, 1024));
        } else {
            assert!(FRESH_FRAMES.get() <= 128);
            assert!(REUSED_FRAMES.get() > 13_000);
        }
        eprintln!("{name}: scans={} elements={} fresh={} reused={}",
            hits::SEQ_SCANS.get(), hits::seq_elem_checks(), FRESH_FRAMES.get(), REUSED_FRAMES.get());
        for (slice, depth) in [(1, 128), (3, 5), (4096, 128)] {
            let options = Options { max_depth: depth, ..Default::default() };
            compare_frames(build(16, options.clone()), build(16, options), slice);
        }
    }
}
#[test]
fn map_lengths_and_remove_case_share_native_writes() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let src = "async fn entry(n:u64)->u64{
        m:Map<u64,u64>=#{}; i:u64=0; t:u64=0;
        while i<n {t+=len(m);map_put(m,i,i+1);t+=len(m);i+=1;}
        i=0;while i<n {
            t+=case map_remove(m,i) of Some(v)->v;None->0 end;
            t+=case map_remove(m,i) of Some(v)->v;None->1 end;
            i+=1;
        }return t+len(m);}";
    for slice in [1, 2, 7, 4096] {
        let args = [Value::U64(64)];
        let out = compare_kernel(src, &args, Options::default(), slice);
        assert_eq!(out, Poll::Complete(Some(Value::U64(6240))));
        if slice == 4096 {
            assert!(hits::MAP_INSERTS.get() >= 50);
            assert!(hits::MAP_LENGTHS.get() >= 100);
            assert!(hits::REMOVE_OPTIONS.get() >= 100);
        }
        let options = Options { max_memory_bytes: 10_000, ..Options::default() };
        assert_eq!(compare_kernel(src, &args, options, slice), Poll::Failed(Error::MemoryExceeded));
        let fault = src.replace("Some(v)->v;None->0", "Some(v)->v/(16-v);None->0");
        assert_eq!(compare_kernel(&fault, &args, Options::default(), slice),
                   Poll::Failed(Error::Machine(Fault::Arithmetic)));
    }
}

#[test]
fn vec_write_destination_indexes_keep_the_read_only_path() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let prefix = "async fn entry(n:u64)->u64{v:Vec<u64>=vec_with_capacity(n);i:u64=0;t:u64=0;";
    for (body, result, scans) in [
        ("while i<n{vec_insert(v,i,i);t+=v[i];i+=1;}", 2016, 0),
        ("while i<n{vec_insert(v,i,i);if i%2==0 -> begin t+=v[i];end end i+=1;}", 992, 0),
        ("while i<n{vec_insert(v,i,i);i+=1;}i=0;while i<8*n{t+=v[i%n];i+=1;}", 16128, 1),
    ] {
        let source = format!("{prefix}{body}return t;}}");
        for slice in [1, 7, 4096] {
            assert_eq!(compare_kernel(&source, &[Value::U64(64)], Options::default(), slice),
                       Poll::Complete(Some(Value::U64(result))));
            if slice == 4096 {
                assert!(hits::INSERTS.get() >= 50);
                assert_eq!(hits::SEQ_SCANS.get(), scans);
            }
        }
    }
}


#[test]
fn debug_stacktrace_captures_async_sync_chain_and_source_line_numbers() {
    let source = "\
fn inner() -> String {
    return std::debug::stacktrace();
}
fn middle() -> String {
    return inner();
}
async fn worker() -> String {
    await std::time::sleep_ms(0);
    return middle();
}
async fn entry() -> String {
    return await worker();
}";
    for slice in [1, 7, 4096] {
        let mut execution = frame(source, &[], Options::default());
        let mut waits = 0usize;
        let result = loop {
            match execution.poll(slice) {
                Poll::Yielded => {}
                Poll::Awaiting(ticket) => {
                    execution.take_request().unwrap();
                    waits += 1;
                    execution.resume(ticket, None).unwrap();
                }
                done => break done,
            }
        };
        assert_eq!(waits, 1);
        let Poll::Complete(Some(Value::Text(trace))) = result else {
            panic!("expected stacktrace string, got {result:?}");
        };
        let lines: Vec<_> = trace.lines().collect();
        assert_eq!(lines.len(), 4, "unexpected stacktrace:\n{trace}");
        assert!(lines[0].contains("at entry") && lines[0].contains("awaiting worker") && lines[0].contains("[<source>:12:"), "line 0: {}", lines[0]);
        assert!(lines[1].contains("at worker") && lines[1].contains("[<source>:9:"), "line 1: {}", lines[1]);
        assert!(lines[2].contains("at middle") && lines[2].contains("[<source>:5:"), "line 2: {}", lines[2]);
        assert!(lines[3].contains("at inner") && lines[3].contains("[<source>:2:"), "line 3: {}", lines[3]);
    }
    let sync_src = "\
fn inner() -> String {
    return std::debug::stacktrace();
}
fn entry() -> String {
    return inner();
}";
    let ast = celc_parser::parse(sync_src).unwrap();
    let funcs = nested::lower(&ast).unwrap();
    let program = crate::eval::Program::new(funcs).unwrap();
    let outcome = program.run("entry", &[], crate::eval::Options::default());
    assert_eq!(outcome.error, None);
    let Some(Value::Text(trace)) = outcome.reply else {
        panic!("expected sync stacktrace, got {:?}", outcome.reply);
    };
    let lines: Vec<_> = trace.lines().collect();
    assert_eq!(lines.len(), 2, "unexpected sync stacktrace:\n{trace}");
    assert!(lines[0].contains("at entry") && lines[0].contains("[<source>:5:"), "line 0: {}", lines[0]);
    assert!(lines[1].contains("at inner") && lines[1].contains("[<source>:2:"), "line 1: {}", lines[1]);
}

#[test]
fn debug_stacktrace_in_cold_branch_preserves_scalar_kernel_hot_loop() {
    use crate::resumable_jit::scalar_test_counters as hits;
    let source = "\
fn bump(x: u64) -> u64 { return x + 1; }
async fn entry(n: u64, dump: bool) -> u64 {
    i: u64 = 0;
    acc: u64 = 0;
    while i < n {
        if dump andalso i == 5 -> begin
            print(std::debug::stacktrace());
        end end
        acc += bump(i);
        i += 1;
    }
    return acc;
}";
    hits::reset();
    let out = compare_kernel(source, &[Value::U64(64), Value::Bool(false)], Options::default(), 4096);
    assert_eq!(out, Poll::Complete(Some(Value::U64(2080))));
    assert!(hits::LEAVES.get() >= 60, "expected hot loop in scalar kernel, got {} leaves", hits::LEAVES.get());

    let mut f = frame(source, &[Value::U64(10), Value::Bool(true)], Options::default());
    let result = loop {
        match f.poll(4096) {
            Poll::Yielded => {}
            done => break done,
        }
    };
    assert_eq!(result, Poll::Complete(Some(Value::U64(55))));
    let printed = String::from_utf8(f.take_output()).unwrap();
    assert!(printed.contains("at entry") && printed.contains("[<source>:7:"), "printed:\n{printed}");
}

#[test]
fn detached_send_default_elision_checks_all_execution_limits(){
 let defaults=Options::default();
 let mut custom=defaults.clone();
 assert!(custom.same_detached_limits(&defaults));
 custom.cancel=Some(Arc::new(AtomicBool::new(false)));
 assert!(custom.same_detached_limits(&defaults),"send deliberately detaches cancellation");
 for options in [
  Options{max_depth:defaults.max_depth-1,..defaults.clone()},
  Options{max_memory_bytes:defaults.max_memory_bytes-1,..defaults.clone()},
  Options{max_output_bytes:defaults.max_output_bytes-1,..defaults.clone()},
  Options{deadline:Some(Instant::now()),..defaults.clone()},
  Options{shared:Some(Arc::new(SharedBudget::new(defaults.max_output_bytes))),..defaults.clone()},
 ]{assert!(!options.same_detached_limits(&defaults));}
}

#[test]
fn prepared_binary_word_sites_keep_endianness_faults_and_slice_charges() {
    let source = "async fn entry(s:i64,u:u64,little:bool,big:u64)->bool {
        a=std::binary::pack_i64(s,little);
        b=std::binary::pack_u64(u,little);
        return std::binary::unpack_u64(a,false)==big andalso std::binary::unpack_u64(b,little)==u;
    }";
    for little in [true,false] {
        let word=u64::MAX-1;
        let args=[Value::I64(-2),Value::U64(word),Value::Bool(little),Value::U64(if little{word.swap_bytes()}else{word})];
        let mut baseline=frame(source,&args,Options::default());
        baseline.set_strict_audit(true);
        assert_eq!(baseline.poll(4096),Poll::Complete(Some(Value::Bool(true))));
        let peak=baseline.statistics().peak_memory_bytes;
        for (memory,expected) in [
            (peak,Poll::Complete(Some(Value::Bool(true)))),
            (peak-1,Poll::Failed(Error::MemoryExceeded)),
        ] {
            let opts=Options{max_memory_bytes:memory,..Options::default()};
            for slice in [1,4096] {
                let fast=frame(source,&args,opts.clone());
                let reference=frame(source,&args,opts.clone());
                assert_eq!(compare_frames(fast,reference,slice),expected);
            }
        }
    }
    let source="async fn entry(k:Binary)->u64{return std::binary::unpack_u64(k,false);}";
    for n in [0,7,9] {
        let mut f=frame(source,&[Value::bytes(vec![0;n])],Options::default());
        assert!(matches!(f.poll(1024),Poll::Failed(Error::Machine(Fault::InvalidValue(msg))) if msg.contains("eight bytes")));
    }
}

fn managed_table_frame(source:&str,parameters:&[Value],options:Options)->Frame{
    let ast=celc_parser::parse(source).unwrap();
    let program=Arc::new(celc_async_mir::owned::lower_managed_program(&ast,"entry").unwrap());
    Frame::with_program(Arc::new(CodeImage::new(1,[0;32],1,())),program,parameters,options).unwrap()
}

#[test]
fn managed_table_point_reply_matches_ticketed_resume_and_fuel() {
    check_table_point_reply(managed_table_frame);
}

struct TableWrites {
    count: std::cell::Cell<u64>,
}

impl TableWrites {
    fn write(&self, table: u64, key: &[u8], value: &[u8]) {
        let index = self.count.get();
        assert_eq!(table, 47);
        assert_eq!(key, index.to_be_bytes());
        assert_eq!(value, key);
        self.count.set(index + 1);
    }
}

impl DirectSendHost for TableWrites {
    fn send_inline(&self, _: &str, _: u64, _: u64, _: DirectArgs, _: &Options) -> Result<(), Fault> {
        unreachable!()
    }

    fn table_point(&self, name: &str, args: &mut [Value], _: Option<&ValueShape>) -> Result<Option<Value>, Fault> {
        assert_eq!(name, "std::table::put");
        let [Value::U64(table), Value::Bytes(key), Value::Bytes(value)] = args else {
            panic!("unexpected table write arguments");
        };
        self.write(*table, key.as_slice(), value.as_slice());
        Ok(Some(Value::Ok(Box::new(Value::Bool(true)))))
    }

    fn table_put_raw(&self, ordered: bool, table: u64, key: &[u8], value: &[u8], if_absent: bool) -> Option<Result<bool, String>> {
        assert!(!ordered && !if_absent);
        self.write(table, key, value);
        Some(Ok(true))
    }
}

fn table_write_loop_with_native_jit(rows: u64, options: Options) -> Frame {
    let source = r#"
        async fn entry(t:u64, n:u64)->Result<u64,String> {
            i:u64=0;
            while i<n {
                assert((await std::table::put(t,<<i:64/big>>,<<i:64/big>>))?);
                i+=1;
            }
            return Ok(i);
        }
    "#;
    let ast = celc_parser::parse(source).unwrap();
    let program = Arc::new(celc_async_mir::owned::lower_managed_program(&ast, "entry").unwrap());
    let executable = Executable::prepare_with_actor_native_jit(program, true).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    Frame::with_executable(image, executable, &[Value::U64(47), Value::U64(rows)], options).unwrap()
}

#[test]
fn table_write_loop_yields_without_replay_with_native_jit_enabled() {
    let rows = 512;
    let mut frame = table_write_loop_with_native_jit(rows, Options::default());
    let host = TableWrites { count: Default::default() };
    assert_eq!(frame.poll_with_send(1024, Some(&host)), Poll::Yielded);
    assert!((1..rows).contains(&host.count.get()));
    for _ in 0..rows {
        match frame.poll_with_send(1024, Some(&host)) {
            Poll::Yielded => continue,
            poll => {
                assert_eq!(poll, Poll::Complete(Some(Value::Ok(Box::new(Value::U64(rows))))));
                assert_eq!(host.count.get(), rows);
                return;
            }
        }
    }
    panic!("table write loop did not complete");
}

#[test]
fn synchronous_table_reply_matches_ticketed_resume_and_fuel() {
    check_table_point_reply(frame);
}

fn check_table_point_reply(make_frame:fn(&str,&[Value],Options)->Frame) {
    struct Host {
        reply: Value,
        calls: std::cell::Cell<usize>,
    }
    impl DirectSendHost for Host {
        fn send_inline(&self, _: &str, _: u64, _: u64, _: DirectArgs, _: &Options) -> Result<(), Fault> {
            unreachable!()
        }
        fn table_point(&self, name: &str, args: &mut [Value], _: Option<&ValueShape>) -> Result<Option<Value>, Fault> {
            assert_eq!(name, "std::table::get");
            assert_eq!(args, &[Value::U64(47), Value::bytes(vec![5])]);
            self.calls.set(self.calls.get()+1);
            Ok(Some(self.reply.clone()))
        }
    }
    let source = "async fn entry()->Result<Option<Binary>,String>{return await std::table::get(47,<<5>>);}";
    for reply in [
        Value::Ok(Box::new(Value::Some(Box::new(Value::bytes(vec![1; 128]))))),
        Value::Ok(Box::new(Value::None)),
        Value::Err(Box::new(Value::Text("closed".into()))),
    ] {
        let host=Host{reply:reply.clone(),calls:std::cell::Cell::new(0)};
        let mut inline=make_frame(source,&[],Options::default());
        let mut external=make_frame(source,&[],Options::default());
        let done=loop {
            match inline.poll_with_send(8,Some(&host)) {
                Poll::Yielded=>continue, result=>break result,
            }
        };
        assert_eq!(host.calls.get(),1);
        assert_eq!(done,Poll::Complete(Some(reply.clone())));
        let mut requests=0;
        loop {
            match external.poll(8) {
                Poll::Yielded=>continue,
                Poll::Awaiting(ticket)=>{
                    let request=external.take_request().unwrap();
                    assert_eq!(request.ticket,ticket);
                    assert_eq!(request.callee,"std::table::get");
                    assert_eq!(request.arguments,&[Value::U64(47),Value::bytes(vec![5])]);
                    assert!(matches!(external.resume(ticket,Some(Value::Bool(false))),Err(Error::ReplyType(_))));
                    external.resume(ticket,Some(reply.clone())).unwrap();
                    requests+=1;
                }
                result=>{assert_eq!(result,done);break;}
            }
        }
        assert_eq!(requests,1);
        assert_eq!(inline.statistics().fuel_used,external.statistics().fuel_used);
    }
}

#[test]
fn managed_table_point_loop_yields_and_writes_once() {
    struct Writes(std::cell::RefCell<Vec<u8>>);
    impl DirectSendHost for Writes {
        fn send_inline(&self, _: &str, _: u64, _: u64, _: DirectArgs, _: &Options) -> Result<(), Fault> {
            unreachable!()
        }
        fn table_point(&self, name: &str, args: &mut [Value], _: Option<&ValueShape>) -> Result<Option<Value>, Fault> {
            assert_eq!(name,"std::table::put");
            let [Value::U64(7), Value::Bytes(key), Value::Bytes(value)] = args else { panic!("bad put arguments") };
            assert_eq!(key,value);
            self.0.borrow_mut().push(key[0]);
            Ok(Some(Value::Ok(Box::new(Value::Bool(true)))))
        }
    }
    let source=r#"async fn entry()->u64{
        i:u64=0;
        while i<8{
            reply=await std::table::put(7,<<i:8>>,<<i:8>>);
            case reply of Ok(ok)->begin assert(ok); end; Err(_)->begin return 0; end end
            i+=1;
        }
        return i;
    }"#;
    let host=Writes(Default::default());
    let mut f=managed_table_frame(source,&[],Options::default());
    let mut yields=0;
    loop {
        let before=host.0.borrow().len();
        match f.poll_with_send(1,Some(&host)) {
            Poll::Yielded=>yields+=1,
            done=>{assert_eq!(done,Poll::Complete(Some(Value::U64(8))));break;}
        }
        assert!(host.0.borrow().len()-before<=1);
        assert!(yields<1000);
    }
    assert!(yields>=8);
    assert_eq!(&*host.0.borrow(),&[0,1,2,3,4,5,6,7]);
}

#[test]
fn managed_table_point_checks_large_input_before_publishing_and_large_reply_on_resume() {
    let source="async fn entry(k:Binary)->Result<Option<Binary>,String>{return await std::table::get(7,k);}";
    let mut f=managed_table_frame(source,&[Value::bytes(vec![0;4096])],Options::default());
    // Limit the already initialized frame to its live storage. Copying the
    // key for dispatch must fail before an external caller can observe it.
    f.options.max_memory_bytes=f.machine.as_ref().unwrap().managed_memory_bytes().unwrap();
    assert_eq!(f.poll(1024),Poll::Failed(Error::MemoryExceeded));
    assert!(f.take_request().is_none());

    let mut f=managed_table_frame(source,&[Value::bytes(vec![0])],Options{max_memory_bytes:4096,..Default::default()});
    let Poll::Awaiting(ticket)=f.poll(1024) else { panic!("expected external get"); };
    let request=f.take_request().unwrap();
    assert_eq!(request.callee,"std::table::get");
    let reply=Value::Ok(Box::new(Value::Some(Box::new(Value::bytes(vec![0;8192])))));
    assert_eq!(f.resume(ticket,Some(reply)),Err(Error::MemoryExceeded));
    assert!(f.finished);
    assert!(f.take_request().is_none());
}

#[test]
fn mutual_recursion_respects_low_quantum_and_matches_resumable() {
    let source = r#"
        fn ping(n: u64) -> u64 {
            if n == 0 -> begin return 0; end end
            return 1 + pong(n - 1);
        }
        fn pong(n: u64) -> u64 {
            if n == 0 -> begin return 0; end end
            return 1 + ping(n - 1);
        }
        async fn entry(n: u64) -> u64 {
            return ping(n);
        }
    "#;
    let mut frame = frame(source, &[Value::U64(80)], Options::default());
    // First poll with quantum=64 MUST yield before consuming > 64 reductions
    // (mutual recursion must not be misclassified as acyclic).
    let first = frame.poll(64);
    assert_eq!(first, Poll::Yielded, "mutual recursion must yield within quantum=64");
    assert!(
        frame.stats.fuel_used <= 64 + 16,
        "mutual recursion overran quantum=64: fuel_used={}",
        frame.stats.fuel_used
    );
    let mut final_poll = first;
    for _ in 0..100 {
        if final_poll != Poll::Yielded {
            break;
        }
        final_poll = frame.poll(64);
    }
    assert_eq!(final_poll, Poll::Complete(Some(Value::U64(80))));
}

#[test]
fn native_and_resumable_actor_paths_enforce_same_max_call_depth() {
    let source = r#"
        fn recurse(n: u64) -> u64 {
            if n == 0 -> begin return 0; end end
            return 1 + recurse(n - 1);
        }
        async fn entry(n: u64) -> u64 {
            return recurse(n);
        }
    "#;
    // Both native-stack (quantum=4096) and resumable (quantum=1) must agree on
    // DepthExceeded when recursion exceeds Options::max_depth (128).
    let opts = Options { max_depth: 128, ..Options::default() };
    let mut fast = frame(source, &[Value::U64(240)], opts.clone());
    let fast_res = loop {
        match fast.poll(4096) {
            Poll::Yielded => continue,
            other => break other,
        }
    };
    let mut slow = frame(source, &[Value::U64(240)], opts);
    let slow_res = loop {
        match slow.poll(1) {
            Poll::Yielded => continue,
            other => break other,
        }
    };
    assert_eq!(fast_res, Poll::Failed(Error::DepthExceeded));
    assert_eq!(slow_res, Poll::Failed(Error::DepthExceeded));
}


#[test]
fn cross_backend_actor_parity_return_error_output_and_yield() {
    // 1. Yielding loop with output: high-quantum (native+scalar) vs low-quantum (resumable).
    let loop_src = r#"
        async fn entry(n: u64) -> u64 {
            acc: u64 = 0;
            i: u64 = 0;
            while i < n {
                if i == 10 -> begin print("mid:"); end end
                acc = acc + i;
                i = i + 1;
            }
            print("end");
            return acc;
        }
    "#;
    let run_actor = |src: &str, args: &[Value], opts: Options, quantum: u32| {
        let mut f = frame(src, args, opts);
        let mut yields = 0u64;
        let res = loop {
            match f.poll(quantum) {
                Poll::Yielded => { yields += 1; continue; }
                other => break other,
            }
        };
        let output = f.take_output();
        (res, output, yields)
    };
    let (fast_res, fast_out, _) = run_actor(loop_src, &[Value::U64(40)], Options::default(), 4096);
    let (slow_res, slow_out, slow_yields) = run_actor(loop_src, &[Value::U64(40)], Options::default(), 32);
    assert_eq!(fast_res, Poll::Complete(Some(Value::U64(780))));
    assert_eq!(slow_res, fast_res);
    assert_eq!(fast_out, b"mid:end");
    assert_eq!(slow_out, fast_out);
    assert!(slow_yields > 0, "expected low quantum to yield");

    // 2. Fault + pre-fault output prefix parity.
    let fault_src = r#"
        fn div_it(d: i64) -> i64 {
            print("pre:");
            return 10 / d;
        }
        async fn entry(d: i64) -> i64 {
            return div_it(d);
        }
    "#;
    let (f_err, f_err_out, _) = run_actor(fault_src, &[Value::I64(0)], Options::default(), 4096);
    let (s_err, s_err_out, _) = run_actor(fault_src, &[Value::I64(0)], Options::default(), 1);
    assert!(matches!(f_err, Poll::Failed(Error::Machine(_))), "got {:?}", f_err);
    assert_eq!(s_err, f_err);
    assert_eq!(f_err_out, b"pre:");
    assert_eq!(s_err_out, f_err_out);

    // 3. Mutual recursion yielding fairness under quantum=64.
    let mutual_src = r#"
        fn ping(n: u64) -> u64 {
            if n == 0 -> begin print("ok"); return 0; end end
            return 1 + pong(n - 1);
        }
        fn pong(n: u64) -> u64 {
            if n == 0 -> begin print("ok"); return 0; end end
            return 1 + ping(n - 1);
        }
        async fn entry(n: u64) -> u64 {
            return ping(n);
        }
    "#;
    let mut f = frame(mutual_src, &[Value::U64(80)], Options::default());
    let first = f.poll(64);
    assert_eq!(first, Poll::Yielded, "mutual recursion must yield within quantum=64");
    assert!(f.statistics().fuel_used <= 66, "first slice exceeded quantum bound: {}", f.statistics().fuel_used);
    let final_res = loop {
        match f.poll(64) {
            Poll::Yielded => continue,
            other => break other,
        }
    };
    let final_out = f.take_output();
    let (s_res, s_out, _) = run_actor(mutual_src, &[Value::U64(80)], Options::default(), 1);
    assert_eq!(final_res, Poll::Complete(Some(Value::U64(80))));
    assert_eq!(s_res, final_res);
    assert_eq!(final_out, b"ok");
    assert_eq!(s_out, final_out);
}

#[test]
fn default_4096_poll_budget_yields_on_long_loop_instead_of_running_to_completion() {
    let ast = celc_parser::parse(
        r#"async fn sum100k() -> u64 {
            i: u64 = 0;
            acc: u64 = 0;
            while i < 100000 {
                acc += i;
                i += 1;
            }
            return acc;
        }"#,
    )
    .unwrap();
    let exe = Executable::prepare(Arc::new(celc_async_mir::owned::lower_program(&ast, "sum100k").unwrap())).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let mut frame = Frame::with_executable(image, exe, &[], Options::default()).unwrap();
    let first = frame.poll(4096);
    assert!(
        matches!(first, Poll::Yielded),
        "poll(4096) must yield on 100k loop instead of running to completion, got {first:?}"
    );
    assert!(
        frame.statistics().fuel_used <= 4160,
        "first poll(4096) exceeded quantum: {}",
        frame.statistics().fuel_used
    );
    let mut polls = 1usize;
    loop {
        match frame.poll(4096) {
            Poll::Yielded => {
                polls += 1;
                assert!(polls < 500, "too many polls");
            }
            Poll::Complete(Some(Value::U64(v))) => {
                assert_eq!(v, 4_999_950_000);
                break;
            }
            other => panic!("unexpected poll result: {other:?}"),
        }
    }
    assert!(polls > 10, "expected multi-poll cooperative execution, got {polls} polls");
}

#[test]
fn native_fiber_work_stealing_migration_quantum_64_preserves_exact_results() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    let source = "async fn entry(n:u64)->u64{
        m:Map<u64,u64>=#{};
        v:Vec<u64>=vec_with_capacity(n);
        i:u64=0;
        while i<n {
            vec_push(v,i);
            map_put(m,i,i*3);
            i+=1;
        }
        acc:u64=0;
        j:u64=0;
        while j<n {
            acc+=v[j];
            j+=1;
        }
        return acc + len(m);
    }";
    let queue: Arc<Mutex<VecDeque<(u64, Frame)>>> = Arc::new(Mutex::new(VecDeque::new()));
    let mut expected_total = 0u64;
    for k in 0..64u64 {
        let n = 64 + (k % 8) * 16;
        expected_total += n * (n - 1) / 2 + n;
        let f = frame(source, &[Value::U64(n)], Options::default());
        queue.lock().unwrap().push_back((n, f));
    }

    let completed_sum = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let completed_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let q = Arc::clone(&queue);
            let sum = Arc::clone(&completed_sum);
            let cnt = Arc::clone(&completed_count);
            scope.spawn(move || loop {
                let task = q.lock().unwrap().pop_front();
                let Some((n, mut f)) = task else {
                    if cnt.load(Ordering::Acquire) == 64 {
                        break;
                    }
                    std::thread::yield_now();
                    continue;
                };
                match f.poll(64) {
                    Poll::Yielded => {
                        assert_eq!(f.stats.jit_frames, "native-stack");
                        q.lock().unwrap().push_back((n, f));
                    }
                    Poll::Complete(Some(Value::U64(val))) => {
                        assert_eq!(val, n * (n - 1) / 2 + n);
                        assert_eq!(f.stats.jit_frames, "native-stack");
                        sum.fetch_add(val, Ordering::AcqRel);
                        cnt.fetch_add(1, Ordering::AcqRel);
                    }
                    other => panic!("unexpected poll outcome for n={n}: {other:?}"),
                }
            });
        }
    });
    assert_eq!(completed_count.load(Ordering::Acquire), 64);
    assert_eq!(completed_sum.load(Ordering::Acquire), expected_total);
}

#[test]
fn native_fiber_cancel_and_drop_unwind_cleanly() {
    let source = "async fn entry(n:u64)->u64{
        v:Vec<u64>=vec_with_capacity(n);
        i:u64=0;
        while i<n { vec_push(v,i); i+=1; }
        return len(v);
    }";
    for idx in 0..64u64 {
        let mut f = frame(source, &[Value::U64(100_000)], Options::default());
        assert_eq!(f.poll(64), Poll::Yielded);
        assert_eq!(f.stats.jit_frames, "native-stack");
        if idx % 2 == 0 {
            f.cancel();
            assert_eq!(f.poll(64), Poll::Failed(Error::Cancelled));
        } else {
            drop(f);
        }
    }
}

#[test]
fn w3_native_stack_binary_push_and_handle_equality() {
    let src_bp = "async fn entry(n:u64)->u64{
        b:Binary=<<>>;
        i:u64=0;
        while i<n {
            binary_push(b,i%256);
            i+=1;
        }
        return len(b) + b[n-1];
    }";
    let mut f = frame(src_bp, &[Value::U64(100)], Options::default());
    let out = loop {
        match f.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out, Poll::Complete(Some(Value::U64(199))));
    assert_eq!(f.stats.jit_frames, "native-stack");

    let src_eq = r#"
        async fn entry(a: String, b: String) -> u64 {
            score: u64 = 0;
            if a == b -> begin score += 1; end end
            return score;
        }
    "#;
    let mut f3 = frame(
        src_eq,
        &[
            Value::Text("alice".into()),
            Value::Text("alice".into()),
        ],
        Options::default(),
    );
    let out3 = loop {
        match f3.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out3, Poll::Complete(Some(Value::U64(1))));
    assert_eq!(f3.stats.jit_frames, "native-stack");
}

#[test]
fn native_fiber_runs_with_shared_budget_and_enforces_output_limit() {
    let source = "async fn entry(n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + i; i += 1; }
        return acc;
    }";
    let shared = Arc::new(SharedBudget::service_control(4096));
    let mut f = frame(
        source,
        &[Value::U64(10_000)],
        Options {
            shared: Some(Arc::clone(&shared)),
            ..Options::default()
        },
    );
    let mut yields = 0u32;
    let out = loop {
        match f.poll(64) {
            Poll::Yielded => {
                yields += 1;
                assert_eq!(f.stats.jit_frames, "native-stack");
            }
            other => break other,
        }
    };
    assert!(yields > 0, "expected cooperative fiber yields under SharedBudget");
    assert_eq!(out, Poll::Complete(Some(Value::U64(49_995_000))));
    assert_eq!(f.stats.jit_frames, "native-stack");

    // Shared output quota is still enforced on native fibers.
    let print_src = "async fn entry(n:u64)->u64{
        i:u64=0;
        while i<n { print_u64(i); i += 1; }
        return i;
    }";
    let tiny_shared = Arc::new(SharedBudget::service_control(16));
    let mut f_print = frame(
        print_src,
        &[Value::U64(100)],
        Options {
            shared: Some(Arc::clone(&tiny_shared)),
            ..Options::default()
        },
    );
    let out_print = loop {
        match f_print.poll(64) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out_print, Poll::Failed(Error::OutputExceeded));
    assert_eq!(tiny_shared.failure(), Some(Fault::OutputExceeded));
}

#[test]
fn reset_reusable_clears_suspended_native_fiber() {
    let source = "async fn entry(n:u64)->u64{
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + 1; i += 1; }
        return acc;
    }";
    let opts = Options::default();
    let mut f = frame(source, &[Value::U64(100_000)], opts.clone());
    assert_eq!(f.poll(64), Poll::Yielded);
    assert!(f.native_fiber.is_some(), "expected frame to be suspended in native_fiber");

    // Resetting the reusable frame must drop the suspended fiber and run the new invocation.
    f.reset_reusable(&[], &[Value::U64(7)], &opts).unwrap();
    assert!(f.native_fiber.is_none());
    let out = loop {
        match f.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out, Poll::Complete(Some(Value::U64(7))));
}

#[test]
fn native_fiber_flushes_shared_output_on_yield_and_preserves_output_on_cancel() {
    let source_a = "async fn entry(n:u64)->u64{
        print(\"AAAA\");
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + i; i += 1; }
        return acc;
    }";
    let source_b = "async fn entry(n:u64)->u64{
        print(\"BBBB\");
        i:u64=0; acc:u64=0;
        while i<n { acc = acc + i; i += 1; }
        return acc;
    }";
    // 1. Shared 6-byte output budget: A prints 4 bytes ("AAAA") and yields;
    //    B must see only 2 bytes left and fail, while A retains its output and completes.
    let shared_out = Arc::new(OutputBudget::new(6));
    let mut a = frame(
        source_a,
        &[Value::U64(5_000)],
        Options {
            shared_output: Some(Arc::clone(&shared_out)),
            ..Options::default()
        },
    );
    let mut b = frame(
        source_b,
        &[Value::U64(10)],
        Options {
            shared_output: Some(Arc::clone(&shared_out)),
            ..Options::default()
        },
    );
    assert_eq!(a.poll(64), Poll::Yielded);
    assert_eq!(a.output(), b"AAAA");
    let out_b = loop {
        match b.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out_b, Poll::Failed(Error::OutputExceeded));
    let out_a = loop {
        match a.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(out_a, Poll::Complete(Some(Value::U64(12_497_500))));
    assert_eq!(a.output(), b"AAAA");

    // 2. Cancelling a suspended fiber preserves output flushed prior to yield.
    let mut c = frame(source_a, &[Value::U64(5_000)], Options::default());
    assert_eq!(c.poll(64), Poll::Yielded);
    assert_eq!(c.output(), b"AAAA");
    c.cancel();
    assert_eq!(c.poll(64), Poll::Failed(Error::Cancelled));
    assert_eq!(c.output(), b"AAAA");
}

#[test]
fn funded_diamond_if_else_match_mir() {
    let src = "async fn entry(n: u64, seed: u64) -> u64 {
        x: u64 = seed;
        a: u64 = 0;
        b: u64 = 0;
        i: u64 = 0;
        while i < n {
            x = (x * 48271 + 1) % 65521;
            if x % 2 == 0 -> begin
                t1: u64 = x + 3;
                a += t1;
                b += 1;
            end;
                _ -> begin
                t2: u64 = x / 3;
                a += t2;
                b += 2;
            end
            end
            i += 1;
        }
        return a + b;
    }";
    let mut fast = frame(src, &[Value::U64(1024), Value::U64(37)], Options::default());
    fast.set_strict_audit(true);
    let mut reference = frame(src, &[Value::U64(1024), Value::U64(37)], Options::default());
    reference.set_strict_audit(true);
    let body = reference.machine.as_mut().unwrap().take_jit_body().unwrap().1;
    assert!(body.scalar.is_some());
    loop {
        let actual = fast.poll(64);
        let mut expected = Poll::Yielded;
        for _ in 0..64 {
            let mut host = FrameHost { frame: &mut reference, error: None, send_host: None, poll_budget: 0 };
            match body.run(&mut host, &mut 1) {
                Ok(crate::resumable_jit::Stop::Yielded) => (),
                Ok(crate::resumable_jit::Stop::Complete(done)) => {
                    expected = reference.complete_segment(done.reply, None).unwrap();
                    break;
                }
                Err(e) => { expected = Poll::Failed(host.error.unwrap_or(Error::Machine(e))); break; }
                _ => panic!("unexpected stop"),
            }
        }
        assert_eq!(actual, expected);
        let fa = fast.statistics();
        let fb = reference.statistics();
        assert_eq!((fa.steps, fa.fuel_used), (fb.steps, fb.fuel_used));
        if actual != Poll::Yielded { break; }
        let ma = fast.machine.as_ref().unwrap();
        let mb = reference.machine.as_ref().unwrap();
        assert_eq!((ma.cursor, &ma.registers), (mb.cursor, &mb.registers));
    }
}

#[test]
fn funded_diamond_overflow_bail_matches_fault() {
    let src = "async fn entry(n: u64, flag: u64, big: i64) -> i64 {
        acc: i64 = 0;
        i: u64 = 0;
        while i < n {
            if flag == 0 -> begin
                acc = big + 1;
            end;
                _ -> begin
                acc = acc + 1;
            end
            end
            i += 1;
        }
        return acc;
    }";
    let mut safe = frame(src, &[Value::U64(32), Value::U64(1), Value::I64(i64::MAX)], Options::default());
    safe.set_strict_audit(true);
    let safe_res = loop {
        match safe.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert_eq!(safe_res, Poll::Complete(Some(Value::I64(32))));

    let mut ovf = frame(src, &[Value::U64(32), Value::U64(0), Value::I64(i64::MAX)], Options::default());
    ovf.set_strict_audit(true);
    let ovf_res = loop {
        match ovf.poll(4096) {
            Poll::Yielded => {}
            other => break other,
        }
    };
    assert!(matches!(ovf_res, Poll::Failed(Error::Machine(Fault::Arithmetic))), "got {ovf_res:?}");
}

#[test]
fn funded_diamond_nested_taken_mask() {
    let src = "async fn entry(n: u64, seed: u64) -> u64 {
        x: u64 = seed;
        total: u64 = 0;
        i: u64 = 0;
        while i < n {
            x = (x * 48271 + 1) % 65521;
            tag: u64 = x % 4;
            if tag == 0 -> begin total += x; end;
                tag == 1 -> begin total += x + 1; end;
                tag == 2 -> begin total += x / 3; end;
                _ -> begin total += x + 7; end
            end
            i += 1;
        }
        return total;
    }";
    let mut fast = frame(src, &[Value::U64(256), Value::U64(41)], Options::default());
    fast.set_strict_audit(true);
    let mut reference = frame(src, &[Value::U64(256), Value::U64(41)], Options::default());
    reference.set_strict_audit(true);
    let body = reference.machine.as_mut().unwrap().take_jit_body().unwrap().1;
    assert!(body.scalar.is_some());
    loop {
        let actual = fast.poll(32);
        let target_fuel = fast.statistics().fuel_used;
        let mut expected = Poll::Yielded;
        while reference.statistics().fuel_used < target_fuel {
            let mut host = FrameHost { frame: &mut reference, error: None, send_host: None, poll_budget: 0 };
            match body.run(&mut host, &mut 1) {
                Ok(crate::resumable_jit::Stop::Yielded) => (),
                Ok(crate::resumable_jit::Stop::Complete(done)) => {
                    expected = reference.complete_segment(done.reply, None).unwrap();
                    break;
                }
                Err(e) => { expected = Poll::Failed(host.error.unwrap_or(Error::Machine(e))); break; }
                _ => panic!("unexpected stop"),
            }
        }
        assert_eq!(actual, expected);
        let fa = fast.statistics();
        let fb = reference.statistics();
        assert_eq!((fa.steps, fa.fuel_used), (fb.steps, fb.fuel_used));
        if actual != Poll::Yielded { break; }
        let ma = fast.machine.as_ref().unwrap();
        let mb = reference.machine.as_ref().unwrap();
        assert_eq!((ma.cursor, &ma.registers), (mb.cursor, &mb.registers));
    }
}
