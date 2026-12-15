//! Binary module cache (`.ucm`, Way 2) and single-file package / escriptize (`.ucp`, Ways 3 & 4).
use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use crate::config::ProjectConfig;
use crate::{load_in_memory_dynamic, load_in_memory_native};
use celc_parser::Program;


/// Generate a process- and thread-unique temporary path next to `target` so
/// concurrent builds never collide on a fixed `.tmp` filename (`P2-03`).
fn unique_temp_path(target: &Path, tag: &str) -> PathBuf {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    target.with_file_name(format!(".{base}.{tag}.{pid}.{seq}.tmp"))
}

fn atomic_write_file(target: &Path, tag: &str, bytes: &[u8]) -> Result<(), String> {
    let tmp = unique_temp_path(target, tag);
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot finalize {}: {e}", target.display()));
    }
    Ok(())
}

const CCM_MAGIC: &[u8; 4] = b"CCM1";
const UCM_MAGIC: &[u8; 4] = b"UCM1";
const UCM_VERSION: u32 = 2;

#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    pub force: bool,
    pub deterministic: bool,
    pub debug_info: bool,
}

impl CompileOptions {
    fn metadata(&self, root: &Path, path: &Path, source: &str) -> serde_json::Value {
        let mut meta = serde_json::json!({"compiler":"celc-project", "version":env!("CARGO_PKG_VERSION"),
            "format":"ccm", "format_version":UCM_VERSION, "deterministic":self.deterministic,
            "debug_info":self.debug_info, "source_fnv1a64":format!("{:016x}", fnv1a64(source.as_bytes()))});
        if !self.deterministic {
            let name = path.strip_prefix(root).unwrap_or_else(|_| Path::new(path.file_name().unwrap_or_default()));
            meta["source"] = serde_json::Value::String(name.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"));
        }
        meta
    }
}
const CPL_MAGIC: &[u8; 4] = b"CPL1";
const CPS_MAGIC: &[u8; 4] = b"CPS1";
const UCP_MAGIC: &[u8; 4] = b"UCP1";
const FORMAT_VERSION: u32 = 1;
const FLAG_EXECUTABLE: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileReport {
    pub out_dir: PathBuf,
    pub total: usize,
    pub compiled: usize,
    pub cached: usize,
    pub modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackReport {
    pub output: PathBuf,
    pub launcher: Option<PathBuf>,
    pub app: String,
    pub vsn: String,
    pub entry: String,
    pub module_count: usize,
    pub bytes: usize,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageMeta {
    pub app: String,
    pub vsn: String,
    pub entry: String,
    pub executable: bool,
    pub module_names: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct LoadedPackage {
    pub meta: PackageMeta,
    pub modules: BTreeMap<String, String>,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let end = pos.checked_add(4).ok_or_else(|| "u32 offset overflow".to_owned())?;
    if end > bytes.len() {
        return Err("unexpected EOF reading u32".into());
    }
    let val = u32::from_le_bytes(bytes[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(val)
}

fn read_field<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a str, String> {
    let len = read_u32(bytes, pos)? as usize;
    let end = pos.checked_add(len).ok_or_else(|| "string length overflow".to_owned())?;
    if end > bytes.len() {
        return Err("unexpected EOF reading string".into());
    }
    let s = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|_| "invalid UTF-8 in artifact".to_owned())?;
    *pos = end;
    Ok(s)
}

fn read_str(bytes: &[u8], pos: &mut usize) -> Result<String, String> {
    read_field(bytes, pos).map(str::to_owned)
}

fn encode_ucm(module_name: &str, source: &str, info: &str) -> Vec<u8> {
    let src_hash = fnv1a64(source.as_bytes());
    let mut buf = Vec::with_capacity(64 + module_name.len() + source.len());
    buf.extend_from_slice(CCM_MAGIC);
    write_u32(&mut buf, UCM_VERSION);
    write_u64(&mut buf, src_hash);
    write_str(&mut buf, module_name);
    write_str(&mut buf, source);
    write_str(&mut buf, info);
    let checksum = fnv1a64(&buf);
    write_u64(&mut buf, checksum);
    buf
}

// All fields borrow the same checked buffer, including cache-hit comparisons.
fn decode_ucm<'a>(raw: &'a [u8], module: &str) -> Result<(&'a str, Option<&'a str>), String> {
    if raw.len() < 32 || (!raw.starts_with(CCM_MAGIC) && !raw.starts_with(UCM_MAGIC)) {
        return Err("invalid .ccm header".into());
    }
    let (body, checksum) = raw.split_at(raw.len() - 8);
    if fnv1a64(body).to_le_bytes() != checksum {
        return Err(".ccm checksum mismatch".into());
    }
    let mut pos = 4;
    let version = read_u32(body, &mut pos)?;
    if version != 1 && version != UCM_VERSION {
        return Err(format!("unsupported .ccm version {version}"));
    }
    let source_hash = &body[pos..pos+8];
    pos += 8;
    if read_field(body, &mut pos)? != module { return Err(".ccm module name mismatch".into()); }
    let source = read_field(body, &mut pos)?;
    let info = if version == UCM_VERSION { Some(read_field(body, &mut pos)?) } else { None };
    if pos != body.len() || fnv1a64(source.as_bytes()).to_le_bytes() != source_hash {
        return Err("invalid .ccm source or trailing data".into());
    }
    Ok((source, info))
}

pub(super) fn read_ucm(path: &Path, module: &str, limit: u64) -> Result<(String, Option<String>), String> {
    use std::io::Read;
    let max_pkg_bytes = limit.saturating_mul(4).saturating_add(256 * 1024);
    let mut raw = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(max_pkg_bytes.saturating_add(1)).read_to_end(&mut raw))
        .map_err(|e| format!("cannot read package {}: {e}", path.display()))?;
    if raw.len() as u64 > max_pkg_bytes {
        return Err(format!("module {module} package exceeds size limit"));
    }
    let (source, info) = decode_ucm(&raw, module)?;
    if source.len() as u64 > limit { return Err(format!("module {module} exceeds source size limit")); }
    Ok((source.into(), info.map(str::to_owned)))
}

/// Way 2 (`cel compile`): Automatically fetch missing dependencies, then
/// perform incremental per-module compilation into `<out_dir>/<mod>.ucm`.
pub fn compile_project(cfg: &ProjectConfig) -> Result<CompileReport, String> {
    compile_project_checked(cfg, |_| Ok(()))
}

/// Validate the linked entry before publishing any module cache updates.
/// Cached sources also need validation against the current backend.
pub fn compile_project_checked(cfg: &ProjectConfig, check: impl FnMut(Program) -> Result<(), String>) -> Result<CompileReport, String> {
    compile_with_options(cfg, &CompileOptions::default(), check)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckDiagnostic {
    pub module: String,
    pub path: PathBuf,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReport {
    pub total: usize,
    pub checked: usize,
    pub cached: usize,
    pub diagnostics: Vec<CheckDiagnostic>,
}

fn hash_bytes(h1: &mut u64, h2: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h1 ^= u64::from(b);
        *h1 = h1.wrapping_mul(0x100000001b3);
        *h2 = h2.wrapping_mul(0x100000001b3) ^ u64::from(b).wrapping_add(0x9e3779b97f4a7c15);
    }
}

fn transitive_fingerprint(loaded: &[String], sources: &BTreeMap<String, String>) -> String {
    let mut names: Vec<&str> = loaded.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    hash_bytes(&mut h1, &mut h2, env!("CARGO_PKG_VERSION").as_bytes());
    hash_bytes(&mut h1, &mut h2, &[0xfeu8]);
    // Include effective layout/compiler budget configuration so changing compile limits invalidates cache.
    const CONFIG_VARS: &[&str] = &[
        "CEL_MAX_INLINE_BYTES",
        "CEL_MAX_NATIVE_STACK_BYTES",
        "CEL_MAX_HEAP_BYTES",
        "CEL_MAX_CONTAINER_ITEMS",
        "CEL_MAX_TYPE_DEPTH",
        "CEL_MAX_WIRE_BYTES",
        "CEL_MAX_WIRE_DESCRIPTOR_BYTES",
        "CEL_MAX_WIRE_NODES",
        "CEL_MAX_SPECIALIZATIONS",
        "CEL_MAX_CODEC_BYTES",
    ];
    for var in CONFIG_VARS {
        hash_bytes(&mut h1, &mut h2, var.as_bytes());
        hash_bytes(&mut h1, &mut h2, b"=");
        if let Ok(val) = std::env::var(var) {
            hash_bytes(&mut h1, &mut h2, val.as_bytes());
        }
        hash_bytes(&mut h1, &mut h2, &[0xfdu8]);
    }
    let mut total_bytes: u64 = 0;
    for dep in names {
        let src = sources
            .get(dep)
            .map(String::as_str)
            .or_else(|| crate::standard_module(dep))
            .unwrap_or("");
        total_bytes = total_bytes.saturating_add(src.len() as u64);
        hash_bytes(&mut h1, &mut h2, dep.as_bytes());
        hash_bytes(&mut h1, &mut h2, &[0u8]);
        hash_bytes(&mut h1, &mut h2, src.as_bytes());
        hash_bytes(&mut h1, &mut h2, &[0xffu8]);
    }
    format!("{h1:016x}{h2:016x}-{total_bytes:x}")
}

/// Incrementally typecheck all modules in a project using transitive dependency fingerprints.
/// Unchanged modules whose transitive dependency closure is clean reuse the cached result;
/// changed or affected modules are re-checked and all module diagnostics are collected in one pass.
pub fn check_project_incremental(
    cfg: &ProjectConfig,
    force: bool,
    mut check: impl FnMut(Program) -> Result<(), String>,
) -> Result<CheckReport, String> {
    crate::deps::ensure_deps(cfg)?;
    let discovered = cfg.collect_modules(false)?;
    if discovered.is_empty() {
        return Err(format!("no .cer modules found under {}", cfg.root.display()));
    }
    let out_dir = cfg.root.join(&cfg.out_dir);
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create out_dir {}: {e}", out_dir.display()))?;
    let cache_path = out_dir.join(".check-cache.json");
    let prev_cache: BTreeMap<String, String> = if force {
        BTreeMap::new()
    } else {
        fs::read(&cache_path).map_err(|e| format!("cannot read package {}: {e}", cache_path.display()))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    };

    let mut sources = BTreeMap::new();
    for (name, path) in &discovered {
        let source = fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        sources.insert(name.clone(), source);
    }

    let mut next_cache = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut checked = 0usize;
    let mut cached = 0usize;
    let mut parse_cache = super::ParsedModuleCache::default();

    for (name, path) in &discovered {
        let prev_fp = if force {
            None
        } else {
            prev_cache.get(name).map(String::as_str)
        };
        let loaded = super::load_memory_for_check(
            &sources,
            &mut parse_cache,
            name,
            name == &cfg.entry,
            prev_fp,
            |deps| transitive_fingerprint(deps, &sources),
        );
        let (program, fp) = match loaded {
            Ok(super::MemoryCheckLoad::Cached(fp)) => {
                cached += 1;
                next_cache.insert(name.clone(), fp);
                continue;
            }
            Ok(super::MemoryCheckLoad::Ready { program, fingerprint }) => (program, fingerprint),
            Err(err) => {
                checked += 1;
                diagnostics.push(CheckDiagnostic {
                    module: name.clone(),
                    path: path.clone(),
                    message: err.0,
                });
                continue;
            }
        };
        checked += 1;
        match check(program) {
            Ok(()) => {
                next_cache.insert(name.clone(), fp);
            }
            Err(message) => {
                diagnostics.push(CheckDiagnostic {
                    module: name.clone(),
                    path: path.clone(),
                    message,
                });
            }
        }
    }

    if let Ok(encoded) = serde_json::to_vec(&next_cache) {
        let _ = atomic_write_file(&cache_path, "checkcache", &encoded);
    }

    Ok(CheckReport {
        total: discovered.len(),
        checked,
        cached,
        diagnostics,
    })
}

pub fn compile_with_options(cfg: &ProjectConfig, options: &CompileOptions, check: impl FnMut(Program) -> Result<(), String>) -> Result<CompileReport, String> {
    compile_modules(cfg, false, options, check).map(|(report, _)| report)
}

fn compile_modules(cfg: &ProjectConfig, require_entry: bool, options: &CompileOptions, mut check: impl FnMut(Program) -> Result<(), String>)
    -> Result<(CompileReport, BTreeMap<String, String>), String> {
    crate::deps::ensure_deps(cfg)?;
    let discovered = cfg.collect_modules(require_entry)?;
    if discovered.is_empty() {
        return Err(format!("no .cer modules found under {}", cfg.root.display()));
    }
    let out_dir = cfg.root.join(&cfg.out_dir);
    fs::create_dir_all(&out_dir)
        .map_err(|e| format!("cannot create out_dir {}: {e}", out_dir.display()))?;

    let mut compiled = 0usize;
    let mut cached = 0usize;
    let mut sources = BTreeMap::new();
    let mut needs_write = Vec::new();

    for (name, path) in &discovered {
        let source = fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let ucm_path = out_dir.join(format!("{name}.ccm"));
        let compile = options.metadata(&cfg.root, path, &source);
        if !options.force && fs::read(&ucm_path).ok().is_some_and(|raw| {
            let Ok((cached, Some(info))) = decode_ucm(&raw, name) else { return false };
            cached == source && serde_json::from_str::<serde_json::Value>(info)
                .is_ok_and(|saved| saved.get("compile") == Some(&compile))
        }) {
            cached += 1;
        } else {
            compiled += 1;
            needs_write.push((name, ucm_path, path, compile));
        }
        sources.insert(name.clone(), source);
    }
    // Precompute macro references once per module to avoid O(N^2) re-scanning.
    let macro_refs: std::collections::HashMap<&str, Vec<String>> = sources
        .iter()
        .map(|(name, src)| (name.as_str(), super::discovery::scan_macro_module_refs(src)))
        .collect();
    // If any macro provider module changed, invalidate consumers whose .ccm hit cache.
    if !needs_write.is_empty() {
        let mut dirty: std::collections::HashSet<String> =
            needs_write.iter().map(|(n, ..)| (*n).clone()).collect();
        let mut changed = true;
        while changed {
            changed = false;
            for (name, path) in &discovered {
                if dirty.contains(name) {
                    continue;
                }
                let refs = &macro_refs[name.as_str()];
                if refs.iter().any(|r| r != name && dirty.contains(r)) {
                    let ucm_path = out_dir.join(format!("{name}.ccm"));
                    let compile = options.metadata(&cfg.root, path, &sources[name]);
                    dirty.insert(name.clone());
                    cached = cached.saturating_sub(1);
                    compiled += 1;
                    needs_write.push((name, ucm_path, path, compile));
                    changed = true;
                }
            }
        }
    }

    if require_entry && !sources.contains_key(&cfg.entry) {
        return Err(format!("missing package entry module {}", cfg.entry));
    }
    let mut parse_cache = super::ParsedModuleCache::default();
    if sources.contains_key(&cfg.entry) {
        let (program, _) = super::load_memory_image_cached(&sources, &cfg.entry, false, &mut parse_cache).map_err(|e| e.0)?;
        check(program)?;
    }
    // Every published/compiled module must be checked as a library root so
    // unused public functions pruned during entry linking and macro changes
    // in external providers are never missed by compile, pack, or escriptize.
    for name in sources.keys() {
        if name == &cfg.entry {
            continue;
        }
        let (program, _) = super::load_memory_library_cached(&sources, name, &mut parse_cache).map_err(|e| e.0)?;
        check(program)?;
    }

    let mut loader = super::Loader::from_sources_cached(&sources, &mut parse_cache);
    let mut ready = Vec::with_capacity(needs_write.len());
    for (name, output, path, compile) in needs_write {
        let source = &sources[name];
        // Macro providers must be available before parsing an otherwise independent library.
        for owner in &macro_refs[name.as_str()] {
            if owner != name && loader.module_exists(owner).map_err(|e| e.0)? {
                loader.visit(owner).map_err(|e| e.0)?;
            }
        }
        let (program, _) = celc_parser::parse_module_file_with_macros(source, path, &loader.exported_macros)
            .map_err(|errors| format!("{name}: {}", errors.into_iter().map(|e| e.message).collect::<Vec<_>>().join("\n")))?;
        if program.module.as_ref().is_some_and(|declared| declared != name) {
            return Err(format!("module declaration does not match artifact name {name}: {}", path.display()));
        }
        let mut info = super::module_info::describe(name, &program).map_err(|e| e.0)?;
        info["compile"] = compile;
        if options.debug_info { info["debug_info"] = super::module_info::debug_info(&program); }
        ready.push((output, name, info.to_string()));
    }
    for (output, name, info) in ready {
        atomic_write_file(&output, "ccm", &encode_ucm(name, &sources[name], &info))?;
    }

    Ok((CompileReport {
        out_dir,
        total: discovered.len(),
        compiled,
        cached,
        modules: discovered.keys().cloned().collect(),
    }, sources))
}

/// Ways 3 & 4 (`cel pack` / `cel escriptize`):
/// Pack all compiled `.ucm` modules into a single cross-platform `.ucp` file.
/// When `executable == true` (escriptize), prepends `#!/usr/bin/env cel\n`
/// and emits a Windows `.cmd` launcher alongside when on Windows.
pub fn pack_project(
    cfg: &ProjectConfig,
    executable: bool,
    explicit_out: Option<&Path>,
) -> Result<PackReport, String> {
    pack_project_checked(cfg, executable, explicit_out, |_| Ok(()))
}

/// Check the linked entry and pack its validated sources. The callback runs
/// before updating the module cache or publishing the package or launcher.
pub fn pack_project_checked(
    cfg: &ProjectConfig, executable: bool, explicit_out: Option<&Path>,
    check: impl FnMut(Program) -> Result<(), String>,
) -> Result<PackReport, String> {
    // Package the same bytes that passed linking and backend validation.
    let (_, mut modules) = compile_modules(cfg, true, &CompileOptions::default(), check)?;
    if modules.insert(super::OBSERVER_ASSET_NAME.into(),super::OBSERVER_ASSET_SOURCE.into()).is_some(){
        return Err("std.observer_assets is reserved for the packaged Observer frontend".into());
    }

    if Path::new(&cfg.dist_dir).is_absolute()
        || Path::new(&cfg.dist_dir)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!("unsafe dist_dir path '{}': must be relative without '..'", cfg.dist_dir.display()));
    }
    let dist_dir = cfg.root.join(&cfg.dist_dir);
    let output = match explicit_out {
        Some(p) => p.to_path_buf(),
        None => {
            fs::create_dir_all(&dist_dir)
                .map_err(|e| format!("cannot create dist_dir {}: {e}", dist_dir.display()))?;
            let stem = if executable {
                cfg.escript_name.as_deref().unwrap_or(&cfg.app)
            } else {
                &cfg.app
            };
            if stem.is_empty()
                || stem == "."
                || stem == ".."
                || stem.chars().any(|c| matches!(c, '/' | '\\' | '\0' | '"' | '&' | '|' | '<' | '>' | '%' | '\r' | '\n'))
            {
                return Err(format!("unsafe package/escript name '{stem}'"));
            }
            let ext = if executable { "cps" } else { "cpl" };
            dist_dir.join(format!("{stem}.{ext}"))
        }
    };
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(if executable { CPS_MAGIC } else { CPL_MAGIC });
    write_u32(&mut payload, FORMAT_VERSION);
    payload.push(if executable { FLAG_EXECUTABLE } else { 0 });
    write_str(&mut payload, &cfg.app);
    write_str(&mut payload, &cfg.vsn);
    write_str(&mut payload, &cfg.entry);
    write_u32(&mut payload, modules.len() as u32);
    for (name, source) in &modules {
        write_str(&mut payload, name);
        write_str(&mut payload, source);
    }
    let checksum = fnv1a64(&payload);
    write_u64(&mut payload, checksum);

    let mut final_bytes = Vec::with_capacity(payload.len() + 32);
    if executable {
        final_bytes.extend_from_slice(b"#!/usr/bin/env cel\n");
    }
    final_bytes.extend_from_slice(&payload);

    atomic_write_file(&output, if executable { "cps" } else { "cpl" }, &final_bytes)?;

    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&output, fs::Permissions::from_mode(0o755));
    }

