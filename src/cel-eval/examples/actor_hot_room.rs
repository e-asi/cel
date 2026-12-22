#[path = "../../cel-distributed/examples/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;


fn compile_catalog(source: &str) -> (Arc<Catalog>, Arc<CodeImage>) {
    let parsed = celc_parser::parse(source).expect("parse benchmark actor");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor");
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile catalog"));
    (catalog, image)
}

const SOURCE: &str = r#"
actor Room {
    state { total: u64 = 0; done: u64 = 0; }
    on Push(v: u64) { state.total += v; }
    on Done(counter: u64, expected: u64) {
        state.done += 1;
        if state.done == expected ->
            begin
                case std::atomic::store_u64(counter, state.total + 1) of
                    Ok(value) -> begin assert(value); end;
                    Err(error) -> begin assert(false); end
                end
            end
        end
    }
    on Ping() -> u64 { return 7; }
}
actor Sender {
    on Blast(target: ActorRef<Room>, count: u64) -> u64 {
        i: u64 = 0;
        while i < count { send(target, Room::Push(1)), i += 1 }
        return count;
    }
    on Mark(target: ActorRef<Room>, counter: u64, expected: u64) -> u64 {
        send(target, Room::Done(counter, expected));
        return 1;
    }
}
actor Observer {
    on Init() -> u64 { return case std::atomic::new_u64(0) of Ok(v) -> v; Err(e) -> 0 end; }
    on Read(handle: u64) -> u64 { return case std::atomic::load_u64(handle) of Ok(v) -> v; Err(e) -> 0 end; }
}
"#;

fn main() {
    support::fail_fast();
    let workers = support::option("--workers", 9) as usize;
    let producers = support::option("--producers", 4) as usize;
    let n = support::option("--messages", 3_200_000);
    let latency = support::option("--latency", 0) != 0;
    let pace = support::option("--pace-chunk", 0);
    let interval = Duration::from_millis(5);
    let admission = support::option("--admission", 0) != 0;
    assert!((1..=8).contains(&producers) && n >= producers as u64 && n.is_multiple_of(producers as u64));
    let each = n / producers as u64;
    let (catalog, image) = compile_catalog(SOURCE);
    let mut vm = Vm::new(workers, 256).unwrap();
    let service = Service::attach_local(&vm, Config {
        max_actors: 64, frame: Options::default(),
        ..Default::default()
    }, Arc::clone(&catalog), 0, None).unwrap();
    let spawn = |name: &str| service.spawn(catalog.plans()[name].clone(), Arc::clone(&image), 0).unwrap();
    let room = spawn("Room");
    let observer = spawn("Observer");
    let senders: Vec<_> = (0..producers).map(|_| spawn("Sender")).collect();
    let read = |call: cel_nested_vm::scheduled_actor::Call| {
        let wire = call.receiver().recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
        match wire { cel_schema::Value::U64(v) => v, other => panic!("not u64: {other:?}") }
    };
    let counter = read(observer.try_call(1, vec![]).unwrap());
    let address = || Value::Record(vec![Value::U64(vm.instance_id()), Value::U64(room.id())]);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(pace==0||each.is_multiple_of(pace));
    cel_nested_vm::perf::reset();
    let t0 = Instant::now()+if pace>0{Duration::from_millis(30)}else{Duration::ZERO};
    let calls: Vec<_> = if pace==0 {senders.iter().map(|s| s.try_call(1, vec![address(), Value::U64(each)]).unwrap()).collect()}else{Vec::new()};
    let probe = latency.then(|| {
        let room = Arc::clone(&room);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut samples = Vec::new();
            let mut admits = Vec::new();
            let mut planned=t0;
            let end=t0+interval.mul_f64(if pace==0{0.0}else{each as f64/pace as f64});
            while if pace==0{!stop.load(std::sync::atomic::Ordering::Acquire)}else{planned<end} {
                if pace>0{std::thread::sleep(planned.saturating_duration_since(Instant::now()));}
                let start = if pace==0{Instant::now()}else{planned};
                let submit=Instant::now();
                let call=room.try_call(3, vec![]).unwrap();
                if admission { admits.push(submit.elapsed().as_nanos() as u64); }
                assert_eq!(read(call), 7);
                samples.push(start.elapsed().as_nanos() as u64);
                if pace==0{std::thread::sleep(Duration::from_millis(1));}else{planned+=Duration::from_millis(2);}
            }
            (samples, admits)
        })
    });
    let mut late_ns=Vec::new();
    if let Some(rounds) = each.checked_div(pace) {
        for i in 0..rounds{
            let planned=t0+interval.mul_f64(i as f64);
            std::thread::sleep(planned.saturating_duration_since(Instant::now()));
            let calls:Vec<_>=senders.iter().map(|a|{
                late_ns.push(planned.elapsed().as_nanos() as u64);
                a.try_call(1,vec![address(),Value::U64(pace)]).unwrap()
            }).collect();
            for call in calls{assert_eq!(read(call),pace);}
        }
    } else { for c in calls{assert_eq!(read(c),each);} }
    let sent = t0.elapsed();
    // The original sender publishes its own final marker, in its next turn.
    // No queries are sent to Room in the throughput run.
    let marks: Vec<_> = senders.iter().map(|s| s.try_call(2, vec![address(), Value::U64(counter), Value::U64(producers as u64)]).unwrap()).collect();
    for c in marks { assert_eq!(read(c), 1); }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let done = read(observer.try_call(2, vec![Value::U64(counter)]).unwrap());
        if done > 0 { assert_eq!(done - 1, n, "early marker or wrong total"); break; }
        assert!(Instant::now() < deadline, "completion timeout");
        std::thread::sleep(Duration::from_micros(100));
    }
    let dur = t0.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Release);
    let (samples, admits) = probe.map_or_else(||(Vec::new(), Vec::new()), |p| p.join().unwrap());
    let list = samples.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let admit_list = admits.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let late_list=late_ns.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    println!("{{\"runtime\":\"cel\",\"producers\":{producers},\"messages\":{n},\"wall_ms\":{:.6},\"sender_ms\":{:.6},\"msgs_per_sec\":{:.3},\"probe_ns\":[{list}],\"admit_ns\":[{admit_list}],\"pace_late_ns\":[{late_list}]}}",
        dur.as_secs_f64()*1000.0, sent.as_secs_f64()*1000.0, n as f64/dur.as_secs_f64());
    if cfg!(feature="actor-profile"){
       for p in cel_nested_vm::perf::snapshot(){eprintln!("{} {} {}",p.name,p.count,p.nanoseconds);}
    }
    service.shutdown(); vm.shutdown();
}
