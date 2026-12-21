//! Measure CRUD inside compiled .cer handlers, including VM effects and scheduling.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{
    local_actor::Catalog,
    scheduled_actor::{Config, ScheduledActor, Service},
};
use cel_runtime::Vm;
use cel_schema::Value as Reply;
use celc_mir::sum_layout::Value;

#[path = "../../../src/cel-distributed/examples/support/mod.rs"]
mod support;

mod read_path;

fn call_checked(
    actor: &ScheduledActor,
    handler: u32,
    phase: &str,
    args: Vec<Value>,
    timeout: Duration,
) {
    let ticket = actor.try_call(handler, args).unwrap();
    let reply = ticket.receiver().recv_timeout(timeout).unwrap().unwrap();
    assert_eq!(
        reply,
        Reply::Bool(true),
        "{phase} handler rejected the operation"
    );
}

fn main() {
    support::fail_fast();
    let requested = std::env::args().nth(1).expect("table type");
    let name = requested.as_str();
    let count = usize::try_from(support::option("--count", 10_000)).expect("native count");
    let workers = support::option("--actors", 1) as usize;
    assert!(count > 0 && count <= usize::MAX / 64 && (1..=64).contains(&workers));
    let diagnostic = name == "read-path";
    let program = if diagnostic {
        include_str!("read_path.cer").to_owned()
    } else {
        crud_program(name)
    };
    let ast = celc_parser::parse(&program).unwrap();
    let ast = celc_project::link_standard_imports(ast).unwrap();
    let prepared = celc_actor::local_actor::prepare(&ast).unwrap();
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile_managed(&prepared, image.clone()).unwrap());
    let mut vm = Vm::new(workers, 128).unwrap();
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: workers + 1,
            frame: cel_nested_vm::owned_async::Options {
                ..Default::default()
            },
            ..Default::default()
        },
        catalog.clone(),
        8,
        None,
    )
    .unwrap();
    let plan = &catalog.plans()["Rows"];
    let actors: Vec<_> = (0..workers)
        .map(|_| service.spawn(plan.clone(), image.clone(), 0).unwrap())
        .collect();
    let handler = |name: &str| {
        plan.contract()
            .handlers
            .iter()
            .find(|h| h.name == name)
            .unwrap()
            .id
    };
    if diagnostic {
        read_path::measure(&actors, handler, count);
        service.shutdown();
        vm.shutdown();
        return;
    }
    let control = |name: &str, n: usize| {
        call_checked(
            &actors[0],
            handler(name),
            name,
            vec![Value::U64(n as u64)],
            Duration::from_secs(20),
        );
    };
    control("Open", count);
    let baseline_rss = support::Metrics::start().finish().2;
    for phase in ["Insert", "Read", "Update", "Verify", "Delete"] {
        let start = Instant::now();
        let id = handler(phase);
        std::thread::scope(|scope| {
            for (lane, actor) in actors.iter().enumerate() {
                scope.spawn(move || {
                    let end = count * (lane + 1) / workers;
                    for first in (count * lane / workers..end).step_by(64) {
                        let last = (first + 64).min(end);
                        call_checked(
                            actor,
                            id,
                            phase,
                            vec![Value::U64(first as u64), Value::U64(last as u64)],
                            Duration::from_secs(30),
                        );
                    }
                });
            }
        });
        let mops = count as f64 / start.elapsed().as_secs_f64() / 1e6;
        control("Check", if phase == "Delete" { 0 } else { count });
        let rss = support::Metrics::start().finish().2;
        println!(
            "{{\"table\":\"{name}\",\"actors\":{workers},\"count\":{count},\"phase\":\"{phase}\",\"mops\":{mops:.6},\"baseline_rss\":{},\"rss\":{}}}",
            support::memory(baseline_rss), support::memory(rss)
        );
    }
    service.shutdown();
    vm.shutdown();
}

fn crud_program(name: &str) -> String {
    let (module, init, insert, get, update, verify, delete) = match name {
        "set" | "ordered" | "cache" => {
            let module = match name {
                "set" => "table",
                "ordered" => "ordered_set_table",
                _ => "cache_table",
            };
            (
                module,
                if name == "cache" { "n,n*16" } else { "" },
                "assert(M::put(t,clone(k),clone(k))?);",
                "case M::get(t,clone(k))? of Some(v) -> begin <<word:64/big>> = v; assert(word==i); end; None -> begin return Err(\"missing\"); end end;",
                "assert(M::put(t,clone(k),<<j:64/big>>)?);",
                "case M::get(t,clone(k))? of Some(v) -> begin <<word:64/big>> = v; assert(word==j); end; None -> begin return Err(\"missing\"); end end;",
                "assert(M::remove(t,clone(k))?);",
            )
        }
        "bag" | "duplicate" => (
            if name == "bag" {
                "bag_table"
            } else {
                "duplicate_bag_table"
            },
            "",
            "assert(M::insert(t,clone(g),clone(k))?);",
            "assert(M::contains(t,clone(g),clone(k))?);",
            "assert(M::delete_object(t,clone(g),clone(k))?==1); assert(M::insert(t,clone(g),<<j:64/big>>)?);",
            "assert(M::contains(t,clone(g),<<j:64/big>>)?);",
            "assert(M::delete_object(t,clone(g),<<j:64/big>>)?==1);",
        ),
        "zset" => (
            "zset_table",
            "n,n*16",
            "assert(M::zadd(t,clone(k),1.0)?);",
            "assert(case M::zscore(t,clone(k))? of Some(s) -> s==1.0; None -> false end);",
            "assert(M::zincrby(t,clone(k),1.0)?==2.0);",
            "assert(case M::zscore(t,clone(k))? of Some(s) -> s==2.0; None -> false end);",
            "assert(M::zrem(t,clone(k))?);",
        ),
        _ => panic!("unknown managed table"),
    };
    let mut program = format!(
        "fn do_Open(n:u64)->Result<bool,String>{{ t=M::new({init})?; assert(M::register_name(t,\"bench\")?); return Ok(true); }} "
    );
    program.push_str("fn do_Check(n:u64)->Result<bool,String>{ t=case M::lookup_name(\"bench\")? of Some(h)->h; None->0 end; assert(M::size(t)?==n); return Ok(true); } ");
    let phases = [
        ("Insert", insert),
        ("Read", get),
        ("Update", update),
        ("Verify", verify),
        ("Delete", delete),
    ];
    for (phase, body) in phases {
        let grouped = if matches!(name, "bag" | "duplicate") {
            "gid=i/8; g=<<gid:64/big>>;"
        } else {
            ""
        };
        program.push_str(&format!("fn do_{phase}(a:u64,b:u64)->Result<u64,String>{{ t=case M::lookup_name(\"bench\")? of Some(h)->h; None->0 end; i:u64=a; while i<b {{ j=i+16777217; k=<<i:64/big>>; {grouped} {body} i+=1; }} return Ok(i-a); }} "));
    }
    program.push_str(" actor Rows { ");
    for (phase, _) in phases {
        program.push_str(&format!("on {phase}(a:u64,b:u64)->bool{{ r=case do_{phase}(a,b) of Ok(n)->n==b-a; Err(_)->false end; assert(r); return r; }} "));
    }
    for phase in ["Open", "Check"] {
        program.push_str(&format!("on {phase}(n:u64)->bool{{ r=case do_{phase}(n) of Ok(v)->v; Err(_)->false end; assert(r); return r; }} "));
    }
    program.push('}');
    program.replace("M::", &format!("{module}:"))
}
