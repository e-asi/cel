//! Unified project build & packaging commands for `cel`:
//! - `cel new <name>`
//! - `cel compile [DIR] [--json]`       (incremental per-module cbin/*.ccm)
//! - `cel check [FILE|DIR] [--explain-jit] [--json]`
//! - `cel pack [DIR] [--out FILE] [--json]`       (single-file .cpl package)
//! - `cel escriptize [DIR] [--out FILE] [--json]` (executable .cps + launcher)
use std::fs;
use std::path::{Path, PathBuf};
use celc_project::bundle::{bundle_standalone_exe, check_project_incremental, compile_with_options, pack_project_with_options, BundleExeOptions, CompileOptions, PackOptions};
use celc_project::config::ProjectConfig;
use celc_project::deps::fetch_deps;

pub fn recognizes(command: &str) -> bool {
    matches!(command, "new" | "get-deps" | "compile" | "check" | "pack" | "escriptize" | "bundle-exe")
}

pub fn run(command: &str, args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    match command {
        "new" => run_new(args, json),
        "get-deps" => run_get_deps(args, json),
        "compile" => run_compile(args, json),
        "check" => run_check(args, json),
        "pack" => run_pack(args, false, json),
        "escriptize" => run_pack(args, true, json),
        "bundle-exe" => run_bundle_exe(args, json),
        _ => 1,
    }
}

fn parse_dir_and_out(args: &[String]) -> Result<(PathBuf, Option<PathBuf>), String> {
    let mut dir: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => i += 1,
            "--out" | "-o" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--out requires a file path".into());
                };
                out = Some(PathBuf::from(val));
                i += 1;
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option: {flag}"));
            }
            positional => {
                if dir.is_some() {
                    return Err(format!("unexpected extra argument: {positional}"));
                }
                dir = Some(PathBuf::from(positional));
                i += 1;
            }
        }
    }
    Ok((dir.unwrap_or_else(|| PathBuf::from(".")), out))
}

fn fail(msg: &str, json: bool) -> i32 {
    if json {
        let escaped = msg.replace('\\', "\\\\").replace('"', "\\\"");
        println!("{{\"ok\":false,\"error\":\"{escaped}\"}}");
    } else {
        eprintln!("error: {msg}");
    }
    1
}

fn run_new(args: &[String], json: bool) -> i32 {
    let name = match args.iter().find(|a| !a.starts_with('-')) {
        Some(n) => n.as_str(),
        None => return fail("usage: cel new <project_name>", json),
    };
    let root = PathBuf::from(name);
    if root.exists() {
        return fail(&format!("directory already exists: {}", root.display()), json);
    }
    let src_dir = root.join("src");
    if let Err(e) = fs::create_dir_all(&src_dir) {
        return fail(&format!("cannot create {}: {e}", src_dir.display()), json);
    }
    let app_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app")
        .replace('-', "_");
    let cel_cfg = format!(
        "%% cel project configuration (cel.config)\n\
         {{app, {app_name}}}.\n\
         {{vsn, \"0.1.0\"}}.\n\
         {{entry, main}}.\n\
         {{src_dirs, [\"src\"]}}.\n\
         {{out_dir, \"cbin\"}}.\n\
         {{dist_dir, \"dist\"}}.\n\
         {{escript_name, \"{app_name}\"}}.\n\
         {{deps, []}}.\n"
    );
    let math_cer = "\
module math.
export [twice/1].

twice(n: i64): i64 -> n * 2.
";
    let main_cer = "\
module main.

main(): i64 ->
    math:twice(21).
";
    if let Err(e) = fs::write(root.join("cel.config"), cel_cfg)
        .and_then(|_| fs::write(src_dir.join("math.cer"), math_cer))
        .and_then(|_| fs::write(src_dir.join("main.cer"), main_cer))
    {
        return fail(&format!("failed to write scaffold: {e}"), json);
    }
    if json {
        println!("{{\"ok\":true,\"command\":\"new\",\"app\":\"{app_name}\",\"root\":\"{}\"}}", root.display().to_string().replace('\\', "\\\\"));
    } else {
        println!("created cel project `{app_name}` at {}", root.display());
        println!("  next: cd {} && cel compile && cel pack", root.display());
    }
    0
}

