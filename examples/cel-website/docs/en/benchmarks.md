# Benchmarks and comparisons

Run the examples from the repository root. Rust measurement programs use Release builds. Erlang comparisons need `erl` and `erlc`.

## Benchmark driver

```sh
node tests/performance/run.cjs --quick
node tests/performance/run.cjs --suite language --with-native
node tests/performance/run.cjs --suite actors --suite network
node tests/performance/run.cjs --suite containers --suite tables --suite timers
node tests/performance/run.cjs --suite patterns
node tests/performance/run.cjs --suite all --with-native --output target/performance-full
```

Available suites include language, actors, network, containers, tables, timers, handlers, Shell, and patterns. Each run writes commands and statuses to `run.json` and retains each task's stdout and stderr. The full Linux x86-64 driver uses Node 22, Rust, clang, Erlang/OTP 29, Python 3, and PowerShell 7. Platform-specific scripts can also run independently.

## Pattern matching and function dispatch

The patterns suite compares Cel MIR, Cel Cranelift, and single-scheduler Erlang across 39 cases. It covers dense and sparse integer clauses, hits and misses including holes, guard results, strings, nested options, tuples, and list patterns. Each backend runs in three processes with two warmups and seven measured samples per process. Each sample executes 16384 iterations including input selection, dispatch, and checksum validation. Check `samples.jsonl`, `summary.csv`, and `ratios.csv` for raw values, time per operation, and within-round ratios.

## Single-node actors with many senders and one mailbox

```sh
python3 tests/performance/actor-hot-room.py --queue both --output target/room-bulk.jsonl
python3 tests/performance/actor-hot-room.py --ping --output target/room-ping.jsonl
python3 tests/performance/actor-hot-room.py --pace-chunk 1250 --output target/room-paced.jsonl
```

This Linux benchmark compares eight senders targeting one actor, with BEAM on-heap and off-heap variants. A successful run verifies all sender completion markers and the message total. It reports send time separately from completion throughput. The saturated probe waits for each reply before sending the next. The paced probe starts at its planned send time and records producer lateness. Use the raw sample count when interpreting P99. These runs measure local scalar sends. Remote RPC has its own fixtures.

## Web Observer

Use the [Observer lab](../../examples/observer-lab/README.md) for browser acceptance. The scale test reports actor-page and live Set-page P50/P99, including page contention.

```sh
cargo run --release --locked -p cel-eval --example observer_scale -- 10000 1000000
```

```powershell
cargo build --locked -p cel
node tests/performance/observer-browser.mjs target/debug/cel.exe "C:/Program Files/Google/Chrome/Application/chrome.exe"
```

The browser regression checks HTTP/WebSocket setup, nine tabs, sampling, actor details, table pagination, and pause. An optional count selects table size. Add `cli` after the count to test the CLI startup path.

## Shared tables and timers

```powershell
pwsh -NoProfile -File tests/performance/run-table-timer.ps1
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Tables -Full
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Timers -Full
```

Native table workloads exercise seven table types, up to ten million rows and one or eight workers. Managed actor workloads cover six table types and verify values and counts. Workloads also include hot Bag keys, cache and rank operations, timed registration, expiry floods, host callbacks, and cancellation. Full runs default to three trials. Results are under `artifacts/performance/` and include throughput, process working set, and samples. Each scenario runs in its own process.

### Language-level Set read breakdown

```powershell
./tests/performance/set-read-windows.ps1
./tests/performance/set-read-windows.ps1 -Confirm -Count 1000000 -Trials 1
```

The default uses 100k disjoint keys, one or eight actors, and three new processes per configuration. Separate empty-message round trip, encoding, lookup with prebuilt keys, and full read/decode at batches of 1, 8, and 64 rows. Check updates after timing. Use `-BaselineExe` to pair a compatible earlier binary with the current one. See the [archived breakdown](tables/history/2026-12-02/set-read.md).

### Comparison with Erlang/OTP ETS

```powershell
./tests/performance/ets-comparison-windows.ps1 -Counts 100000,1000000 -Actors 1,8 -ManagedCount 100000 -HotCount 20000 -Trials 3
./tests/performance/ets-comparison-windows.ps1 -OrderedAndActorSet -Counts 1000000,10000000 -ManagedCount 100000 -Trials 3
./tests/performance/ets-comparison-windows.ps1 -ActorSetOnly -ManagedCount 100000 -Actors 1,8 -Trials 5
```