    let launcher = if executable && cfg!(windows) {
        let cmd_path = output.with_extension("cmd");
        let file_name = output.file_name().and_then(|n| n.to_str()).unwrap_or("app.cps");
        let script = format!("@echo off\r\ncel run \"%~dp0{file_name}\" %*\r\n");
        fs::write(&cmd_path, script)
            .map_err(|e| format!("cannot write launcher {}: {e}", cmd_path.display()))?;
        Some(cmd_path)
    } else {
        None
    };

    Ok(PackReport {
        output,
        launcher,
        app: cfg.app.clone(),
        vsn: cfg.vsn.clone(),
        entry: cfg.entry.clone(),
        module_count: modules.len(),
        bytes: final_bytes.len(),
        executable,
    })
}

fn is_package_magic(magic: &[u8]) -> bool {
    magic == CPL_MAGIC || magic == CPS_MAGIC || magic == UCP_MAGIC
}

/// Detect whether a file starts with a `.cpl` / `.cps` / legacy `.ucp` header (with or without `#!` shebang).
pub fn is_ucp_bytes(bytes: &[u8]) -> bool {
    let payload = strip_shebang(bytes);
    payload.len() >= 4 && is_package_magic(&payload[..4])
}

fn strip_shebang(bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(b"#!") {
        if let Some(nl) = bytes.iter().position(|&b| b == b'\n') {
            return &bytes[nl + 1..];
        }
    }
    bytes
}