fn run_get_deps(args: &[String], json: bool) -> i32 {
    let update = args.iter().any(|a| a == "--update" || a == "-u");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--update" && a.as_str() != "-u")
        .cloned()
        .collect();
    let (dir, _) = match parse_dir_and_out(&filtered) {
        Ok(v) => v,
        Err(e) => return fail(&e, json),
    };
    let cfg = match ProjectConfig::load(&dir) {
        Ok(c) => c,
        Err(e) => return fail(&e, json),
    };
    let report = match fetch_deps(&cfg, update) {
        Ok(r) => r,
        Err(e) => return fail(&e, json),
    };
    if json {
        let lock_json = report
            .lock_file
            .as_ref()
            .map(|p| format!("\"{}\"", p.display().to_string().replace('\\', "\\\\")))
            .unwrap_or_else(|| "null".into());
        println!(
            "{{\"ok\":true,\"command\":\"get-deps\",\"app\":\"{}\",\"fetched\":{},\"updated\":{},\"cached\":{},\"local\":{},\"lockFile\":{lock_json}}}",
            cfg.app, report.fetched, report.updated, report.cached, report.local
        );
    } else {
        println!(
            "deps for `{}`: {} fetched, {} updated, {} cached, {} local",
            cfg.app, report.fetched, report.updated, report.cached, report.local
        );
        if let Some(lock) = &report.lock_file {
            println!("  lockfile: {}", lock.display());
        }
    }
    0
}

fn run_compile(args: &[String], json: bool) -> i32 {
    if args.iter().any(|arg| matches!(arg.as_str(), "-h" | "--help")) {
        println!("cel compile [DIR] [-o|--out-dir DIR] [--strip-debug|--debug-info|--embed-source] [--keep-private-names] [--emit-symbol-map] [--deterministic] [--force] [-v|--verbose] [--json]\n\
            --strip-debug        Omit even the compact LINE table for minimal size\n\
            --debug-info         Emit LOCL local variable slot table and reflection debug_info\n\
            --embed-source       Embed zlib-compressed source in SRCT (auto-stripped on pack/release)\n\
            --keep-private-names Preserve original internal private function/type names\n\
            --emit-symbol-map    Write local sidecar cbin/symbols.map for _fN/_TN stacktrace decoding\n\
            --deterministic      Omit build source paths for reproducible artifacts\n\
            --force              Rebuild even if the artifact matches\n\
            --verbose            List each module and its artifact path on stderr\n\
            --out-dir DIR        Write .ccm files here (relative to project root or absolute)");
        return 0;
    }
    let mut options = CompileOptions::default();
    let mut verbose = false;
    let mut warn_unused = false;
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--force" => options.force = true,
            "--debug-info" => options.debug_info = true,
            "--debug-info=full" => {
                options.debug_info = true;
                options.embed_source = true;
            }
            "--strip-debug" => options.strip_debug = true,
            "--embed-source" => options.embed_source = true,
            "--keep-private-names" => options.keep_private_names = true,
            "--emit-symbol-map" => options.emit_symbol_map = true,
            "--deterministic" => options.deterministic = true,
            "-v" | "--verbose" => verbose = true,
            "--warn-unused" => warn_unused = true,
            "--out-dir" | "--out" | "-o" => {
                let Some(dir) = iter.next().filter(|v| !v.is_empty() && !v.starts_with('-')) else {
                    return fail("output directory option requires a directory", json);
                };
                paths.extend(["--out".to_owned(), dir.clone()]);
            }
            _ => paths.push(arg.clone()),
        }
    }
    let (dir, out) = match parse_dir_and_out(&paths) {
        Ok(v) => v,
        Err(e) => return fail(&e, json),
    };
    let cfg = match ProjectConfig::load(&dir) {
        Ok(c) => c,
        Err(e) => return fail(&e, json),
    };
    let mut cfg = cfg;
    if let Some(out) = out { cfg.out_dir = out; }
    let report = match compile_with_options(&cfg, &options, crate::check_linked_jit) {
        Ok(r) => r,
        Err(e) => return fail(&e, json),
    };
    if warn_unused {
        emit_project_unused_warnings(&cfg);
    }
    if !cfg.nifs.is_empty() {
        if let Err(e) = cel_nested_vm::nif::build_and_load_nifs(&cfg.root, &cfg.nifs, true) {
            return fail(&e, json);
        }
    }
    if verbose {
        for module in &report.modules {
            eprintln!("{module} -> {}", report.out_dir.join(format!("{module}.ccm")).display());
        }
    }
    if json {
        println!(
            "{{\"ok\":true,\"command\":\"compile\",\"app\":\"{}\",\"total\":{},\"compiled\":{},\"cached\":{},\"outDir\":\"{}\"}}",
            cfg.app,
            report.total,
            report.compiled,
            report.cached,
            report.out_dir.display().to_string().replace('\\', "\\\\")
        );
    } else {
        println!(
            "compiled `{}` ({} compiled, {} cached, {} total) -> {}",
            cfg.app,
            report.compiled,
            report.cached,
            report.total,
            report.out_dir.display()
        );
    }
    0
}