Record native storage comparisons separately from `.cer` and Erlang actor workloads. The latter include VM, messaging, and encoding. The [OrderedSet and language actor retest](tables/history/2026-12-02/optimization.md) includes both and gives the measurement boundaries.

## Other performance suites

The suite also includes [handler JIT](handler-jit/README.md), distributed transport workloads, container updates, Shell workloads, and historical CRUD and backend runs. Keep warmup, payloads, worker counts, and the actual backend with each result. Use the Chinese source index for additional test entry paths and archived fixture names.

## Four-language benchmarks

```sh
node tests/performance/four-language/run.cjs --quick
node tests/performance/four-language/run.cjs --with-native
node tests/performance/four-language/run.cjs --list
node tests/performance/four-language/run.cjs --case indexed_update --case map_updates --seed 83
node tests/performance/four-language/run.cjs --case tcp_echo --samples 100 --output target/four-language-tcp
```

Compare the same fixtures and verify result checksums. Use `--group` to choose categories and `--baseline` to select a previous result directory. Keep native build, warm execution, and external startup costs distinct. Network cases have their own workload boundaries.

## Ordinary VM bytecode and call frames

The bytecode path handles scalar arithmetic, branches, ordinary calls, output, and supported aggregate operations. It uses typed register slots and can precheck up to 32 spans when budget allows. With tight budget, charge per span. Unsupported entries choose MIR before execution. Small struct vectors use 32-byte records and the runtime can reuse one released record buffer up to 64 KiB. Crossing into a public host value can require conversion.

`node tests/performance/four-language/vm-engines.cjs RESULT_DIR` alternates MIR, separate bytecode frames, continuous frames, and an Erlang comparison using the same kernel. It verifies actual bytecode execution and compares medians across 20 timed samples.

## Ordinary VM cancellation and deadlines

`cargo run --release --locked -p cel-eval --example vm_control_bench` compares control disabled, a never-set cancellation flag, and a far-future deadline. It warms each configuration twice, takes medians across nine rounds, and checks outputs and accounting. Cancellation tests signal a running loop from another thread and measure time until `E_CANCELLED` in 100 valid samples. Host primitives may have a different cancellation interval.

## Resident actor benchmarks

```powershell
pwsh -File tests/performance/hosted/run-windows.ps1 -SkipSync -Items 8192 -Calls 1024
./tests/performance/hosted/run-windows.ps1 -SchedulerBudgets 16 -NativeSliceBudgets 0,256,1024,16384
```

Measure a long-lived actor with one outstanding integer request at a time. Compare managed execution, signed resumable and synchronous native guests, and an Erlang process. Verify each reply and the signed version switch. Startup and compilation are outside the measured window. The mixed workload measures a short message while two computing actors occupy one worker. CSV files retain actual slice counts, rate, and P50/P95/P99.

## Collection regression benchmarks

The Windows [collection comparison script](collection-comparison-windows.ps1) measures operations on shared and uniquely owned collections. Retest with the same keys, values, and operation mix, and identify whether snapshot copies, iteration, or updates dominate the measured path.

## Million-actor scheduling and Erlang OTP comparison

The November 28, 2026 review invalidated earlier mismatched-width comparisons and corrected measurements affected by Windows clock granularity. The tools set BEAM width explicitly, record clock resolution, and report medians from repeated trials.

### Measurement rules

Match Cel `--workers N` with Erlang `+S N:N`. The archived Windows OTP clock resolution was 102400 ns, making sub-102.4 µs tails unresolvable on that side. Cel process RSS deltas and `erlang:memory(total)` have different scopes. Large binary payload throughput is a reference-transfer rate. A ref-indexed Cel mailbox and Erlang selective receive expose related semantics through different workloads.

### Reproduction commands

```powershell
cargo run --release --locked -p cel-eval --example p0_p2_bench -- --workers 4 --million 1000000
cargo run --release --locked -p cel-eval --example p1_bench -- --workers 4
cargo run --release --locked -p cel-eval --example actor_scale_bench -- --workers 4 --actors 100000
New-Item -ItemType Directory -Force target/erl-bench | Out-Null
erlc -o target/erl-bench tests/performance/erlang/p0_p2_compare.erl tests/performance/erlang/p1_compare.erl tests/performance/erlang/scale_compare.erl
erl -noshell +S 4:4 +P 2000000 -pa target/erl-bench -eval "p0_p2_compare:main()."
erl -noshell +S 4:4 -pa target/erl-bench -eval "p1_compare:main()."
erl -noshell +S 4:4 -pa target/erl-bench -eval "scale_compare:main()."
```