/// Load and verify a `.cpl` / `.cps` (or legacy `.ucp`) single-file package from disk (no source files needed).
pub fn load_package(path: &Path) -> Result<LoadedPackage, String> {
    let raw = fs::read(path).map_err(|e| format!("cannot read package {}: {e}", path.display()))?;
    let payload = strip_shebang(&raw);
    if payload.len() < 16 || !is_package_magic(&payload[..4]) {
        return Err(format!("invalid cel package header: {}", path.display()));
    }
    let body = &payload[..payload.len() - 8];
    let stored_checksum = u64::from_le_bytes(payload[payload.len() - 8..].try_into().unwrap());
    if fnv1a64(body) != stored_checksum {
        return Err(format!("corrupted .ucp package checksum: {}", path.display()));
    }
    let mut pos = 4usize;
    let version = read_u32(body, &mut pos)?;
    if version != FORMAT_VERSION {
        return Err(format!("unsupported .ucp version {version}"));
    }
    if pos >= body.len() {
        return Err("truncated .ucp flags".into());
    }
    let flags = body[pos];
    if flags & !FLAG_EXECUTABLE != 0 {
        return Err(format!("unsupported .ucp flags: 0x{flags:02x}"));
    }
    pos += 1;
    let app = read_str(body, &mut pos)?;
    let vsn = read_str(body, &mut pos)?;
    let entry = read_str(body, &mut pos)?;
    let count = read_u32(body, &mut pos)? as usize;
    let remaining = body.len().saturating_sub(pos);
    if count > remaining / 8 {
        return Err(format!("invalid module count in .ucp package: {count}"));
    }
    let mut modules = BTreeMap::new();
    let mut module_names = Vec::with_capacity(count);
    for _ in 0..count {
        let name = read_str(body, &mut pos)?;
        let source = read_str(body, &mut pos)?;
        if modules.insert(name.clone(), source).is_some() {
            return Err(format!("duplicate module `{name}` in .ucp package"));
        }
        module_names.push(name);
    }
    if pos != body.len() {
        return Err("unexpected trailing bytes in .ucp package".into());
    }
    Ok(LoadedPackage {
        meta: PackageMeta {
            app,
            vsn,
            entry,
            executable: (flags & FLAG_EXECUTABLE) != 0,
            module_names,
        },
        modules,
    })
}

