//! Measure one shared table per process through one or more native cel actors.
#[path = "../../../src/cel-distributed/examples/support/mod.rs"]
mod support;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use cel_runtime::{ActorDecision, Vm};
use cel_table::{
    ShardedTable,
    bag::BagTable,
    cache::CacheTable,
    ordered_set::OrderedSetTable,
    snapshots::{Condition, SnapshotTable},
    zset::ZSetTable,
};

#[allow(clippy::large_enum_variant)]
enum Table {
    Set(SnapshotTable),
    Ordered(OrderedSetTable),
    Bag(BagTable),
    Cache(CacheTable, Option<u64>),
    Zset(ZSetTable),
    Typed(ShardedTable<u64, u64>),
}
#[derive(Clone, Copy, Debug)]
enum Phase {
    Insert,
    Read,
    Update,
    Verify,
    Delete,
}
impl Table {
    fn len(&self) -> usize {
        match self {
            Self::Set(t) => t.len(),
            Self::Ordered(t) => t.len(),
            Self::Bag(t) => t.len(),
            Self::Cache(t, _) => t.len(),
            Self::Zset(t) => t.len(),
            Self::Typed(t) => t.len(),
        }
    }
    fn apply(&self, phase: Phase, id: u64) {
        let key = id.to_be_bytes();
        let updated = !id;
        let value = if matches!(phase, Phase::Update | Phase::Verify | Phase::Delete) {
            updated
        } else {
            id
        };
        let bytes = value.to_be_bytes();
        match self {
            Self::Set(t) => match phase {
                Phase::Insert | Phase::Update => assert!(
                    t.put(Box::new(key), Box::new(bytes), Condition::Any)
                        .unwrap()
                ),
                Phase::Read | Phase::Verify => assert_eq!(&*t.get(&key).unwrap().bytes, &bytes),
                Phase::Delete => assert!(t.remove(&key, None)),
            },
            Self::Ordered(t) => match phase {
                Phase::Insert | Phase::Update => assert!(
                    t.put(Box::new(key), Box::new(bytes), Condition::Any)
                        .unwrap()
                ),
                Phase::Read | Phase::Verify => assert_eq!(&*t.get(&key).unwrap().bytes, &bytes),
                Phase::Delete => assert!(t.remove(&key, None)),
            },
            Self::Bag(t) => {
                let group = (id / 8).to_be_bytes();
                match phase {
                    Phase::Insert => assert!(t.insert(Box::new(group), Box::new(bytes)).unwrap()),
                    Phase::Read | Phase::Verify => assert!(t.contains(&group, &bytes)),
                    Phase::Update => {
                        assert_eq!(t.delete_object(&group, &key), 1);
                        assert!(t.insert(Box::new(group), Box::new(bytes)).unwrap());
                    }
                    Phase::Delete => assert_eq!(t.delete_object(&group, &bytes), 1),
                }
            }
            Self::Cache(t, ttl) => match phase {
                Phase::Insert | Phase::Update => {
                    let written = match ttl {
                        Some(ms) => t.put_ex(&key, &bytes, *ms),
                        None => t.put(&key, &bytes),
                    };
                    assert!(written.unwrap());
                }
                Phase::Read | Phase::Verify => assert_eq!(&*t.get(&key).unwrap(), &bytes),
                Phase::Delete => assert!(t.remove(&key)),
            },
            Self::Zset(t) => {
                let score = (id / 8) as f64;
                match phase {
                    Phase::Insert => assert!(t.zadd(&key, score).unwrap()),
                    Phase::Read => assert_eq!(t.zscore(&key), Some(score)),
                    Phase::Update => assert_eq!(t.zincrby(&key, 1.0).unwrap(), score + 1.0),
                    Phase::Verify => assert_eq!(t.zscore(&key), Some(score + 1.0)),
                    Phase::Delete => assert!(t.zrem(&key)),
                }
            }
            Self::Typed(t) => match phase {
                Phase::Insert => assert_eq!(t.insert(id, value).unwrap(), None),
                Phase::Update => assert_eq!(t.insert(id, value).unwrap(), Some(id)),
                Phase::Read | Phase::Verify => assert_eq!(t.get_cloned(&id), Some(value)),
                Phase::Delete => assert_eq!(t.remove(&id), Some(value)),
            },
        }
    }
}

fn rss() -> usize {
    support::Metrics::start().finish().2.unwrap_or(0)
}
fn main() {
    support::fail_fast();
    let name = std::env::args()
        .nth(1)
        .expect("set | ordered | bag | duplicate | cache | cache-plain | zset | typed");
    let n = usize::try_from(support::option("--count", 100_000)).expect("native count");
    let workers = support::option("--actors", 1) as usize;
    assert!(n > 0 && n <= usize::MAX / 64 && (1..=64).contains(&workers));
    let mut vm = Vm::new(workers, 16).unwrap();
    let table = Arc::new(match name.as_str() {
        "set" => Table::Set(SnapshotTable::new(32, n, 16 * n)),
        "ordered" => Table::Ordered(OrderedSetTable::new(n, 16 * n)),
        "bag" => Table::Bag(BagTable::new_bag(32, n, 16 * n)),
        "duplicate" => Table::Bag(BagTable::new_duplicate_bag(32, n, 16 * n)),
        "cache" => Table::Cache(CacheTable::new(32, n, 16 * n), Some(3_600_000)),
        "cache-plain" => Table::Cache(CacheTable::new(32, n, 16 * n), None),
        "zset" => Table::Zset(ZSetTable::new(n, 16 * n)),
        "typed" => Table::Typed(ShardedTable::new(32, n)),
        _ => panic!("unknown table"),
    });
    let (tx, rx) = mpsc::channel();
    let mut actors = Vec::new();
    for _ in 0..workers {
        let (table, tx) = (Arc::clone(&table), tx.clone());
        actors.push(
            vm.spawn(1, move |(phase, start, end): (Phase, usize, usize), _| {
                for id in start..end {
                    table.apply(phase, id as u64);
                }
                tx.send(()).unwrap();
                ActorDecision::Continue
            })
            .unwrap(),
        );
    }
    println!(
        "{{\"table\":\"{name}\",\"count\":{n},\"actors\":{workers},\"baseline_rss\":{}}}",
        rss()
    );
    for phase in [
        Phase::Insert,
        Phase::Read,
        Phase::Update,
        Phase::Verify,
        Phase::Delete,
    ] {
        let start = Instant::now();
        for (i, actor) in actors.iter().enumerate() {
            actor
                .try_send((phase, n * i / workers, n * (i + 1) / workers))
                .unwrap();
        }
        for _ in &actors {
            rx.recv_timeout(Duration::from_secs(600)).unwrap();
        }
        let seconds = start.elapsed().as_secs_f64();
        let expected = if matches!(phase, Phase::Delete) { 0 } else { n };
        assert_eq!(table.len(), expected);
        println!(
            "{{\"phase\":\"{phase:?}\",\"seconds\":{seconds:.6},\"mops\":{:.5},\"rss\":{}}}",
            n as f64 / seconds / 1e6,
            rss()
        );
    }
    vm.shutdown();
    drop(actors);
    drop(vm);
    drop(table);
    println!("{{\"phase\":\"Drop\",\"rss\":{}}}", rss());
}
