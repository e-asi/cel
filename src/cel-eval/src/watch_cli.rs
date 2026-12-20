//! Lightweight file watcher (`cel watch [DIR] [--interval-ms N] [--once] [--json]`).
//!
//! Designed to run both interactively and as an isolated `std::port` child process
//! (line-framed NDJSON events on stdout) for hot-reload / incremental rebuild workflows.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "cel watch [DIR] [--interval-ms N] [--ext EXT] [--once] [--json]\n\
Watch directory for file modifications and emit line-delimited change events.\n\
  --interval-ms N  poll interval in ms (default 250, min 50)\n\
  --ext EXT        file extension filter (default cer)\n\
  --once           emit initial snapshot and exit (useful for tests/probes)\n\
  --json           emit NDJSON events (default on when stdout is piped)";

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    modified_ns: u128,
    len: u64,
}

fn scan_dir(root: &Path, ext: &str, out: &mut BTreeMap<String, FileStamp>) -> Result<(), String> {
    if root.is_file() {
        if let Ok(meta) = fs::metadata(root) {
            let modified_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            out.insert(
                root.to_string_lossy().replace('\\', "/"),
                FileStamp { modified_ns, len: meta.len() },
            );
        }
        return Ok(());
    }
    let entries = fs::read_dir(root)
        .map_err(|e| format!("cannot read watch directory {}: {e}", root.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(sym_meta) = fs::symlink_metadata(&p) else { continue; };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        if sym_meta.is_dir() {
            if matches!(name, "target" | ".git" | "vendor" | "node_modules" | "cbin" | "ebin") {
                continue;
            }
            scan_dir(&p, ext, out)?;
        } else if ext == "*" || p.extension().and_then(|e| e.to_str()) == Some(ext) {
            if let Ok(meta) = fs::metadata(&p) {
                let modified_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                out.insert(
                    p.to_string_lossy().replace('\\', "/"),
                    FileStamp { modified_ns, len: meta.len() },
                );
            }
        }
    }
    Ok(())
}

fn diff_snapshots(
    prev: &BTreeMap<String, FileStamp>,
    curr: &BTreeMap<String, FileStamp>,
) -> Vec<(&'static str, String)> {
    let mut events = Vec::new();
    for (path, stamp) in curr {
        match prev.get(path) {
            None => events.push(("created", path.clone())),
            Some(old) if old != stamp => events.push(("modified", path.clone())),
            _ => {}
        }
    }
    for path in prev.keys() {
        if !curr.contains_key(path) {
            events.push(("removed", path.clone()));
        }
    }
    events
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let mut dir = PathBuf::from(".");
    let mut interval_ms = 250u64;
    let mut ext = String::from("cer");
    let mut once = false;
    let mut json = true;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--once" => {
                once = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--interval-ms" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("--interval-ms requires an integer");
                    return 2;
                };
                let Ok(ms) = v.parse::<u64>() else {
                    eprintln!("invalid --interval-ms value: {v}");
                    return 2;
                };
                interval_ms = ms.max(50);
                i += 2;
            }
            "--ext" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("--ext requires an extension");
                    return 2;
                };
                ext = v.trim_start_matches('.').to_string();
                i += 2;
            }
            flag if flag.starts_with('-') => {
                eprintln!("unknown option: {flag}\n{USAGE}");
                return 2;
            }
            positional => {
                dir = PathBuf::from(positional);
                i += 1;
            }
        }
    }

    let mut prev = BTreeMap::new();
    if let Err(err) = scan_dir(&dir, &ext, &mut prev) {
        eprintln!("watch error: {err}");
        return 1;
    }

    let mut stdout = io::stdout().lock();
    if json {
        let _ = writeln!(
            stdout,
            "{{\"event\":\"ready\",\"files\":{},\"tsMs\":{}}}",
            prev.len(),
            now_ms()
        );
    } else {
        let _ = writeln!(stdout, "ready: watching {} file(s)", prev.len());
    }
    let _ = stdout.flush();

    if once {
        return 0;
    }

    loop {
        std::thread::sleep(Duration::from_millis(interval_ms));
        let mut curr = BTreeMap::new();
        if scan_dir(&dir, &ext, &mut curr).is_err() {
            continue;
        }
        let events = diff_snapshots(&prev, &curr);
        for (kind, path) in events {
            let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
            let line = if json {
                format!(
                    "{{\"event\":\"{kind}\",\"path\":\"{escaped}\",\"tsMs\":{}}}",
                    now_ms()
                )
            } else {
                format!("{kind} {path}")
            };
            if writeln!(stdout, "{line}").is_err() || stdout.flush().is_err() {
                return 0;
            }
        }
        prev = curr;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_snapshots_detects_create_modify_remove() {
        let mut a = BTreeMap::new();
        a.insert("src/a.cer".into(), FileStamp { modified_ns: 1, len: 10 });
        a.insert("src/b.cer".into(), FileStamp { modified_ns: 2, len: 20 });

        let mut b = BTreeMap::new();
        b.insert("src/a.cer".into(), FileStamp { modified_ns: 3, len: 12 });
        b.insert("src/c.cer".into(), FileStamp { modified_ns: 4, len: 30 });

        let ev = diff_snapshots(&a, &b);
        assert_eq!(
            ev,
            vec![
                ("modified", "src/a.cer".into()),
                ("created", "src/c.cer".into()),
                ("removed", "src/b.cer".into()),
            ]
        );
    }

    #[test]
    fn port_subsystem_enforces_allowlist_and_line_echo_round_trip() {
        let src = r#"
import port;
async main(): Result<Binary, String> ->
    args: Vec<String> = vec:new(),
    case await port:open_line("cat", args) of
        Ok(p) ->
            _ = await port:send(p, <<"hello-port">>),
            got = await port:recv_timeout(p, 3000),
            pid = await port:os_pid(p),
            _ = await port:close(p),
            case {got, pid} of
                {Ok(bytes), Ok(id)} when id > 0 -> Ok(bytes);
                {Err(e), _} -> Err(e);
                _ -> Err("bad pid")
            end;
        Err(e) -> Err(e)
    end.
"#;
        // 1. Default config (empty allowed_ports) must deny `cat`.
        let rt_denied = crate::Runtime {
            io: Some(cel_nested_vm::std_io::Config::default()),
            ..Default::default()
        };
        let exec_denied = crate::evaluate_with_runtime(
            src,
            crate::Mode::Program,
            crate::Options::default(),
            rt_denied,
        )
        .expect("eval denied");
        assert!(exec_denied.outcome.error.is_none());
        match exec_denied.outcome.reply {
            Some(celc_mir::sum_layout::Value::Err(inner)) => {
                let s = format!("{inner:?}");
                assert!(s.contains("denied"), "expected allowlist denial, got {s}");
            }
            other => panic!("expected Err(denied), got {other:?}"),
        }

        // 2. With allowed_ports = ["cat"], line-framed echo succeeds.
        let rt_ok = crate::Runtime {
            io: Some(cel_nested_vm::std_io::Config {
            allowed_ports: vec!["cat".into()],
            max_ports: 4,
            ..Default::default()
        }),
            ..Default::default()
        };
        let exec_ok = crate::evaluate_with_runtime(
            src,
            crate::Mode::Program,
            crate::Options::default(),
            rt_ok,
        )
        .expect("eval ok");
        assert!(exec_ok.outcome.error.is_none(), "runtime error: {:?}", exec_ok.outcome.error);
        match exec_ok.outcome.reply {
            Some(celc_mir::sum_layout::Value::Ok(inner)) => {
                assert_eq!(*inner, celc_mir::sum_layout::Value::bytes(b"hello-port".to_vec()));
            }
            other => panic!("expected Ok(\"hello-port\"), got {other:?}"),
        }
    }

    #[test]
    fn std_test_diff_stacktrace_and_property_helper_work() {
        let src = r#"
import test;
prop_id(x: i64): bool -> (x + 0) == x.
main(): Result<bool, String> ->
    case test:for_all_i64(42, 20, -100, 100, fn_ref(prop_id), "identity") of
        Ok(_) -> test:assert_eq_i64(7, 9, "mismatch");
        Err(e) -> Err(e)
    end.
"#;
        let exec = crate::evaluate(src, crate::Mode::Program, crate::Options::default()).expect("eval");
        assert!(exec.outcome.error.is_none(), "err: {:?}", exec.outcome.error);
        match exec.outcome.reply {
            Some(celc_mir::sum_layout::Value::Err(inner)) => {
                let celc_mir::sum_layout::Value::Text(msg) = inner.as_ref() else {
                    panic!("expected Err(Text), got {inner:?}");
                };
                assert!(msg.contains("expected: 9"), "missing expected diff: {msg}");
                assert!(msg.contains("actual:   7"), "missing actual diff: {msg}");
                assert!(msg.contains("stacktrace:"), "missing stacktrace: {msg}");
            }
            other => panic!("expected Err(diff+stacktrace), got {other:?}"),
        }
    }
}
