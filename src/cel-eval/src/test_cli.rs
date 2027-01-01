//! Project & standalone `.cer` test runner (`cel test [PATH] [--filter PAT] [--json]`).
//!
//! Discovers `*.cer` test files (in `tests/` or `*_test.cer`), extracts all
//! 0-arity `test_*` / `*_test` functions (falling back to `main`), executes
//! each test case in isolation, and reports pass/fail, duration, and backend.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{
    evaluate_with_runtime, Mode, Options,
    PreparedSyncProgram, Runtime,
};
use celc_mir::sum_layout::Value;
use celc_parser::{Item, MacroDefinitions, Type, TUPLE_TYPE};
use celc_project::config::ProjectConfig;
use celc_project::deps::ensure_deps;

const USAGE: &str = "usage: cel test [PATH] [--filter PATTERN] [--failed-only] [--coverage] [--warn-unused] [--allow-io] [--no-io] [--allow-env NAME] [--allow-port CMD] [--timeout-ms N] [--memory-bytes N] [--mailbox-capacity N] [--json]";

struct TestArgs {
    target: PathBuf,
    filter: Option<String>,
    failed_only: bool,
    coverage: bool,
    warn_unused: bool,
    json: bool,
    allow_io: bool,
    explicit_io: bool,
    exposed_env: std::collections::HashMap<String, String>,
    allowed_ports: Vec<String>,
    timeout_ms: Option<u64>,
    memory_bytes: Option<usize>,
    mailbox_capacity: Option<usize>,
}

#[derive(Default)]
struct FileDirectives {
    allow_io: Option<bool>,
    exposed_env: std::collections::HashMap<String, String>,
    allowed_ports: Vec<String>,
    timeout_ms: Option<u64>,
    memory_bytes: Option<usize>,
    mailbox_capacity: Option<usize>,
}

enum ParsedCli {
    Help,
    Run(TestArgs),
}

struct CaseResult {
    name: String,
    ok: bool,
    duration_ms: u64,
    backend: String,
    error: Option<String>,
}

pub fn run(args: &[String]) -> i32 {
    let json_flag = args.iter().any(|a| a == "--json");
    let parsed = match parse_args(args) {
        Ok(ParsedCli::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(ParsedCli::Run(parsed)) => parsed,
        Err(msg) => {
            if json_flag {
                println!(
                    "{{\"ok\":false,\"command\":\"test\",\"error\":\"{}\"}}",
                    escape_json(&msg)
                );
            } else {
                eprintln!("test error: {msg}");
            }
            return 1;
        }
    };
    run_suite(parsed)
}

fn parse_args(args: &[String]) -> Result<ParsedCli, String> {
    let mut target: Option<PathBuf> = None;
    let mut filter: Option<String> = None;
    let mut failed_only = false;
    let mut coverage = false;
    let mut warn_unused = false;
    let mut json = false;
    let mut allow_io = true;
    let mut explicit_io = false;
    let mut exposed_env = std::collections::HashMap::new();
    let mut allowed_ports = Vec::new();
    let mut timeout_ms = None;
    let mut memory_bytes = None;
    let mut mailbox_capacity = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                json = true;
                i += 1;
            }
            "--failed-only" => {
                failed_only = true;
                i += 1;
            }
            "--coverage" => {
                coverage = true;
                i += 1;
            }
            "--warn-unused" => {
                warn_unused = true;
                i += 1;
            }
            "--allow-io" => {
                allow_io = true;
                explicit_io = true;
                i += 1;
            }
            "--no-io" => {
                allow_io = false;
                explicit_io = true;
                i += 1;
            }
            "--allow-env" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or("--allow-env requires an environment variable name")?;
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err("invalid environment variable name".into());
                }
                if let Ok(val) = std::env::var(name) {
                    exposed_env.insert(name.clone(), val);
                }
                i += 1;
            }
            "--allow-port" => {
                i += 1;
                let cmd = args
                    .get(i)
                    .ok_or("--allow-port requires a command name")?;
                if cmd.is_empty() || cmd.contains('\0') {
                    return Err("invalid port command name".into());
                }
                allowed_ports.push(cmd.clone());
                i += 1;
            }
            "--filter" | "-f" => {
                i += 1;
                let pat = args.get(i).ok_or("--filter requires a pattern")?;
                filter = Some(pat.clone());
                i += 1;
            }
            "--timeout-ms" => {
                i += 1;
                let n = args
                    .get(i)
                    .ok_or("--timeout-ms requires an integer")?
                    .parse::<u64>()
                    .map_err(|_| "invalid --timeout-ms value")?;
                if n == 0 {
                    return Err("invalid --timeout-ms value".into());
                }
                timeout_ms = Some(n);
                i += 1;
            }
            "--memory-bytes" => {
                i += 1;
                let n = args
                    .get(i)
                    .ok_or("--memory-bytes requires an integer")?
                    .parse::<usize>()
                    .map_err(|_| "invalid --memory-bytes value")?;
                if n == 0 {
                    return Err("invalid --memory-bytes value".into());
                }
                memory_bytes = Some(n);
                i += 1;
            }
            "--mailbox-capacity" => {
                i += 1;
                let n = args
                    .get(i)
                    .ok_or("--mailbox-capacity requires an integer")?
                    .parse::<usize>()
                    .map_err(|_| "invalid --mailbox-capacity value")?;
                if n == 0 {
                    return Err("invalid --mailbox-capacity value".into());
                }
                mailbox_capacity = Some(n);
                i += 1;
            }
            "--help" | "-h" => {
                return Ok(ParsedCli::Help);
            }
            flag if flag.starts_with('-') => return Err(format!("unknown option: {flag}")),
            positional => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument: {positional}"));
                }
                target = Some(PathBuf::from(positional));
                i += 1;
            }
        }
    }
    Ok(ParsedCli::Run(TestArgs {
        target: target.unwrap_or_else(|| PathBuf::from(".")),
        filter,
        failed_only,
        coverage,
        warn_unused,
        json,
        allow_io,
        explicit_io,
        exposed_env,
        allowed_ports,
        timeout_ms,
        memory_bytes,
        mailbox_capacity,
    }))
}