fn run_check(args: &[String], json: bool) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "cel check [DIR|FILE] [--force] [--json]\n\
             Incrementally typecheck all modules in a project or a single .cer file."
        );
        return 0;
    }
    let mut target: Option<PathBuf> = None;
    let mut force = false;
    let mut explain_jit = false;
    let mut warn_unused = false;
    for arg in args {
        match arg.as_str() {
            "--json" => {}
            "--force" => force = true,
            "--explain-jit" => explain_jit = true,
            "--warn-unused" => warn_unused = true,
            other if other.starts_with('-') => {
                return fail(&format!("unknown check option: {other}"), json);
            }
            other => {
                if target.is_some() {
                    return fail(&format!("unexpected argument: {other}"), json);
                }
                target = Some(PathBuf::from(other));
            }
        }
    }
    let path = target.unwrap_or_else(|| PathBuf::from("."));
    if path.is_file() {
        let source = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => return fail(&format!("cannot read {}: {e}", path.display()), json),
        };
        let rt = crate::Runtime {
            check_only: true,
            warn_unused: warn_unused && !json,
            code_root: path.parent().map(|p| if p.as_os_str().is_empty() { PathBuf::from(".") } else { p.to_path_buf() }),
            ..Default::default()
        };
        if explain_jit {
            match crate::explain_jit_source(&source, celc_parser::source_file_name(&path), rt) {
                Ok(entries) => {
                    if json {
                        let jit_items: Vec<serde_json::Value> = entries
                            .iter()
                            .map(|e| serde_json::json!({
                                "name": e.name,
                                "tier": e.tier,
                                "reason": e.reason,
                            }))
                            .collect();
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": true,
                                "command": "check",
                                "total": 1,
                                "checked": 1,
                                "cached": 0,
                                "diagnostics": [],
                                "jit": jit_items,
                            })
                        );
                    } else {
                        println!("checked `{}` (ok)", path.display());
                        println!("jit report:");
                        for e in &entries {
                            match &e.reason {
                                Some(reason) => println!("  {}: {} ({})", e.name, e.tier, reason),
                                None => println!("  {}: {}", e.name, e.tier),
                            }
                        }
                    }
                    return 0;
                }
                Err(diags) => {
                    if json {
                        let items: Vec<serde_json::Value> = diags
                            .iter()
                            .map(|d| serde_json::json!({
                                "stage": d.stage,
                                "severity": d.severity.as_str(),
                                "code": d.code,
                                "message": d.message,
                                "path": path.display().to_string(),
                            }))
                            .collect();
                        println!(
                            "{}",
                            serde_json::json!({
                                "ok": false,
                                "command": "check",
                                "total": 1,
                                "checked": 1,
                                "cached": 0,
                                "diagnostics": items,
                            })
                        );
                    } else {
                        for d in &diags {
                            eprintln!("{}: {}: {}", path.display(), d.code, d.message);
                        }
                    }
                    return 1;
                }
            }
        }
        let res = crate::evaluate_source(
            &source,
            celc_parser::source_file_name(&path),
            crate::Mode::Program,
            crate::Options::default(),
            rt,
        );
        match res {
            Ok(_) => {
                if json {
                    let warn_items: Vec<serde_json::Value> = if warn_unused {
                        celc_parser::parse_file(&source, &path)
                            .ok()
                            .map(|ast| {
                                celc_hir::check_unused_vars(&ast)
                                    .into_iter()
                                    .map(|w| {
                                        serde_json::json!({
                                            "stage": "lint",
                                            "severity": "warning",
                                            "code": w.code,
                                            "message": w.message,
                                            "path": path.display().to_string(),
                                            "line": w.location.map(|l| l.line),
                                            "column": w.location.map(|l| l.column),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "command": "check",
                            "total": 1,
                            "checked": 1,
                            "cached": 0,
                            "diagnostics": warn_items,
                        })
                    );
                } else {
                    println!("checked `{}` (ok)", path.display());
                }
                return 0;
            }
            Err(diags) => {
                if json {
                    let items: Vec<serde_json::Value> = diags
                        .iter()
                        .map(|d| {
                            serde_json::json!({
                                "stage": d.stage,
                                "severity": d.severity.as_str(),
                                "code": d.code,
                                "message": d.message,
                                "path": path.display().to_string(),
                                "line": d.location.as_ref().map(|l| l.line),
                                "column": d.location.as_ref().map(|l| l.column),
                            })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": false,
                            "command": "check",
                            "total": 1,
                            "checked": 1,
                            "cached": 0,
                            "diagnostics": items,
                        })
                    );
                } else {
                    for d in &diags {
                        match &d.location {
                            Some(loc) => eprintln!("{}:{}:{}: {}: {}", path.display(), loc.line, loc.column, d.code, d.message),
                            None => eprintln!("{}: {}: {}", path.display(), d.code, d.message),
                        }
                    }
                }
                return 1;
            }
        }
    }

    let cfg = match ProjectConfig::load(&path) {
        Ok(c) => c,
        Err(e) => return fail(&e, json),
    };
    let report = match check_project_incremental(&cfg, force, crate::check_linked_jit) {
        Ok(r) => r,
        Err(e) => return fail(&e, json),
    };
    if warn_unused && report.diagnostics.is_empty() && !json {
        emit_project_unused_warnings(&cfg);
    }
    let ok = report.diagnostics.is_empty();
    if json {
        let items: Vec<serde_json::Value> = report
            .diagnostics
            .iter()
            .map(|d| {
                serde_json::json!({
                    "module": d.module,
                    "path": d.path.display().to_string(),
                    "message": d.message,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "ok": ok,
                "command": "check",
                "app": cfg.app,
                "total": report.total,
                "checked": report.checked,
                "cached": report.cached,
                "diagnostics": items,
            })
        );
    } else if ok {
        println!(
            "checked `{}` ({} checked, {} cached, {} total)",
            cfg.app, report.checked, report.cached, report.total
        );
    } else {
        for d in &report.diagnostics {
            eprintln!("{} ({}): {}", d.module, d.path.display(), d.message);
        }
    }
    if ok { 0 } else { 1 }
}

fn run_pack(args: &[String], executable: bool, json: bool) -> i32 {
    let cmd = if executable { "escriptize" } else { "pack" };
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        let ext = if executable { "cps" } else { "cpl" };
        println!(
            "cel {cmd} [DIR] [--out FILE.{ext}] [--include-sdk-libs] [--strip-debug] [--keep-private-names] [--embed-source] [--json]"
        );
        return 0;
    }
    let mut pack_opts = PackOptions {
        executable,
        deterministic: true,
        ..Default::default()
    };
    let mut filtered = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--embed-source" => pack_opts.embed_source = true,
            "--include-sdk-libs" => pack_opts.include_sdk_libs = true,
            "--strip-debug" => pack_opts.strip_debug = true,
            "--keep-private-names" => pack_opts.keep_private_names = true,
            _ => filtered.push(arg.clone()),
        }
    }
    let (dir, out) = match parse_dir_and_out(&filtered) {
        Ok(v) => v,
        Err(e) => return fail(&e, json),
    };
    let cfg = match ProjectConfig::load(&dir) {
        Ok(c) => c,
        Err(e) => return fail(&e, json),
    };
    let include_locs = !pack_opts.strip_debug;
    let report = match pack_project_with_options(
        &cfg,
        &pack_opts,
        out.as_deref(),
        crate::check_linked_jit,
        |linked| crate::build_prelinked_exec_image(linked, include_locs),
    ) {
        Ok(r) => r,
        Err(e) => return fail(&e, json),
    };
    if json {
        let launcher_json = report
            .launcher
            .as_ref()
            .map(|p| format!("\"{}\"", p.display().to_string().replace('\\', "\\\\")))
            .unwrap_or_else(|| "null".into());
        println!(
            "{{\"ok\":true,\"command\":\"{cmd}\",\"app\":\"{}\",\"vsn\":\"{}\",\"entry\":\"{}\",\"modules\":{},\"bytes\":{},\"executable\":{},\"output\":\"{}\",\"launcher\":{launcher_json}}}",
            report.app,
            report.vsn,
            report.entry,
            report.module_count,
            report.bytes,
            report.executable,
            report.output.display().to_string().replace('\\', "\\\\")
        );
    } else {
        println!(
            "{cmd} `{}` v{} ({} modules, {} bytes) -> {}",
            report.app,
            report.vsn,
            report.module_count,
            report.bytes,
            report.output.display()
        );
        if let Some(launcher) = &report.launcher {
            println!("  launcher: {}", launcher.display());
        }
    }
    0
}