/// Link a `.ucp` package directly in memory for VM execution (or optional `entry_override`).
pub fn link_package(path: &Path, entry_override: Option<&str>) -> Result<(Program, PackageMeta), String> {
    let pkg = load_package(path)?;
    let entry = entry_override.unwrap_or(&pkg.meta.entry);
    let program = load_in_memory_dynamic(&pkg.modules, entry).map_err(|e| e.0)?;
    Ok((program, pkg.meta))
}

/// Link a project configured by `rebar.config` / `Emakefile` for native AOT (`cel build`).
pub fn link_project_for_native(cfg: &ProjectConfig) -> Result<Program, String> {
    let discovered = cfg.discover_modules()?;
    let mut sources = BTreeMap::new();
    for (name, path) in discovered {
        let source = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        sources.insert(name, source);
    }
    load_in_memory_native(&sources, &cfg.entry).map_err(|e| e.0)
}

#[cfg(test)]
mod ucp_security_tests {
    use super::*;

    fn write_raw_ucp(name: &str, body: &[u8]) -> PathBuf {
        let mut bytes = body.to_vec();
        let checksum = fnv1a64(body);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        let path = std::env::temp_dir().join(format!("cel-{name}-{}.ucp", std::process::id()));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn push_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn ucm_checks_identity_version_lengths_and_checksums_and_reads_v1() {
        let mut old = UCM_MAGIC.to_vec();
        write_u32(&mut old, 1);
        write_u64(&mut old, fnv1a64(b"module old."));
        write_str(&mut old, "old");
        write_str(&mut old, "module old.");
        let checksum = fnv1a64(&old);
        write_u64(&mut old, checksum);
        assert_eq!(decode_ucm(&old, "old"), Ok(("module old.", None)));
        let current = encode_ucm("old", "module old.", "{}");
        assert_eq!(decode_ucm(&current, "old"), Ok(("module old.", Some("{}"))));
        assert!(decode_ucm(&current, "other").is_err());
        for length in 0..current.len() { assert!(decode_ucm(&current[..length], "old").is_err()); }
        for (offset, byte) in [(4, 99), (8, 0), (16, 255)] {
            let mut damaged = current[..current.len()-8].to_vec();
            damaged[offset] = byte;
            let checksum = fnv1a64(&damaged);
            write_u64(&mut damaged, checksum);
            assert!(decode_ucm(&damaged, "old").is_err());
        }
    }

    #[test]
    fn packaged_observer_preserves_application_module_capacity(){
        let mut body=UCP_MAGIC.to_vec();write_u32(&mut body,FORMAT_VERSION);body.push(0);
        for field in ["app","1.0","main"]{push_str(&mut body,field);}
        let test_modules = 4096usize;
        write_u32(&mut body,(test_modules+1) as u32);
        for i in 0..test_modules{push_str(&mut body,&format!("m{i}"));push_str(&mut body,"");}
        for (name,valid) in [(crate::OBSERVER_ASSET_NAME,true),("extra",true)]{
            let mut made=body.clone();push_str(&mut made,name);push_str(&mut made,"");
            let path=write_raw_ucp("observer-capacity",&made);
            assert_eq!(load_package(&path).is_ok(),valid);
            fs::remove_file(path).unwrap();
        }
    }
    #[test]
    fn rejects_unknown_flags_excessive_count_duplicate_module_and_trailing_bytes() {
        // 1. Unknown flag bit
        let mut body = Vec::new();
        body.extend_from_slice(UCP_MAGIC);
        body.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        body.push(0x80);
        push_str(&mut body, "app");
        push_str(&mut body, "1.0");
        push_str(&mut body, "main");
        body.extend_from_slice(&0u32.to_le_bytes());
        let p = write_raw_ucp("bad-flags", &body);
        assert!(load_package(&p).unwrap_err().contains("unsupported .ucp flags"));
        let _ = fs::remove_file(&p);

        // 2. Excessive module count (no OOM allocation)
        let mut body = Vec::new();
        body.extend_from_slice(UCP_MAGIC);
        body.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        body.push(0);
        push_str(&mut body, "app");
        push_str(&mut body, "1.0");
        push_str(&mut body, "main");
        body.extend_from_slice(&u32::MAX.to_le_bytes());
        let p = write_raw_ucp("huge-count", &body);
        assert!(load_package(&p).unwrap_err().contains("invalid module count"));
        let _ = fs::remove_file(&p);

        // 3. Duplicate module name
        let mut body = Vec::new();
        body.extend_from_slice(UCP_MAGIC);
        body.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        body.push(0);
        push_str(&mut body, "app");
        push_str(&mut body, "1.0");
        push_str(&mut body, "main");
        body.extend_from_slice(&2u32.to_le_bytes());
        push_str(&mut body, "main");
        push_str(&mut body, "fn main(): i64 -> 1.");
        push_str(&mut body, "main");
        push_str(&mut body, "fn main(): i64 -> 2.");
        let p = write_raw_ucp("dup-mod", &body);
        assert!(load_package(&p).unwrap_err().contains("duplicate module"));
        let _ = fs::remove_file(&p);

        // 4. Trailing bytes
        let mut body = Vec::new();
        body.extend_from_slice(UCP_MAGIC);
        body.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        body.push(0);
        push_str(&mut body, "app");
        push_str(&mut body, "1.0");
        push_str(&mut body, "main");
        body.extend_from_slice(&0u32.to_le_bytes());
        body.push(0xFF);
        let p = write_raw_ucp("trailing", &body);
        assert!(load_package(&p).unwrap_err().contains("trailing bytes"));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn compile_and_pack_emit_cbin_ccm_cpl_and_cps_artifacts() {
        let dir = std::env::temp_dir().join(format!("cel-bundle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("cel.config"), "{app, sample}.\n{vsn, \"0.1.0\"}.\n{entry, main}.\n").unwrap();
        fs::write(dir.join("src/main.cer"), "module main.\nmain(): i64 -> 42.\n").unwrap();

        let cfg = ProjectConfig::load(&dir).unwrap();
        assert_eq!(cfg.out_dir, PathBuf::from("cbin"));

        let comp = compile_project(&cfg).unwrap();
        assert!(dir.join("cbin/main.ccm").is_file());
        assert_eq!(comp.compiled, 1);

        let lib_pkg = pack_project(&cfg, false, None).unwrap();
        assert_eq!(lib_pkg.output, cfg.root.join("dist/sample.cpl"));
        assert!(!lib_pkg.executable);
        let loaded_lib = load_package(&lib_pkg.output).unwrap();
        assert_eq!(loaded_lib.meta.app, "sample");
        assert!(!loaded_lib.meta.executable);

        let script_pkg = pack_project(&cfg, true, None).unwrap();
        assert_eq!(script_pkg.output, cfg.root.join("dist/sample.cps"));
        assert!(script_pkg.executable);
        let raw_cps = fs::read(&script_pkg.output).unwrap();
        assert!(raw_cps.starts_with(b"#!/usr/bin/env cel\nCPS1"));
        if cfg!(windows) {
            let cmd = script_pkg.launcher.as_ref().expect("windows .cmd launcher");
            let cmd_text = fs::read_to_string(cmd).unwrap();
            assert!(cmd_text.contains("cel run"));
            assert!(cmd_text.contains("sample.cps"));
        }
        let loaded_cps = load_package(&script_pkg.output).unwrap();
        assert!(loaded_cps.meta.executable);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compat_golden_ccm_and_cpl() {
        let golden_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat/golden/v1");
        let regen = std::env::var("CEL_REGEN_GOLDEN").as_deref() == Ok("1");
        if regen {
            fs::create_dir_all(&golden_dir).unwrap();
            let ccm = encode_ucm("golden_mod", "module golden_mod.\nmain(): i64 -> 42.\n", "{\"format\":\"ccm\"}");
            fs::write(golden_dir.join("sample.ccm"), &ccm).unwrap();

            let mut future_ccm = ccm[..ccm.len() - 8].to_vec();
            future_ccm[4..8].copy_from_slice(&999u32.to_le_bytes());
            let cksum = fnv1a64(&future_ccm);
            future_ccm.extend_from_slice(&cksum.to_le_bytes());
            fs::write(golden_dir.join("future_version.ccm"), &future_ccm).unwrap();

            let mut cpl_body = Vec::new();
            cpl_body.extend_from_slice(CPL_MAGIC);
            write_u32(&mut cpl_body, FORMAT_VERSION);
            cpl_body.push(0u8);
            write_str(&mut cpl_body, "golden_app");
            write_str(&mut cpl_body, "0.1.0");
            write_str(&mut cpl_body, "main");
            write_u32(&mut cpl_body, 1);
            write_str(&mut cpl_body, "main");
            write_str(&mut cpl_body, "module main.\nmain(): i64 -> 42.\n");
            let mut cpl = cpl_body.clone();
            write_u64(&mut cpl, fnv1a64(&cpl_body));
            fs::write(golden_dir.join("sample.cpl"), &cpl).unwrap();

            let mut future_cpl_body = cpl_body;
            future_cpl_body[4..8].copy_from_slice(&999u32.to_le_bytes());
            let mut future_cpl = future_cpl_body.clone();
            write_u64(&mut future_cpl, fnv1a64(&future_cpl_body));
            fs::write(golden_dir.join("future_version.cpl"), &future_cpl).unwrap();
        }

        let raw_ccm = fs::read(golden_dir.join("sample.ccm"))
            .expect("missing golden sample.ccm; run with CEL_REGEN_GOLDEN=1 to generate");
        let (src, info) = decode_ucm(&raw_ccm, "golden_mod").unwrap();
        assert!(src.contains("42"));
        assert!(info.is_some());

        let raw_future_ccm = fs::read(golden_dir.join("future_version.ccm")).unwrap();
        let err = decode_ucm(&raw_future_ccm, "golden_mod").unwrap_err();
        assert!(err.contains("unsupported .ccm version 999"), "{err}");

        let loaded = load_package(&golden_dir.join("sample.cpl")).unwrap();
        assert_eq!(loaded.meta.app, "golden_app");
        assert_eq!(loaded.meta.entry, "main");
        assert_eq!(loaded.modules.len(), 1);

        let err = load_package(&golden_dir.join("future_version.cpl")).unwrap_err();
        assert!(err.contains("unsupported .ucp version 999"), "{err}");
    }
}