fn failed_cache_path() -> PathBuf {
    std::env::temp_dir().join("cel_test_failed.cache")
}

fn load_failed_cache() -> std::collections::HashSet<String> {
    fs::read_to_string(failed_cache_path())
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn save_failed_cache(failed_names: &[String], full_run: bool) {
    let path = failed_cache_path();
    if failed_names.is_empty() {
        if full_run {
            let _ = fs::remove_file(path);
        }
    } else {
        let _ = fs::write(path, failed_names.join("\n") + "\n");
    }
}

/// Parses leading `//! test-args: ...` and `//! test-env: KEY=VAL` directives
/// embedded at the top of a `.cer` test file.
fn parse_file_directives(source: &str) -> Result<FileDirectives, String> {
    let mut directives = FileDirectives::default();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("//!") else {
            if trimmed.starts_with("//") {
                continue;
            }
            break;
        };
        let rest = rest.trim();
        if let Some(env_spec) = rest.strip_prefix("test-env:") {
            let env_spec = env_spec.trim();
            let Some((key, val)) = env_spec.split_once('=') else {
                return Err(format!("invalid test-env directive (expected KEY=VAL): {env_spec}"));
            };
            let key = key.trim();
            if key.is_empty() || key.contains([' ', '\t', '=', '\0']) {
                return Err(format!("invalid test-env variable name: {key}"));
            }
            directives.exposed_env.insert(key.to_string(), val.to_string());
        } else if let Some(args_spec) = rest.strip_prefix("test-args:") {
            let tokens: Vec<&str> = args_spec.split_whitespace().collect();
            let mut idx = 0usize;
            while idx < tokens.len() {
                match tokens[idx] {
                    "--allow-io" => {
                        directives.allow_io = Some(true);
                        idx += 1;
                    }
                    "--no-io" => {
                        directives.allow_io = Some(false);
                        idx += 1;
                    }
                    "--allow-env" => {
                        idx += 1;
                        let name = tokens
                            .get(idx)
                            .ok_or("test-args: --allow-env requires a variable name")?;
                        if name.is_empty() || name.contains(['=', '\0']) {
                            return Err(format!("test-args: invalid env name: {name}"));
                        }
                        if let Ok(val) = std::env::var(name) {
                            directives.exposed_env.insert((*name).to_string(), val);
                        }
                        idx += 1;
                    }
                    "--allow-port" => {
                        idx += 1;
                        let cmd = tokens
                            .get(idx)
                            .ok_or("test-args: --allow-port requires a command name")?;
                        if cmd.is_empty() || cmd.contains('\0') {
                            return Err(format!("test-args: invalid port command: {cmd}"));
                        }
                        directives.allowed_ports.push((*cmd).to_string());
                        idx += 1;
                    }
                    "--timeout-ms" => {
                        idx += 1;
                        let n = tokens
                            .get(idx)
                            .ok_or("test-args: --timeout-ms requires an integer")?
                            .parse::<u64>()
                            .map_err(|_| "test-args: invalid --timeout-ms value")?;
                        if n == 0 {
                            return Err("test-args: invalid --timeout-ms value".into());
                        }
                        directives.timeout_ms = Some(n);
                        idx += 1;
                    }
                    "--memory-bytes" => {
                        idx += 1;
                        let n = tokens
                            .get(idx)
                            .ok_or("test-args: --memory-bytes requires an integer")?
                            .parse::<usize>()
                            .map_err(|_| "test-args: invalid --memory-bytes value")?;
                        if n == 0 {
                            return Err("test-args: invalid --memory-bytes value".into());
                        }
                        directives.memory_bytes = Some(n);
                        idx += 1;
                    }
                    "--mailbox-capacity" => {
                        idx += 1;
                        let n = tokens
                            .get(idx)
                            .ok_or("test-args: --mailbox-capacity requires an integer")?
                            .parse::<usize>()
                            .map_err(|_| "test-args: invalid --mailbox-capacity value")?;
                        if n == 0 {
                            return Err("test-args: invalid --mailbox-capacity value".into());
                        }
                        directives.mailbox_capacity = Some(n);
                        idx += 1;
                    }
                    other => {
                        return Err(format!("test-args: unsupported option: {other}"));
                    }
                }
            }
        }
    }
    Ok(directives)
}

fn has_project_config(dir: &Path) -> bool {
    ["cel.config", "ucell.config", "rebar.config", "uMakefile", "Emakefile"]
        .iter()
        .any(|name| dir.join(name).is_file())
}