pub(super) fn has_package_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("cpl" | "cps")
    )
}

fn run_bundle_exe(args: &[String], json: bool) -> i32 {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!(
            "cel bundle-exe [DIR] [--out FILE] [--base-binary PATH] [--service] [--no-io] [--strip-debug] [--keep-private-names] [--emit-symbol-map] [--json]\n\
             Package a Cel project into a zero-dependency standalone executable using CELX1 self-cloning."
        );
        return 0;
    }
    let mut opts = BundleExeOptions::default();
    let mut filtered = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--service" => {
                opts.service_mode = true;
                i += 1;
            }
            "--no-io" => {
                opts.no_io = true;
                i += 1;
            }
            "--strip-debug" => {
                opts.strip_debug = true;
                i += 1;
            }
            "--keep-private-names" => {
                opts.keep_private_names = true;
                i += 1;
            }
            "--emit-symbol-map" => {
                opts.emit_symbol_map = true;
                i += 1;
            }
            "--base-binary" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return fail("--base-binary requires a path to a target cel binary", json);
                };
                opts.base_binary = Some(PathBuf::from(val));
                i += 1;
            }
            other => {
                filtered.push(other.to_owned());
                i += 1;
            }
        }
    }
    let (dir, out) = match parse_dir_and_out(&filtered) {
        Ok(v) => v,
        Err(e) => return fail(&e, json),
    };
    opts.explicit_out = out;
    let cfg = match ProjectConfig::load(&dir) {
        Ok(c) => c,
        Err(e) => return fail(&e, json),
    };
    let include_locs = !opts.strip_debug;
    let report = match bundle_standalone_exe(
        &cfg,
        &opts,
        crate::check_linked_jit,
        |linked| crate::build_prelinked_exec_image(linked, include_locs),
    ) {
        Ok(r) => r,
        Err(e) => return fail(&e, json),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "command": "bundle-exe",
                "app": report.app,
                "vsn": report.vsn,
                "entry": report.entry,
                "modules": report.module_count,
                "payloadOffset": report.payload_offset,
                "payloadBytes": report.payload_bytes,
                "bytes": report.total_bytes,
                "output": report.output.display().to_string(),
            })
        );
    } else {
        println!(
            "bundled standalone `{}` v{} ({} modules, {} payload bytes, {} total bytes) -> {}",
            report.app,
            report.vsn,
            report.module_count,
            report.payload_bytes,
            report.total_bytes,
            report.output.display()
        );
    }
    0
}

fn emit_project_unused_warnings(cfg: &ProjectConfig) {
    for src_dir in &cfg.src_dirs {
        let full = if src_dir.is_absolute() {
            src_dir.clone()
        } else {
            cfg.root.join(src_dir)
        };
        collect_dir_unused_warnings(&full);
    }
}

fn collect_dir_unused_warnings(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return; };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_dir_unused_warnings(&p);
        } else if p.extension().is_some_and(|e| e == "cer") {
            if let Ok(source) = fs::read_to_string(&p) {
                if let Ok(ast) = celc_parser::parse_file(&source, &p) {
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
}
