//! Shell long-session benchmark: measures cold load, reload, hot submit (with retained values
//! and function references), and Tab completion across 0, 10, and 65 loaded modules.
use std::fs;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use cel_eval::shell::{Config, Session};

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), stamp));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn percentile_us(samples: &[f64], pct: usize) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() * pct).div_ceil(100)).saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn emit(case: &str, modules: usize, first_us: f64, rest: &[f64]) {
    let p50 = if rest.is_empty() { first_us } else { percentile_us(rest, 50) };
    let p95 = if rest.is_empty() { first_us } else { percentile_us(rest, 95) };
    println!(
        "{{\"suite\":\"shell\",\"case\":\"{case}_m{modules}\",\"modules\":{modules},\"first_us\":{first_us:.2},\"p50_us\":{p50:.2},\"p95_us\":{p95:.2},\"samples\":{}}}",
        1 + rest.len()
    );
}

fn bench_module_count(count: usize, iters: usize) {
    let temp = TempDir::new("ucell_shell_bench");
    for i in 0..count {
        let name = format!("m{i:03}");
        let body = format!(
            "module {name}.\nexport [inc/1].\ninc(x: i64): i64 -> x + {}.\n",
            i + 1
        );
        fs::write(temp.0.join(format!("{name}.cer")), body).expect("write module");
    }

    let mut session = Session::new(Config {
        module_root: temp.0.clone(),
        schedulers: 1,
        ..Config::default()
    })
    .expect("create shell session");

    // 1. Cold load
    let mut load_samples = Vec::with_capacity(count);
    for i in 0..count {
        let name = format!("m{i:03}");
        let t0 = Instant::now();
        session.load_module(&name).expect("cold load module");
        load_samples.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    if !load_samples.is_empty() {
        emit("cold_load", count, load_samples[0], &load_samples[1..]);
    } else {
        emit("cold_load", 0, 0.0, &[]);
    }

    // 2. Reload all loaded modules
    if count > 0 {
        let mut reload_samples = Vec::with_capacity(iters.min(5));
        for _ in 0..iters.min(5) {
            let t0 = Instant::now();
            session.reload_modules().expect("reload modules");
            reload_samples.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        emit("reload", count, reload_samples[0], &reload_samples[1..]);
    }

    // 3. Retained value + function reference setup
    session.submit("base: i64 = 100.").expect("bind base");
    session
        .submit("add_pair(a: i64, b: i64): i64 -> a + b.")
        .expect("define add_pair");
    let expr = if count > 0 {
        let last = format!("m{:03}", count - 1);
        format!("add_pair(base, {last}:inc(1)).")
    } else {
        "add_pair(base, 1).".to_string()
    };
    let expected = if count > 0 {
        100 + 1 + (count as i64)
    } else {
        101
    };

    let mut submit_samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let exec = session.submit(&expr).expect("hot submit");
        let elapsed_us = t0.elapsed().as_secs_f64() * 1e6;
        let rendered = format!("{:?}", exec.outcome.reply);
        assert!(
            rendered.contains(&expected.to_string()),
            "unexpected shell submit result for {expr}: got {rendered}, expected {expected}"
        );
        submit_samples.push(elapsed_us);
    }
    emit("hot_submit", count, submit_samples[0], &submit_samples[1..]);

    // 4. Tab completion
    let prefix = if count > 0 { "m000:i" } else { "maps:h" };
    let expected_candidate = if count > 0 { "m000:inc" } else { "maps:has" };
    let mut comp_samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let cands = session.completion_candidates(prefix);
        let elapsed_us = t0.elapsed().as_secs_f64() * 1e6;
        assert!(
            cands.iter().any(|c| c == expected_candidate),
            "expected completion {expected_candidate} in {cands:?}"
        );
        comp_samples.push(elapsed_us);
    }
    emit("tab_complete", count, comp_samples[0], &comp_samples[1..]);
}

fn main() {
    let mut counts: Vec<usize> = vec![0, 10, 65];
    let mut iters: usize = 15;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quick" => {
                counts = vec![0, 5, 15];
                iters = 5;
            }
            "--counts" => {
                let raw = args.next().expect("--counts requires comma-separated ints");
                counts = raw.split(',').map(|s| s.parse().expect("valid count")).collect();
            }
            "--iters" => {
                iters = args.next().expect("--iters requires int").parse().expect("valid iters");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    for count in counts {
        bench_module_count(count, iters);
    }
    bench_stdlib_session(iters);
}

fn bench_stdlib_session(iters: usize) {
    let temp = TempDir::new("ucell_shell_stdlib_bench");
    let mut session = Session::new(Config {
        module_root: temp.0.clone(),
        schedulers: 1,
        ..Config::default()
    })
    .expect("create stdlib shell session");
    let std_mods = celc_project::standard_module_names();
    let mut loaded = 0usize;
    let t_load = Instant::now();
    for &name in std_mods {
        if session.load_module(name).is_ok() {
            loaded += 1;
        }
    }
    let load_us = t_load.elapsed().as_secs_f64() * 1e6;
    emit("stdlib_load_all", loaded, load_us, &[]);

    let mut submit_samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let exec = session.submit("20 + 22.").expect("stdlib hot submit");
        let elapsed_us = t0.elapsed().as_secs_f64() * 1e6;
        let rendered = format!("{:?}", exec.outcome.reply);
        assert!(rendered.contains("42"), "unexpected stdlib submit result: {rendered}");
        submit_samples.push(elapsed_us);
    }
    emit("stdlib_hot_submit", loaded, submit_samples[0], &submit_samples[1..]);
}