fn find_project_root(target: &Path) -> Option<PathBuf> {
    let start = if target.is_file() {
        target.parent()?
    } else {
        target
    };
    let mut cur = start.canonicalize().ok()?;
    for _ in 0..8 {
        if has_project_config(&cur) {
            return Some(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

fn load_project_modules(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let cfg = ProjectConfig::load(root)?;
    ensure_deps(&cfg)?;
    if !cfg.nifs.is_empty() {
        cel_nested_vm::nif::build_and_load_nifs(&cfg.root, &cfg.nifs, true)?;
    }
    let discovered = cfg.discover_modules()?;
    let mut sources = BTreeMap::new();
    for (name, path) in discovered {
        let src = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read module {name} at {}: {e}", path.display()))?;
        sources.insert(name, src);
    }
    Ok(sources)
}

/// Collect exported macros from project & dependency modules so test files
/// that invoke `?dep_mod:MACRO` parse cleanly during test discovery.
fn collect_project_macros(modules: &BTreeMap<String, String>) -> MacroDefinitions {
    let mut exported = MacroDefinitions::default();
    let mut parsed_names = std::collections::HashSet::new();
    for _ in 0..4 {
        let before = parsed_names.len();
        for (name, src) in modules {
            if parsed_names.contains(name) {
                continue;
            }
            if let Ok((_, mod_macros)) =
                celc_parser::parse_module_file_with_macros(src, Path::new(name), &exported)
            {
                exported.import_exported(name, &mod_macros);
                parsed_names.insert(name.clone());
            }
        }
        if parsed_names.len() == before {
            break;
        }
    }
    exported
}

fn discover_files(target: &Path) -> Result<Vec<PathBuf>, String> {
    if !target.exists() {
        return Err(format!("test path not found: {}", target.display()));
    }
    if target.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    let tests_sub = target.join("tests");
    let (scan_root, require_suffix) = if tests_sub.is_dir() && has_project_config(target) {
        (tests_sub, false)
    } else if target
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "tests" || n == "stdlib")
        || target.components().any(|c| c.as_os_str() == "tests")
    {
        (target.to_path_buf(), false)
    } else if tests_sub.is_dir() {
        (tests_sub, false)
    } else {
        (target.to_path_buf(), true)
    };

    let mut files = Vec::new();
    collect_cer_files(&scan_root, require_suffix, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_cer_files(dir: &Path, require_suffix: bool, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_type.is_dir() {
            if matches!(name, "target" | ".git" | "vendor" | "node_modules" | "cbin" | "ebin") {
                continue;
            }
            collect_cer_files(&path, require_suffix, out)?;
        } else if file_type.is_file()
            && name.ends_with(".cer")
            && (!require_suffix || name.ends_with("_test.cer"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn format_type(ty: &Type) -> String {
    if ty.name == TUPLE_TYPE {
        let parts: Vec<String> = ty.arguments.iter().map(format_type).collect();
        return format!("{{{}}}", parts.join(", "));
    }
    if ty.arguments.is_empty() {
        ty.name.clone()
    } else {
        let args: Vec<String> = ty.arguments.iter().map(format_type).collect();
        format!("{}<{}>", ty.name, args.join(", "))
    }
}

fn is_test_fn_name(name: &str) -> bool {
    name.starts_with("test_") || name.ends_with("_test")
}

fn emit_test_file_unused_warnings(files: &[PathBuf], project_macros: &MacroDefinitions) {
    for p in files {
        if let Ok(source) = fs::read_to_string(p) {
            if let Ok((ast, _)) = celc_parser::parse_module_file_with_macros(&source, p, project_macros) {
                for w in celc_hir::check_unused_vars(&ast) {
                    match w.location {
                        Some(loc) => eprintln!("{}:{}:{}: warning[{}]: {}", p.display(), loc.line, loc.column, w.code, w.message),
                        None => eprintln!("{}: warning[{}]: {}", p.display(), w.code, w.message),
                    }
                }
            }
        }
    }
}

fn run_suite(args: TestArgs) -> i32 {
    let started = Instant::now();
    let files = match discover_files(&args.target) {
        Ok(f) => f,
        Err(msg) => {
            if args.json {
                println!(
                    "{{\"ok\":false,\"command\":\"test\",\"error\":\"{}\"}}",
                    escape_json(&msg)
                );
            } else {
                eprintln!("test error: {msg}");
            }
            return 1;
        }
    };

    let project_modules = match find_project_root(&args.target) {
        Some(root) => match load_project_modules(&root) {
            Ok(mods) => Some(mods),
            Err(msg) => {
                if args.json {
                    println!(
                        "{{\"ok\":false,\"command\":\"test\",\"error\":\"{}\"}}",
                        escape_json(&msg)
                    );
                } else {
                    eprintln!("test error: {msg}");
                }
                return 1;
            }
        },
        None => None,
    };
    let project_macros = project_modules
        .as_ref()
        .map(collect_project_macros)
        .unwrap_or_default();
    if args.warn_unused {
        emit_test_file_unused_warnings(&files, &project_macros);
    }

    let base_options = Options::default();
    let failed_filter: Option<std::collections::HashSet<String>> = if args.failed_only {
        Some(load_failed_cache())
    } else {
        None
    };

    // Run independent test files in parallel while sharing parsed AST cache across files.
    let parse_cache = std::sync::Mutex::new(celc_project::ParsedModuleCache::default());
    let per_file: Vec<(Vec<CaseResult>, usize, usize)> = std::thread::scope(|scope| {
        let workers = std::thread::available_parallelism().map_or(1, usize::from);
        let chunk_size = files.len().div_ceil(workers).max(1);
        let handles: Vec<_> = files.chunks(chunk_size).map(|chunk| {
            scope.spawn(|| chunk.iter().map(|file| run_test_file(
                file, project_modules.as_ref(), &project_macros, args.filter.as_deref(),
                failed_filter.as_ref(), &base_options, &args, &parse_cache,
            )).collect::<Vec<_>>())
        }).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });

    let mut results: Vec<CaseResult> = Vec::new();
    let mut filtered_out: usize = 0;
    let mut total_functions: usize = 0;
    for (file_results, file_filtered, file_fns) in per_file {
        results.extend(file_results);
        filtered_out += file_filtered;
        total_functions += file_fns;
    }

    let passed = results.iter().filter(|r| r.ok).count();
    let failed = results.len() - passed;
    let failed_names: Vec<String> = results.iter().filter(|r| !r.ok).map(|r| r.name.clone()).collect();
    save_failed_cache(&failed_names, args.filter.is_none() && !args.failed_only);
    let total_ms = started.elapsed().as_millis() as u64;

    if args.json {
        print!(
            "{{\"ok\":{},\"command\":\"test\",\"files\":{},\"passed\":{},\"failed\":{},\"filtered\":{},\"durationMs\":{}",
            if failed == 0 { "true" } else { "false" },
            files.len(),
            passed,
            failed,
            filtered_out,
            total_ms
        );
        if args.coverage {
            let executed = results.len();
            let pct = if executed == 0 { 100.0 } else { (passed as f64 * 100.0) / (executed as f64) };
            print!(
                ",\"coverage\":{{\"files\":{},\"functionsTotal\":{},\"testsExecuted\":{},\"testsPassed\":{},\"passRatePct\":{:.1}}}",
                files.len(),
                total_functions,
                executed,
                passed,
                pct
            );
        }
        print!(",\"tests\":[");
        for (idx, r) in results.iter().enumerate() {
            if idx > 0 {
                print!(",");
            }
            print!(
                "{{\"name\":\"{}\",\"ok\":{},\"durationMs\":{},\"backend\":\"{}\"",
                escape_json(&r.name),
                if r.ok { "true" } else { "false" },
                r.duration_ms,
                escape_json(&r.backend)
            );
            if let Some(ref err) = r.error {
                print!(",\"error\":\"{}\"", escape_json(err));
            }
            print!("}}");
        }
        println!("]}}");
    } else {
        println!("running {} tests across {} files", results.len(), files.len());
        for r in &results {
            let tag = if r.ok { "PASS" } else { "FAIL" };
            let bk = if r.backend.is_empty() {
                String::new()
            } else {
                format!(", {}", r.backend)
            };
            println!("  {tag} {} ({} ms{bk})", r.name, r.duration_ms);
            if let Some(ref err) = r.error {
                for (line_idx, line) in err.lines().enumerate() {
                    if line_idx == 0 {
                        println!("       -> {line}");
                    } else {
                        println!("          {line}");
                    }
                }
            }
        }
        let status = if failed == 0 { "ok" } else { "FAILED" };
        println!(
            "\ntest result: {status}. {passed} passed; {failed} failed; {filtered_out} filtered out; finished in {total_ms} ms"
        );
        if args.coverage {
            let executed = results.len();
            let pct = if executed == 0 { 100.0 } else { (passed as f64 * 100.0) / (executed as f64) };
            println!(
                "coverage summary: {} files, {} functions discovered, {}/{} tests passed ({:.1}%)",
                files.len(),
                total_functions,
                passed,
                executed,
                pct
            );
        }
    }

    if failed == 0 { 0 } else { 1 }
}

#[allow(clippy::too_many_arguments)]
fn run_test_file(
    file: &Path,
    project_modules: Option<&BTreeMap<String, String>>,
    project_macros: &MacroDefinitions,
    filter: Option<&str>,
    failed_filter: Option<&std::collections::HashSet<String>>,
    base_options: &Options,
    cli: &TestArgs,
    parse_cache: &std::sync::Mutex<celc_project::ParsedModuleCache>,
) -> (Vec<CaseResult>, usize, usize) {
    let mut results = Vec::new();
    let mut filtered_out = 0usize;
    let display_file = file.to_string_lossy().replace('\\', "/");
    let source = match fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => {
            results.push(CaseResult {
                name: display_file,
                ok: false,
                duration_ms: 0,
                backend: String::new(),
                error: Some(format!("failed to read file: {e}")),
            });
            return (results, 0, 0);
        }
    };

    let directives = match parse_file_directives(&source) {
        Ok(d) => d,
        Err(msg) => {
            results.push(CaseResult {
                name: display_file,
                ok: false,
                duration_ms: 0,
                backend: String::new(),
                error: Some(format!("directive error: {msg}")),
            });
            return (results, 0, 0);
        }
    };

    let effective_allow_io = if cli.explicit_io {
        cli.allow_io
    } else {
        directives.allow_io.unwrap_or(cli.allow_io)
    };
    let effective_timeout = Duration::from_millis(
        cli.timeout_ms.or(directives.timeout_ms).unwrap_or(30_000),
    );
    let effective_memory_bytes = cli.memory_bytes.or(directives.memory_bytes);
    let effective_mailbox_capacity = cli.mailbox_capacity.or(directives.mailbox_capacity);
    let mut effective_env = directives.exposed_env;
    for (k, v) in &cli.exposed_env {
        effective_env.insert(k.clone(), v.clone());
    }
    let mut effective_ports = directives.allowed_ports;
    for p in &cli.allowed_ports {
        if !effective_ports.contains(p) {
            effective_ports.push(p.clone());
        }
    }

    let parsed = match celc_parser::parse_module_file_with_macros(&source, file, project_macros) {
        Ok((p, _)) => p,
        Err(diags) => {
            let msg = diags
                .into_iter()
                .map(|d| d.message)
                .collect::<Vec<_>>()
                .join("; ");
            results.push(CaseResult {
                name: display_file,
                ok: false,
                duration_ms: 0,
                backend: String::new(),
                error: Some(format!("parse error: {msg}")),
            });
            return (results, 0, 0);
        }
    };

    let test_module_name = parsed.module.clone().unwrap_or_else(|| {
        file.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("__cel_test_entry")
            .replace('-', "_")
    });

    let mut test_fns: Vec<(String, Option<Type>, bool)> = Vec::new();
    let mut has_main = false;
    let mut total_fn_count = 0usize;
    let has_actors = parsed
        .items
        .iter()
        .any(|item| matches!(item, Item::Actor(_)));
    for item in &parsed.items {
        if let Item::Function(f) = item {
            total_fn_count += 1;
            if f.name == "main" && f.params.is_empty() {
                has_main = true;
            } else if f.params.is_empty() && is_test_fn_name(&f.name) {
                test_fns.push((f.name.clone(), f.output.clone(), f.is_async));
            }
        }
    }

    if test_fns.is_empty() {
        if has_main {
            test_fns.push(("main".into(), None, false));
        } else {
            return (results, 0, total_fn_count);
        }
    }

    let selected: Vec<_> = test_fns
        .into_iter()
        .filter(|(fn_name, _, _)| {
            let full_name = format!("{display_file}::{fn_name}");
            if let Some(pat) = filter {
                if !full_name.contains(pat) {
                    filtered_out += 1;
                    return false;
                }
            }
            if let Some(failed_set) = failed_filter {
                if !failed_set.contains(&full_name) {
                    filtered_out += 1;
                    return false;
                }
            }
            true
        })
        .collect();
    if selected.is_empty() {
        return (results, filtered_out, total_fn_count);
    }

    let make_case_runtime = || {
        let mut runtime = Runtime::default();
        if let Some(cap) = effective_mailbox_capacity {
            runtime.mailbox_capacity = cap;
        }
        if effective_allow_io {
            runtime.io = Some(cel_nested_vm::std_io::Config {
                environment: effective_env.clone(),
                allowed_ports: effective_ports.clone(),
                ..Default::default()
            });
        }
        runtime
    };

    // Fast path 1: compile pure synchronous test files ONCE and invoke every test_*
    // entry directly on the shared Program (avoids re-parsing/re-linking stdlib).
    let shared_sync = if !has_actors
        && effective_env.is_empty()
        && effective_ports.is_empty()
        && effective_mailbox_capacity.is_none()
        && selected.iter().all(|(_, _, is_async)| !*is_async)
    {
        let compile_res = if let Some(mods) = project_modules {
            let mut linked = mods.clone();
            let entry_src = if has_main {
                source.clone()
            } else {
                format!("{source}\n\nmain(): void -> begin end.\n")
            };
            linked.insert(test_module_name.clone(), entry_src);
            let mut guard = parse_cache.lock().unwrap();
            PreparedSyncProgram::compile_in_memory_cached(&linked, &test_module_name, &mut guard)
        } else {
            PreparedSyncProgram::compile_standalone(&source, &display_file)
        };
        compile_res.ok().flatten()
    } else {
        None
    };

    // Fast path 2: for multi-test Actor/async files, link ONCE and compile shared
    // Actor Catalog / Proc stackless JIT table ONCE across all test_* entries while
    // executing each test_* on its own fresh isolated VM / Runtime.
    let shared_managed = if shared_sync.is_none() && selected.len() >= 2 {
        let entry_names: Vec<String> = selected.iter().map(|(n, _, _)| n.clone()).collect();
        let template_rt = make_case_runtime();
        if let Some(mods) = project_modules {
            let mut linked_map = mods.clone();
            let entry_src = if has_main {
                source.clone()
            } else {
                format!("{source}\n\nmain(): void -> begin end.\n")
            };
            linked_map.insert(test_module_name.clone(), entry_src);
            let linked_arc = std::sync::Arc::new(linked_map);
            let load_res = {
                let mut guard = parse_cache.lock().unwrap();
                celc_project::load_memory_image_cached(&linked_arc, &test_module_name, false, &mut guard)
            };
            if let Ok((linked_ast, mod_names)) = load_res {
                crate::asynchronous::compile_managed_test_entries(linked_ast, &entry_names, &template_rt)
                    .ok()
                    .map(|suite| (suite, Some(linked_arc), mod_names))
            } else {
                None
            }
        } else if let Ok(raw_ast) = crate::parse_checked_program(&source, &display_file) {
            let link_res = template_rt
                .code_path
                .directories(template_rt.code_root.as_deref())
                .and_then(|paths| celc_project::link_code_image(raw_ast, paths));
            if let Ok((linked_ast, mod_names)) = link_res {
                crate::asynchronous::compile_managed_test_entries(linked_ast, &entry_names, &template_rt)
                    .ok()
                    .map(|suite| (suite, None, mod_names))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    for (fn_name, output_ty, is_async) in selected {
        let full_name = format!("{display_file}::{fn_name}");
        let mut opts = base_options.clone();
        if let Some(m) = effective_memory_bytes {
            opts.max_memory_bytes = m;
        }
        opts.deadline = Some(Instant::now() + effective_timeout);

        let t0 = Instant::now();
        let outcome = if let Some(ref prepared) = shared_sync {
            prepared.run_entry(&fn_name, opts)
        } else if let Some((compiled, pkg_mods, code_mods)) = shared_managed
            .as_ref()
            .and_then(|(suite, pkg, cm)| suite.get(&fn_name).map(|c| (c, pkg, cm)))
        {
            let mut runtime = make_case_runtime();
            runtime.package_modules = pkg_mods.clone();
            runtime.code_modules = code_mods.clone().into();
            crate::asynchronous::execute_compiled_managed(compiled, opts, runtime)
        } else {
            let runtime = make_case_runtime();
            if has_main && fn_name != "main" {
                if let Some(mods) = project_modules {
                    let mut linked = mods.clone();
                    linked.insert(test_module_name.clone(), source.clone());
                    crate::evaluate_in_memory_entry_with_runtime(&linked, &test_module_name, &fn_name, opts, runtime)
                } else {
                    crate::evaluate_entry_with_runtime(&source, &fn_name, opts, runtime)
                }
            } else {
                let case_source = if fn_name == "main" {
                    source.clone()
                } else {
                    let ret_sig = output_ty
                        .as_ref()
                        .map(format_type)
                        .unwrap_or_else(|| "void".into());
                    let call_expr = if is_async {
                        format!("await {fn_name}()")
                    } else {
                        format!("{fn_name}()")
                    };
                    let async_kw = if is_async { "async " } else { "" };
                    format!("{source}\n\n{async_kw}main(): {ret_sig} -> {call_expr}.\n")
                };
                if let Some(mods) = project_modules {
                    let mut linked = mods.clone();
                    linked.insert(test_module_name.clone(), case_source);
                    crate::evaluate_in_memory_project_cached(&linked, &test_module_name, opts, runtime, parse_cache)
                } else {
                    evaluate_with_runtime(&case_source, Mode::Program, opts, runtime)
                }
            }
        };
        let elapsed_ms = t0.elapsed().as_millis() as u64;

        match outcome {
            Err(diags) => {
                let msg = diags
                    .into_iter()
                    .map(|d| format!("[{}] {}", d.code, d.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                results.push(CaseResult {
                    name: full_name,
                    ok: false,
                    duration_ms: elapsed_ms,
                    backend: String::new(),
                    error: Some(msg),
                });
            }
            Ok(exec) => {
                let backend = exec.outcome.stats.backend.to_string();
                if let Some(err) = exec.outcome.error {
                    results.push(CaseResult {
                        name: full_name,
                        ok: false,
                        duration_ms: elapsed_ms,
                        backend,
                        error: Some(err.to_string()),
                    });
                } else {
                    let fail_reason = match &exec.outcome.reply {
                        Some(Value::Bool(false)) => Some("test returned false".into()),
                        Some(Value::Err(inner)) => match inner.as_ref() {
                            Value::Text(msg) => Some(msg.clone()),
                            other => Some(format!("test returned Err({other:?})")),
                        },
                        Some(Value::Ok(inner))
                            if matches!(inner.as_ref(), Value::Bool(false)) =>
                        {
                            Some("test returned Ok(false)".into())
                        }
                        _ => None,
                    };
                    results.push(CaseResult {
                        name: full_name,
                        ok: fail_reason.is_none(),
                        duration_ms: elapsed_ms,
                        backend,
                        error: fail_reason,
                    });
                }
            }
        }
    }
    (results, filtered_out, total_fn_count)
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cel_test_links_project_src_deps_and_cross_module_macros() {
        let base = std::env::temp_dir().join(format!(
            "cel_test_cli_proj_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dep_src = base.join("helper_dep").join("src");
        let app_root = base.join("my_app");
        let app_src = app_root.join("src").join("sub");
        let app_tests = app_root.join("tests");
        fs::create_dir_all(&dep_src).unwrap();
        fs::create_dir_all(&app_src).unwrap();
        fs::create_dir_all(&app_tests).unwrap();

        fs::write(
            dep_src.join("helper_dep.cer"),
            r#"module helper_dep.
export [add_ten/1, ?BASE, ?DOUBLE/1].
-define(BASE, 5).
-define(DOUBLE(X), ((X) * 2)).

add_ten(x: i64): i64 -> x + 10.
"#,
        )
        .unwrap();

        fs::write(
            app_root.join("ucell.config"),
            r#"{app, my_app}.
{vsn, "0.1.0"}.
{entry, main}.
{src_dirs, ["src"]}.
{deps, [
  {helper_dep, {path, "../helper_dep"}}
]}.
"#,
        )
        .unwrap();

        fs::write(
            app_src.join("app_math.cer"),
            r#"module app_math.
export [compute/1].

compute(n: i64): i64 ->
    helper_dep:add_ten(?helper_dep::DOUBLE(n)) + ?helper_dep::BASE.
"#,
        )
        .unwrap();

        fs::write(
            app_tests.join("app_math_test.cer"),
            r#"module app_math_test.

test_project_and_dep_macros(): bool ->
    // compute(3) = (3*2 + 10) + 5 = 21; ?DOUBLE(21) = 42; lists:sum([1,2,3]) = 6
    v = app_math:compute(3),
    v == 21
        andalso ?helper_dep::DOUBLE(v) == 42
        andalso lists:sum(lists:seq(1, 3)) == 6.
"#,
        )
        .unwrap();

        let code = run(&[app_root.to_string_lossy().into_owned(), "--json".into()]);
        let _ = fs::remove_dir_all(&base);
        assert_eq!(code, 0, "cel test should pass with project src + local dep + cross-module macros");
    }

    #[test]
    fn cel_test_allow_io_handles_file_with_existing_main() {
        let base = std::env::temp_dir().join(format!("ucell_test_allow_io_main_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let sync_file = base.join("sync_with_main_test.cer");
        fs::write(
            &sync_file,
            r#"
main(): i64 -> 1.

test_sync_alongside_main(): bool ->
    2 + 2 == 4.
"#,
        )
        .unwrap();
        let sync_code = run(&["--allow-io".into(), sync_file.to_string_lossy().into_owned()]);

        let async_file = base.join("async_with_main_test.cer");
        fs::write(
            &async_file,
            r#"
async main(): i64 ->
    await std::time::sleep_ms(0),
    1.

async test_async_alongside_main(): bool ->
    await std::time::sleep_ms(0),
    true.
"#,
        )
        .unwrap();
        let async_code = run(&["--allow-io".into(), async_file.to_string_lossy().into_owned()]);

        let _ = fs::remove_dir_all(&base);
        assert_eq!(sync_code, 0, "cel test --allow-io on sync file with main must not generate duplicate main");
        assert_eq!(async_code, 0, "cel test --allow-io on async file with main must not generate duplicate main");
    }

    #[test]
    fn standalone_library_compile_rejects_return_type_error() {
        let base = std::env::temp_dir().join(format!("ucell_standalone_lib_typeerr_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            base.join("ucell.config"),
            r#"{app, badlib}.
{vsn, "0.1.0"}.
{entry, main}.
{src_dirs, ["src"]}.
{deps, []}.
"#,
        )
        .unwrap();
        fs::write(
            src_dir.join("badlib.cer"),
            r#"module badlib.
export [broken/0].

broken(): i64 -> "not an integer".
"#,
        )
        .unwrap();
        let cfg = celc_project::config::ProjectConfig::load(&base).unwrap();
        let res = celc_project::bundle::compile_with_options(
            &cfg,
            &celc_project::bundle::CompileOptions::default(),
            crate::check_linked_jit,
        );
        let _ = fs::remove_dir_all(&base);
        assert!(res.is_err(), "standalone library with return type error must fail cel compile");
    }

    #[test]
    fn inline_local_actor_call_preserves_yielded_frame_without_duplicate_execution() {
        let source = r#"
actor Worker {
    state { count: i64 = 0 }

    BumpAndSpin(steps: i64): i64 ->
        print("once:"),
        state.count = state.count + 1,
        i: i64 = 0,
        acc: i64 = 0,
        while i < steps {
            acc = acc + 1,
            i = i + 1
        },
        return state.count * 10000 + acc
    .

    GetCount(): i64 ->
        return state.count
    .
}

actor Caller {
    state { total: i64 = 0 }

    async Run(w: ActorRef<Worker>): i64 ->
        r = await call(w, Worker::BumpAndSpin(400)),
        c = await call(w, Worker::GetCount()),
        state.total = r + c,
        return state.total
    .
}

async main(): i64 ->
    w: ActorRef<Worker> = await spawn(Worker),
    caller: ActorRef<Caller> = await spawn(Caller),
    return await call(caller, Caller::Run(w))
.
"#;
        let exec = crate::evaluate(source, Mode::Program, Options::default()).unwrap();
        assert_eq!(exec.outcome.error, None);
        assert_eq!(exec.outcome.reply, Some(celc_mir::sum_layout::Value::I64(10401)));
        assert_eq!(
            exec.outcome.output,
            b"once:",
            "yielded inline call frame must resume once without re-executing handler side effects"
        );
    }

    #[test]
    fn run_check_validates_standalone_sync_and_managed_libraries() {
        let check_rt = crate::Runtime {
            check_only: true,
            ..Default::default()
        };
        let valid_sync = "module math_lib. add(a: i64, b: i64): i64 -> return a + b .";
        let ok = crate::evaluate_with_runtime(valid_sync, Mode::Program, Options::default(), check_rt.clone()).unwrap();
        assert!(ok.checked_only);
        assert_eq!(ok.outcome.error, None);

        let broken_sync = "module broken_lib. bad(): i64 -> return false .";
        let Err(err) = crate::evaluate_with_runtime(broken_sync, Mode::Program, Options::default(), check_rt.clone()) else { panic!("expected typecheck error"); };
        assert!(!err.is_empty(), "expected typecheck diagnostics for broken library");

        let valid_actor = "module worker_lib. actor Counter { state { n: i64 = 0 } Inc(d: i64): i64 -> state.n = state.n + d, return state.n . }";
        let ok_actor = crate::evaluate_with_runtime(valid_actor, Mode::Program, Options::default(), check_rt.clone()).unwrap();
        assert!(ok_actor.checked_only);

        let broken_actor = "module broken_actor. actor Counter { state { n: i64 = 0 } Bad(): i64 -> return false . }";
        assert!(crate::evaluate_with_runtime(broken_actor, Mode::Program, Options::default(), check_rt).is_err());
    }

    #[test]
    fn incremental_project_check_caches_clean_modules_and_invalidates_dependents() {
        let dir = std::env::temp_dir().join(format!("cel-inc-check-{}", std::process::id()));
        let src = dir.join("src");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("math.cer"), "module math. val(): i64 -> return 10 .").unwrap();
        std::fs::write(src.join("app.cer"), "module app. import math. main(): i64 -> return math:val() + 1 .").unwrap();
        std::fs::write(src.join("util.cer"), "module util. id(x: i64): i64 -> return x .").unwrap();

        let cfg = celc_project::config::ProjectConfig::default_for(&dir);
        // Run 1: cold cache checks all 3 modules.
        let r1 = celc_project::bundle::check_project_incremental(&cfg, false, crate::check_linked_jit).unwrap();
        assert_eq!((r1.total, r1.checked, r1.cached), (3, 3, 0));
        assert!(r1.diagnostics.is_empty(), "{:?}", r1.diagnostics);

        // Run 2: warm cache skips all 3 modules.
        let r2 = celc_project::bundle::check_project_incremental(&cfg, false, crate::check_linked_jit).unwrap();
        assert_eq!((r2.total, r2.checked, r2.cached), (3, 0, 3));
        assert!(r2.diagnostics.is_empty());

        // Change math.cer return type to bool -> invalidates math & app, keeps util cached!
        std::fs::write(src.join("math.cer"), "module math. val(): bool -> return true .").unwrap();
        let r3 = celc_project::bundle::check_project_incremental(&cfg, false, crate::check_linked_jit).unwrap();
        assert_eq!((r3.total, r3.checked, r3.cached), (3, 2, 1));
        assert_eq!(r3.diagnostics.len(), 1, "{:?}", r3.diagnostics);
        assert_eq!(r3.diagnostics[0].module, "app");

        // Fix math.cer -> util stays cached, math & app re-check cleanly.
        std::fs::write(src.join("math.cer"), "module math. val(): i64 -> return 20 .").unwrap();
        let r4 = celc_project::bundle::check_project_incremental(&cfg, false, crate::check_linked_jit).unwrap();
        assert_eq!((r4.total, r4.checked, r4.cached), (3, 2, 1));
        assert!(r4.diagnostics.is_empty(), "{:?}", r4.diagnostics);

        // CLI `cel check` succeeds on both project dir and standalone library file.
        assert_eq!(crate::cli::build_cli::run("check", &[dir.to_string_lossy().into_owned()]), 0);
        assert_eq!(crate::cli::build_cli::run("check", &[src.join("util.cer").to_string_lossy().into_owned()]), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cel_test_help_exits_zero_and_parses_mailbox_capacity_and_directives() {
        assert_eq!(run(&["--help".into()]), 0);
        assert_eq!(run(&["-h".into()]), 0);
        assert!(USAGE.contains("--no-io"));
        assert!(USAGE.contains("--mailbox-capacity"));

        let ParsedCli::Run(parsed) = parse_args(&[
            "tests/stdlib".into(),
            "--mailbox-capacity".into(),
            "2".into(),
            "--memory-bytes".into(),
            "262144".into(),
            "--no-io".into(),
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(parsed.mailbox_capacity, Some(2));
        assert_eq!(parsed.memory_bytes, Some(262144));
        assert!(!parsed.allow_io);
        assert!(parsed.explicit_io);

        let dir = parse_file_directives(
            "// header comment\n//! test-args: --mailbox-capacity 2 --memory-bytes 262144\n//! test-env: CEL_LOG_LEVEL=warn\nmain(): i64 -> 0.\n",
        )
        .unwrap();
        assert_eq!(dir.mailbox_capacity, Some(2));
        assert_eq!(dir.memory_bytes, Some(262144));
        assert_eq!(dir.exposed_env.get("CEL_LOG_LEVEL").map(String::as_str), Some("warn"));
    }

    #[test]
    fn hir_type_diagnostics_report_nonzero_byte_spans_and_arrow_body_lines() {
        let check_rt = Runtime {
            check_only: true,
            ..Default::default()
        };

        // 1. Multi-line Rust-style function: TypeMismatch on line 4 (`return x + y;`)
        let src_add = "main(): i64 ->\n    x: i64 = 1,\n    y: String = \"a\",\n    return x + y\n.\n";
        let Err(diags) = crate::evaluate_with_runtime(src_add, Mode::Program, Options::default(), check_rt.clone()) else {
            panic!("expected TypeMismatch");
        };
        let loc = diags[0].location.as_ref().expect("location present");
        assert_eq!((loc.line, loc.column), (4, 5));
        assert!(loc.end > loc.start, "expected non-empty byte span: {loc:?}");
        assert!(src_add[loc.start..loc.end].contains("return x + y"), "span slice: {:?}", &src_add[loc.start..loc.end]);

        // 2. Multi-line Erlang arrow-body function: or-pattern branch mismatch on line 3 (not 1:1)
        let src_case = "f(r: Result<i64, bool>): i64 ->\n    x = 1,\n    case r of\n        Ok(v) | Err(v) -> v\n    end.\n";
        let Err(diags) = crate::evaluate_with_runtime(src_case, Mode::Program, Options::default(), check_rt.clone()) else {
            panic!("expected TypeMismatch for or-pattern");
        };
        let loc = diags[0].location.as_ref().expect("location present");
        assert_eq!(loc.line, 3, "expected case statement on line 3, got {loc:?}");
        assert!(loc.end > loc.start, "expected non-empty byte span: {loc:?}");
        assert!(src_case[loc.start..loc.end].starts_with("case r of"), "span slice: {:?}", &src_case[loc.start..loc.end]);

        // 3. IndexOutOfBounds: non-zero byte span
        let src_oob = "main(): i64 ->\n    xs = [1, 2],\n    xs[5].\n";
        let Err(diags) = crate::evaluate_with_runtime(src_oob, Mode::Program, Options::default(), check_rt) else {
            panic!("expected IndexOutOfBounds");
        };
        let loc = diags[0].location.as_ref().expect("location present");
        assert_eq!(loc.line, 3);
        assert!(loc.end > loc.start, "expected non-empty byte span: {loc:?}");
        assert!(src_oob[loc.start..loc.end].contains("xs[5]"), "span slice: {:?}", &src_oob[loc.start..loc.end]);
    }

    #[test]
    fn pipe_last_enforces_ownership_move_on_lhs() {
        let check_rt = Runtime {
            check_only: true,
            ..Default::default()
        };
        let src = "bump(): u64 -> 10.\ntake(k: u64, xs: Vec<i64>): u64 -> k + len(xs).\nmain(): u64 ->\n    xs = vec_from([1, 2, 3]),\n    a = xs |>> take(bump()),\n    a + len(xs).\n";
        let Err(diags) = crate::evaluate_with_runtime(src, Mode::Program, Options::default(), check_rt) else {
            panic!("expected ownership move error after `xs |>> take(bump())`");
        };
        assert!(
            diags.iter().any(|d| d.stage == "ownership" || d.message.contains("moved")),
            "unexpected diagnostics: {diags:?}"
        );
    }

    #[test]
    fn request_ref_rejects_mismatched_payload_type() {
        let check_rt = Runtime {
            check_only: true,
            ..Default::default()
        };
        let src = "actor Worker {\n    Get(): i64 -> 42.\n}\nmain(): Result<bool, String> ->\n    w = spawn(Worker),\n    r: RequestRef<String> = request(w, Worker::Get()),\n    _ = cancel_request(r),\n    stop(w, Worker),\n    Ok(true).\n";
        let Err(diags) = crate::evaluate_with_runtime(src, Mode::Program, Options::default(), check_rt) else {
            panic!("expected RequestRef payload mismatch error");
        };
        assert!(
            diags.iter().any(|d| d.message.contains("RequestRef payload mismatch")),
            "unexpected diagnostics: {diags:?}"
        );
    }

    #[test]
    fn port_subsystem_enforces_allowlist_and_line_echo_round_trip() {
        let src = r#"
import port.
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
import test.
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