### Workloads covered

| Case | Measurement |
| --- | --- |
| P0-1 | Burst of 160000 internal sends from eight sender/receiver pairs |
| P0-2 | Create one million actors, measure memory, and wake 10000 at random |
| P0-3 | Receive by exact ref with 5000 unrelated messages queued |
| P1-1 | Short actor latency while eight computing actors saturate four workers |
| P1-2 | 64 and 256 KiB binary round trips between actors |
| P2-1 | Short actor latency during concurrent table-owner failures and reclamation |

### Historical Windows x86-64 baseline

Results are medians on a 32-logical-processor host. Cel used four workers and BEAM used `+S 4:4`, except for the explicitly matched eight-worker case.

| Metric | Cel | Erlang/OTP 29 |
| --- | ---: | ---: |
| Internal send burst, four workers | 4.96M messages/s | 24.80M messages/s |
| Internal send burst, eight workers | 8.10M messages/s | 15.78M messages/s |
| Create one million actors | 978.4 ms | 996.4 ms |
| Wake 10000 random actors | 9.92 ms | 13.62 ms |
| 64 KiB round trips | 160969/s | 5425347/s |
| 256 KiB round trips | 149712/s | 4882812/s |

The Cel process's resident set size increased by an average of **1,110.1 bytes per actor** when the benchmark created one million actors in one VM. The value divides the change in process RSS by the number of actors.

The build and workload matter. Keep clock-limited tail figures and the different memory metrics outside direct ratio conclusions.

### November 28 implementation changes

The restored direct-delivery path reused a frame with the message's options. Cache-line separation reduced producer/consumer contention, at the cost of a larger actor record. Inline options, compile-time direct-send binding, reusable nodes, and local FIFO scheduling removed allocation and routing work. Admission merges earlier direct deliveries into the ordinary FIFO where required by sender ordering. Direct local request/reply reduced the measured binary round trip from about 18–20 µs to 6.2–6.7 µs in the later run.

### Remaining gaps in the archived comparison

The archived report includes observations from multiple stages. The earlier 18 µs round trip describes the driver-mediated path that the later direct path improved. Scheduled sends and local request/reply still have measurable overhead relative to BEAM in these fixtures. Use a new matched-width run to establish current gaps, including clock, allocation, queueing, and wakeup costs.

## Extended cross-language suite (December 16, 2026)

Reproduce from the repository root:

```bash
cargo build --release -p cel-eval --example extended_bench
node tests/performance/extended/run.cjs --workers 4
```

Full-run medians (Linux x86-64, Release build, Erlang/OTP 29, 4 workers) after the Wave 1–4 runtime/JIT/table scalability overhaul, lazy COW `ScalarTable` promotion, and stateless actor JIT reply fast path:

| Kernel | N | Rust (ms) | Erlang/OTP 29 (ms) | Cel (ms) | Cel/Rust | Cel/Erlang |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `fp_matmul_hash` | 48 | 0.081 | 1.626 | 0.075 | 0.92x | 0.05x |
| `resp_parser` | 10000 | 0.463 | 3.276 | 0.537 | 1.16x | 0.16x |
| `large_map_cow_iter` | 8192 | 0.664 | 5.359 | 0.395 | 0.60x | 0.07x |
| `large_binary_chunk_concat` | 32768 | 0.443 | 4.280 | 0.519 | 1.17x | 0.12x |
| `codecs_zlib_roundtrip` | 200 | - | 1.646 | 0.573 | - | 0.35x |
| `codecs_crypto_sha256` | 2000 | - | 2.917 | 1.536 | - | 0.53x |
| `codecs_re_match` | 2000 | - | 6.345 | 1.492 | - | 0.24x |
| `codecs_json_parse` | 2000 | - | 1.564 | 1.001 | - | 0.64x |
| `actor_ring_1000` | 200000 | - | 84.849 | 64.876 | - | 0.76x |
| `actor_mesh_32` | 512000 | - | 182.623 | 126.263 | - | 0.69x |
| `cel_compile_all` | 8 | - | - | 8.059 | - | - |

All 10 cross-language kernels beat Erlang/OTP 29 (0.05x–0.76x Erlang), and all 4 Rust-compared kernels are within 0.60x–1.17x Rust (with both `fp_matmul_hash` and `large_map_cow_iter` faster than Rust).
