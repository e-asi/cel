//! Precompiled `CCM2` binary module artifacts (`cbin/*.ccm`), `CPL2` / `CPS2`
//! fast pre-linked package archives (with 24B sorted `ModuleIndex`, 64B-aligned
//! `CCM2` payloads, `EXEC` pre-lowered fast-path, and SHA-256 integrity),
//! and `CELX1` self-cloning standalone single-file executables (`cel bundle-exe`).
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use celc_parser::ccm_codec::{
    anonymize_private_symbols, encode_ccm2_prepared, is_ccm2_bytes, peek_ccm2_summary, sha256,
    strip_srct_section, Ccm2EncodeInput, SymbolMap, COMPILER_ABI,
};
use celc_parser::Program;

use crate::config::ProjectConfig;
use crate::{load_ccm_memory_image, load_in_memory_native};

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

// Precompiled binary package magics (`CPL2` / `CPS2`).
pub const CPL2_MAGIC: &[u8; 4] = b"CPL2";
pub const CPS2_MAGIC: &[u8; 4] = b"CPS2";
pub const CPL2_VERSION: u16 = 2;
pub const FLAG_CPL2_EXECUTABLE: u16 = 1 << 0;
pub const FLAG_CPL2_HAS_NIF: u16 = 1 << 1;
pub const FLAG_CPL2_HAS_EXEC: u16 = 1 << 2;
pub const FLAG_CPL2_EXEC_IS_LINKED_AST: u16 = 1 << 3;
const CPL2_KNOWN_FLAGS: u16 = FLAG_CPL2_EXECUTABLE
    | FLAG_CPL2_HAS_NIF
    | FLAG_CPL2_HAS_EXEC
    | FLAG_CPL2_EXEC_IS_LINKED_AST;
const CPL2_HEADER_BYTES: usize = 40;
const CPL2_INDEX_ENTRY_BYTES: usize = 24;
const CPL2_DIGEST_BYTES: usize = 32;

// Self-cloning standalone executable trailer (`CELX1`).
pub const CELX1_TRAILER_MAGIC: &[u8; 8] = b"CELX1\0\r\n";
pub const CELX1_HEADER_VERSION: u32 = 1;
pub const CELX1_FOOTER_BYTES: usize = 64;
pub const CELX1_PAGE_ALIGN: usize = 4096;
pub const CELX1_FLAG_SERVICE: u32 = 1 << 0;
pub const CELX1_FLAG_NO_IO: u32 = 1 << 1;

#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    pub force: bool,
    pub deterministic: bool,
    /// Emit `LOCL` local variable slot table and reflection `debug_info`.
    pub debug_info: bool,
    /// Omit even the compact delta-encoded `LINE` table (`--strip-debug`).
    pub strip_debug: bool,
    /// Embed zlib-compressed original `.cer` source in `SRCT` (`--embed-source`).
    pub embed_source: bool,
    /// Disable private symbol erasure (`--keep-private-names`).
    pub keep_private_names: bool,
    /// Emit `<out_dir>/symbols.map` sidecar mapping `_fN`/`_TN` back to private names.
    pub emit_symbol_map: bool,
}

impl CompileOptions {
    fn metadata(&self, root: &Path, path: &Path, source: &str) -> serde_json::Value {
        let mut meta = serde_json::json!({
            "compiler": "celc-project",
            "version": env!("CARGO_PKG_VERSION"),
            "format": "ccm",
            "format_version": 2,
            "deterministic": self.deterministic,
            "debug_info": self.debug_info,
            "strip_debug": self.strip_debug,
            "embed_source": self.embed_source,
            "private_symbols_stripped": !self.keep_private_names,
            "source_fnv1a64": format!("{:016x}", fnv1a64(source.as_bytes()))
        });
        if !self.deterministic {
            let name = path
                .strip_prefix(root)
                .unwrap_or_else(|_| Path::new(path.file_name().unwrap_or_default()));
            meta["source"] = serde_json::Value::String(
                name.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
        meta
    }
}

#[derive(Clone, Debug, Default)]
pub struct PackOptions {
    pub executable: bool,
    /// Retain `SRCT` debug source inside packed `.ccm` payloads (default: `false`, auto-stripped).
    pub embed_source: bool,
    /// Bundle referenced external `<exe_dir>/lib/<feature>/cbin/*.ccm` modules into the archive.
    pub include_sdk_libs: bool,
    pub deterministic: bool,
    pub strip_debug: bool,
    pub keep_private_names: bool,
}

#[derive(Clone, Debug, Default)]
pub struct BundleExeOptions {
    pub base_binary: Option<PathBuf>,
    pub explicit_out: Option<PathBuf>,
    pub service_mode: bool,
    pub no_io: bool,
    pub strip_debug: bool,
    pub keep_private_names: bool,
    pub emit_symbol_map: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileReport {
    pub out_dir: PathBuf,
    pub total: usize,
    pub compiled: usize,
    pub cached: usize,
    pub modules: Vec<String>,
    pub symbol_map_path: Option<PathBuf>,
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
pub struct BundleExeReport {
    pub output: PathBuf,
    pub app: String,
    pub vsn: String,
    pub entry: String,
    pub module_count: usize,
    pub payload_offset: u64,
    pub payload_bytes: usize,
    pub total_bytes: usize,
    pub symbol_map_path: Option<PathBuf>,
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
pub enum PrelinkedImage {
    /// Pre-lowered synchronous Typed SSA MIR (`CEXE`), ready for direct Cranelift execution.
    SyncMir(Vec<u8>),
    /// Pre-linked binary `Program` (`CLNK`) for async / Actor applications.
    LinkedProgram(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct LoadedPackage {
    pub meta: PackageMeta,
    /// Precompiled `CCM2` binary modules keyed by module name.
    pub ccm_modules: BTreeMap<String, Vec<u8>>,
    /// Pre-linked `EXEC` fast-path execution image when embedded in `CPL2` / `CPS2`.
    pub exec_image: Option<PrelinkedImage>,
}

#[derive(Clone, Debug)]
pub struct EmbeddedCelx1 {
    pub package: LoadedPackage,
    pub flags: u32,
}

pub fn format_symbol_map_json(
    app: &str,
    vsn: &str,
    maps: &BTreeMap<String, SymbolMap>,
) -> Vec<u8> {
    let mut modules_obj = serde_json::Map::new();
    for (mod_name, sm) in maps {
        if sm.is_empty() {
            continue;
        }
        modules_obj.insert(
            mod_name.clone(),
            serde_json::json!({
                "functions": sm.functions,
                "types": sm.types,
            }),
        );
    }
    let doc = serde_json::json!({
        "version": 1,
        "app": app,
        "vsn": vsn,
        "modules": modules_obj,
    });
    serde_json::to_vec_pretty(&doc).unwrap_or_default()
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

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn read_u16(bytes: &[u8], pos: &mut usize) -> Result<u16, String> {
    let end = pos.checked_add(2).ok_or_else(|| "u16 offset overflow".to_owned())?;
    if end > bytes.len() {
        return Err("unexpected EOF reading u16".into());
    }
    let val = u16::from_le_bytes(bytes[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(val)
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

fn read_u64(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let end = pos.checked_add(8).ok_or_else(|| "u64 offset overflow".to_owned())?;
    if end > bytes.len() {
        return Err("unexpected EOF reading u64".into());
    }
    let val = u64::from_le_bytes(bytes[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(val)
}

fn read_str(bytes: &[u8], pos: &mut usize) -> Result<String, String> {
    let len = read_u32(bytes, pos)? as usize;
    let end = pos.checked_add(len).ok_or_else(|| "string length overflow".to_owned())?;
    if end > bytes.len() {
        return Err("unexpected EOF reading string".into());
    }
    let s = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|_| "invalid UTF-8 in artifact".to_owned())?;
    *pos = end;
    Ok(s.to_owned())
}

/// Way 2 (`cel compile`): Fetch missing dependencies if needed, then
/// perform incremental per-module compilation into `<out_dir>/<mod>.ccm` (`CCM2`).
pub fn compile_project(cfg: &ProjectConfig) -> Result<CompileReport, String> {
    compile_project_checked(cfg, |_| Ok(()))
}

/// Validate the linked entry before publishing any module cache updates.
pub fn compile_project_checked(
    cfg: &ProjectConfig,
    check: impl FnMut(Program) -> Result<(), String>,
) -> Result<CompileReport, String> {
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
        hash_bytes(&mut h1, &mut h2, dep.as_bytes());
        hash_bytes(&mut h1, &mut h2, &[0u8]);
        if let Some(src) = sources.get(dep) {
            total_bytes = total_bytes.saturating_add(src.len() as u64);
            hash_bytes(&mut h1, &mut h2, src.as_bytes());
        } else if let Some(std_digest) = crate::standard_module_digest(dep) {
            total_bytes = total_bytes.saturating_add(8);
            hash_bytes(&mut h1, &mut h2, &std_digest.to_le_bytes());
        }
        hash_bytes(&mut h1, &mut h2, &[0xffu8]);
    }
    format!("{h1:016x}{h2:016x}-{total_bytes:x}")
}

/// Incrementally typecheck all modules in a project using transitive dependency fingerprints.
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
        fs::read(&cache_path)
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

pub struct CompiledProjectArtifacts {
    pub report: CompileReport,
    pub ccm_modules: BTreeMap<String, Vec<u8>>,
    pub linked_entry: Option<Program>,
    pub reachable_modules: Vec<String>,
    pub symbol_maps: BTreeMap<String, SymbolMap>,
}

pub fn compile_with_options(
    cfg: &ProjectConfig,
    options: &CompileOptions,
    check: impl FnMut(Program) -> Result<(), String>,
) -> Result<CompileReport, String> {
    compile_project_artifacts(cfg, false, options, check).map(|a| a.report)
}

pub fn compile_project_artifacts(
    cfg: &ProjectConfig,
    require_entry: bool,
    options: &CompileOptions,
    mut check: impl FnMut(Program) -> Result<(), String>,
) -> Result<CompiledProjectArtifacts, String> {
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
    let mut cached_ccms: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut needs_write = Vec::new();

    // When emitting a symbol map, rebuild symbol mappings deterministically for all modules.
    let must_collect_symbols = options.emit_symbol_map && !options.keep_private_names;

    for (name, path) in &discovered {
        let source = fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let ccm_path = out_dir.join(format!("{name}.ccm"));
        let compile_meta = options.metadata(&cfg.root, path, &source);
        let src_digest = fnv1a64(source.as_bytes());
        let cache_hit = if !options.force && !must_collect_symbols {
            fs::read(&ccm_path).ok().filter(|raw| {
                if !is_ccm2_bytes(raw) {
                    return false;
                }
                let Ok((hdr, sign)) = peek_ccm2_summary(raw, Some(name)) else {
                    return false;
                };
                hdr.source_digest64 == src_digest
                    && serde_json::from_str::<serde_json::Value>(&sign.artifact_info_json)
                        .is_ok_and(|saved| saved.get("compile") == Some(&compile_meta))
            })
        } else {
            None
        };
        if let Some(raw_ccm) = cache_hit {
            cached += 1;
            cached_ccms.insert(name.clone(), raw_ccm);
        } else {
            compiled += 1;
            needs_write.push((name, ccm_path, path, compile_meta, src_digest));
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
        let mut dirty: HashSet<String> =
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
                    let ccm_path = out_dir.join(format!("{name}.ccm"));
                    let src = &sources[name];
                    let compile_meta = options.metadata(&cfg.root, path, src);
                    let src_digest = fnv1a64(src.as_bytes());
                    dirty.insert(name.clone());
                    cached_ccms.remove(name);
                    cached = cached.saturating_sub(1);
                    compiled += 1;
                    needs_write.push((name, ccm_path, path, compile_meta, src_digest));
                    changed = true;
                }
            }
        }
    }

    if require_entry && !sources.contains_key(&cfg.entry) {
        return Err(format!("missing package entry module {}", cfg.entry));
    }

    let mut parse_cache = super::ParsedModuleCache::default();
    let mut linked_entry: Option<Program> = None;
    let mut reachable_modules: Vec<String> = Vec::new();
    let mut entry_checked_as_app = false;
    if sources.contains_key(&cfg.entry) {
        match super::load_memory_image_cached(&sources, &cfg.entry, false, &mut parse_cache) {
            Ok((program, names)) => {
                check(program.clone())?;
                linked_entry = Some(program);
                reachable_modules = names;
                entry_checked_as_app = true;
            }
            Err(e) if require_entry || !e.0.contains("does not define fn main") => {
                return Err(e.0);
            }
            Err(_) => {
                // Pure library module (no `fn main`) compiled via `cel compile`:
                // fall through and validate it as a library root below.
            }
        }
    }
    for name in sources.keys() {
        if entry_checked_as_app && name == &cfg.entry {
            continue;
        }
        let (program, _) =
            super::load_memory_library_cached(&sources, name, &mut parse_cache)
                .map_err(|e| e.0)?;
        check(program)?;
    }

    let mut loader = super::Loader::from_sources_cached(&sources, &mut parse_cache);
    let mut ready = Vec::with_capacity(needs_write.len());
    let mut symbol_maps: BTreeMap<String, SymbolMap> = BTreeMap::new();

    for (name, output, path, compile_meta, src_digest) in needs_write {
        let source = &sources[name];
        for owner in &macro_refs[name.as_str()] {
            if owner != name && loader.module_exists(owner).map_err(|e| e.0)? {
                loader.visit(owner).map_err(|e| e.0)?;
            }
        }
        let (program, mod_macros) = if let Some(hit) = loader
            .parse_cache
            .as_deref()
            .and_then(|c| c.entries.get(name.as_str()).cloned())
        {
            hit
        } else {
            celc_parser::parse_module_file_with_macros(source, path, &loader.exported_macros)
                .map_err(|errors| {
                    format!(
                        "{name}: {}",
                        errors
                            .into_iter()
                            .map(|e| e.message)
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                })?
        };
        if program
            .module
            .as_ref()
            .is_some_and(|declared| declared != name)
        {
            return Err(format!(
                "module declaration does not match artifact name {name}: {}",
                path.display()
            ));
        }

        let strip_private = !options.keep_private_names;
        let (prepared_prog, sym_map) = if strip_private {
            anonymize_private_symbols(&program, name)
        } else {
            (program, SymbolMap::default())
        };
        if !sym_map.is_empty() {
            symbol_maps.insert(name.clone(), sym_map);
        }

        let mut info = super::module_info::describe(name, &prepared_prog).map_err(|e| e.0)?;
        info["compile"] = compile_meta;
        if options.debug_info && !options.strip_debug {
            info["debug_info"] = super::module_info::debug_info(&prepared_prog);
        }
        let info_json = info.to_string();
        let ref_mods = super::discovery::referenced_modules(&prepared_prog);
        let embedded_source = if options.embed_source {
            let compressed = celc_mir::zlib_compress(source.as_bytes())
                .map_err(|e| format!("cannot compress SRCT for {name}: {e}"))?;
            Some((source.len() as u32, compressed))
        } else {
            None
        };

        let ccm_bytes = encode_ccm2_prepared(
            &Ccm2EncodeInput {
                module_name: name,
                program: &prepared_prog,
                exported_macros: &mod_macros,
                macro_refs: &macro_refs[name.as_str()],
                referenced_modules: &ref_mods,
                artifact_info_json: &info_json,
                source_digest64: src_digest,
                deterministic: options.deterministic,
                include_line_table: !options.strip_debug,
                include_debug_locals: options.debug_info && !options.strip_debug,
                strip_private_symbols: strip_private,
                embedded_source,
            },
            &prepared_prog,
        );
        ready.push((output, name.clone(), ccm_bytes));
    }

    for (output, name, ccm_bytes) in ready {
        atomic_write_file(&output, "ccm", &ccm_bytes)?;
        cached_ccms.insert(name, ccm_bytes);
    }

    let symbol_map_path = if options.emit_symbol_map {
        let map_path = out_dir.join("symbols.map");
        let encoded = format_symbol_map_json(&cfg.app, &cfg.vsn, &symbol_maps);
        atomic_write_file(&map_path, "symmap", &encoded)?;
        Some(map_path)
    } else {
        None
    };

    Ok(CompiledProjectArtifacts {
        report: CompileReport {
            out_dir,
            total: discovered.len(),
            compiled,
            cached,
            modules: discovered.keys().cloned().collect(),
            symbol_map_path,
        },
        ccm_modules: cached_ccms,
        linked_entry,
        reachable_modules,
        symbol_maps,
    })
}

/// Compile a single `.cer` module source into `CCM2` bytecode in-process, resolving
/// peer module imports and `?mod::MACRO` dependencies against `directories`,
/// `in_memory_sources`, and `in_memory_ccm`, and running full semantic/MIR verification
/// via `check` before encoding the `.ccm` artifact.
#[allow(clippy::too_many_arguments)]
pub fn compile_single_module_ccm(
    module_hint: &str,
    root_hint: &Path,
    source_path: &Path,
    source: &str,
    directories: &[PathBuf],
    in_memory_sources: Option<&BTreeMap<String, String>>,
    in_memory_ccm: Option<&BTreeMap<String, Vec<u8>>>,
    options: &CompileOptions,
    mut check: impl FnMut(Program, HashSet<String>, Vec<String>) -> Result<(), String>,
) -> Result<(String, Vec<u8>), String> {
    let declared = super::discovery::declared_module_header(source);
    let module_name = if !module_hint.is_empty() {
        if !super::valid_module(module_hint) {
            return Err(format!("unsafe or invalid module name: {module_hint}"));
        }
        if let Some(decl) = declared {
            if decl != module_hint {
                return Err(format!(
                    "module declaration {decl:?} does not match expected module {module_hint}"
                ));
            }
        }
        module_hint.to_owned()
    } else if let Some(decl) = declared {
        if !super::valid_module(decl) {
            return Err(format!("unsafe or invalid module declaration: {decl}"));
        }
        decl.to_owned()
    } else if let Some(stem) = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| super::valid_module(s))
    {
        stem.to_owned()
    } else {
        return Err("cannot determine module name from source header or file path".into());
    };

    if super::is_standard_module(&module_name) || module_name.starts_with("std.") {
        return Err(format!("invalid or reserved standard library module name: {module_name}"));
    }

    let mut overlay_sources = in_memory_sources.cloned().unwrap_or_default();
    overlay_sources.insert(module_name.clone(), source.to_owned());
    let overlay_ccm: Option<BTreeMap<String, Vec<u8>>> = in_memory_ccm.map(|m| {
        let mut c = m.clone();
        c.remove(&module_name);
        c
    });

    let mut loader = super::Loader {
        root: None,
        directories: directories.to_vec(),
        in_memory: Some(&overlay_sources),
        in_memory_ccm: overlay_ccm.as_ref(),
        parse_cache: None,
        visiting: Default::default(),
        loaded: Default::default(),
        modules: Vec::new(),
        exported_macros: Default::default(),
        needs_module_info: false,
    };
    let resolved = loader.resolve(&module_name).map_err(|e| e.0)?.to_owned();
    loader.visit(&resolved).map_err(|e| e.0)?;
    if loader.needs_module_info {
        loader.finalize_module_info().map_err(|e| e.0)?;
    }
    let root_prog = &loader
        .modules
        .iter()
        .find(|m| m.name == resolved)
        .ok_or_else(|| "empty module".to_owned())?
        .program;
    let exports: HashSet<String> = root_prog
        .items
        .iter()
        .filter_map(|item| match item {
            celc_parser::Item::Function(f) if super::public_function(&resolved, f) => {
                Some(f.name.clone())
            }
            _ => None,
        })
        .collect();
    let linked_program =
        super::link_modules(&loader.modules, &resolved, false, Some(&resolved)).map_err(|e| e.0)?;
    let exported_macros_ctx = loader.exported_macros;
    let dependencies: Vec<String> = loader.modules.into_iter().map(|m| m.name).collect();
    check(linked_program, exports, dependencies)?;

    let parse_path = if options.deterministic || source_path.as_os_str().is_empty() {
        PathBuf::from(format!("{module_name}.cer"))
    } else {
        source_path.to_path_buf()
    };
    let (program, mod_macros) =
        celc_parser::parse_module_file_with_macros(source, &parse_path, &exported_macros_ctx)
            .map_err(|errors| {
                format!(
                    "{module_name}: {}",
                    errors
                        .into_iter()
                        .map(|e| e.message)
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            })?;
    if program
        .module
        .as_ref()
        .is_some_and(|decl| decl != &module_name)
    {
        return Err(format!(
            "module declaration {:?} does not match artifact name {module_name}",
            program.module
        ));
    }

    let strip_private = !options.keep_private_names;
    let (prepared_prog, _sym_map) = if strip_private {
        anonymize_private_symbols(&program, &module_name)
    } else {
        (program, SymbolMap::default())
    };
    let compile_meta = options.metadata(root_hint, &parse_path, source);
    let src_digest = fnv1a64(source.as_bytes());
    let mut info = super::module_info::describe(&module_name, &prepared_prog).map_err(|e| e.0)?;
    info["compile"] = compile_meta;
    if options.debug_info && !options.strip_debug {
        info["debug_info"] = super::module_info::debug_info(&prepared_prog);
    }
    let info_json = info.to_string();
    let ref_mods = super::discovery::referenced_modules(&prepared_prog);
    let macro_refs = super::discovery::scan_macro_module_refs(source);
    let embedded_source = if options.embed_source {
        let compressed = celc_mir::zlib_compress(source.as_bytes())
            .map_err(|e| format!("cannot compress SRCT for {module_name}: {e}"))?;
        Some((source.len() as u32, compressed))
    } else {
        None
    };

    let ccm_bytes = encode_ccm2_prepared(
        &Ccm2EncodeInput {
            module_name: &module_name,
            program: &prepared_prog,
            exported_macros: &mod_macros,
            macro_refs: &macro_refs,
            referenced_modules: &ref_mods,
            artifact_info_json: &info_json,
            source_digest64: src_digest,
            deterministic: options.deterministic,
            include_line_table: !options.strip_debug,
            include_debug_locals: options.debug_info && !options.strip_debug,
            strip_private_symbols: strip_private,
            embedded_source,
        },
        &prepared_prog,
    );
    Ok((module_name, ccm_bytes))
}

/// Collect any external `<exe_dir>/lib/<feature>/cbin/*.ccm` modules referenced
/// by `reachable_modules` so standalone `CPL2` / `CELX1` archives are self-contained.
pub fn collect_referenced_sdk_ccms(
    reachable_modules: &[String],
    project_ccms: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let sdk_dirs = crate::code_path::sdk_cbin_directories();
    if sdk_dirs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut extra = BTreeMap::new();
    for mod_name in reachable_modules {
        if project_ccms.contains_key(mod_name) || crate::is_standard_module(mod_name) {
            continue;
        }
        if let Some(found) = crate::code_path::which(&sdk_dirs, mod_name).map_err(|e| e.0)? {
            if found.extension().is_some_and(|e| e == "ccm") {
                let raw = fs::read(&found)
                    .map_err(|e| format!("cannot read SDK module {}: {e}", found.display()))?;
                if is_ccm2_bytes(&raw) {
                    extra.insert(mod_name.clone(), raw);
                }
            }
        }
    }
    Ok(extra)
}

/// Assemble a `CPL2` or `CPS2` binary package archive (40B header + Manifest +
/// sorted 24B `ModuleIndex` + 64B-aligned `CCM2` payloads + optional `EXEC`
/// fast-path image + 32B SHA-256). Automatically strips `SRCT` debug source
/// unless `embed_source == true`.
pub fn encode_cpl2_archive(
    cfg: &ProjectConfig,
    executable: bool,
    embed_source: bool,
    ccm_modules: &BTreeMap<String, Vec<u8>>,
    exec_image: Option<&PrelinkedImage>,
) -> Result<Vec<u8>, String> {
    let mut flags: u16 = 0;
    if executable {
        flags |= FLAG_CPL2_EXECUTABLE;
    }
    if !cfg.nifs.is_empty() {
        flags |= FLAG_CPL2_HAS_NIF;
    }
    if let Some(img) = exec_image {
        flags |= FLAG_CPL2_HAS_EXEC;
        if matches!(img, PrelinkedImage::LinkedProgram(_)) {
            flags |= FLAG_CPL2_EXEC_IS_LINKED_AST;
        }
    }

    // Prepare sorted entries by `(name_hash64, name)` for O(log N) binary search.
    let mut entries: Vec<(u64, &str, std::borrow::Cow<'_, [u8]>)> =
        Vec::with_capacity(ccm_modules.len());
    for (name, raw_ccm) in ccm_modules {
        let payload_ccm = if embed_source {
            std::borrow::Cow::Borrowed(raw_ccm.as_slice())
        } else {
            strip_srct_section(raw_ccm)?
        };
        entries.push((fnv1a64(name.as_bytes()), name.as_str(), payload_ccm));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    let mut payload = vec![0u8; CPL2_HEADER_BYTES];

    // 1. Manifest block + module name arena
    let manifest_offset = payload.len() as u32;
    write_str(&mut payload, &cfg.app);
    write_str(&mut payload, &cfg.vsn);
    write_str(&mut payload, &cfg.entry);
    write_str(&mut payload, crate::BUILD_TARGET);
    let mut name_spans: Vec<(u32, u32)> = Vec::with_capacity(entries.len());
    for (_, name, _) in &entries {
        let off = payload.len() as u32;
        payload.extend_from_slice(name.as_bytes());
        name_spans.push((off, name.len() as u32));
    }
    let manifest_len = (payload.len() as u32) - manifest_offset;

    // 2. Reserve ModuleIndex (`entries.len() * 24` bytes, 8-byte aligned)
    while !payload.len().is_multiple_of(8) {
        payload.push(0);
    }
    let index_offset = payload.len() as u32;
    let index_len = (entries.len() * CPL2_INDEX_ENTRY_BYTES) as u32;
    payload.resize(payload.len() + (index_len as usize), 0u8);

    // 3. Emit 64-byte-aligned CCM2 payloads and populate ModuleIndex
    let mut ccm_spans: Vec<(u32, u32)> = Vec::with_capacity(entries.len());
    for (_, _, ccm_bytes) in &entries {
        let aligned = (payload.len() + 63) & !63;
        payload.resize(aligned, 0u8);
        let ccm_off = payload.len() as u32;
        let ccm_len = ccm_bytes.len() as u32;
        payload.extend_from_slice(ccm_bytes);
        ccm_spans.push((ccm_off, ccm_len));
    }
    for (i, (hash64, _, _)) in entries.iter().enumerate() {
        let slot = (index_offset as usize) + i * CPL2_INDEX_ENTRY_BYTES;
        let (name_off, name_len) = name_spans[i];
        let (ccm_off, ccm_len) = ccm_spans[i];
        payload[slot..slot + 8].copy_from_slice(&hash64.to_le_bytes());
        payload[slot + 8..slot + 12].copy_from_slice(&name_off.to_le_bytes());
        payload[slot + 12..slot + 16].copy_from_slice(&name_len.to_le_bytes());
        payload[slot + 16..slot + 20].copy_from_slice(&ccm_off.to_le_bytes());
        payload[slot + 20..slot + 24].copy_from_slice(&ccm_len.to_le_bytes());
    }

    // 4. Optional `EXEC` pre-linked fast-path execution image
    let (exec_offset, exec_len) = match exec_image {
        Some(PrelinkedImage::SyncMir(bytes) | PrelinkedImage::LinkedProgram(bytes)) => {
            while !payload.len().is_multiple_of(8) {
                payload.push(0);
            }
            let off = payload.len() as u32;
            let len = bytes.len() as u32;
            payload.extend_from_slice(bytes);
            (off, len)
        }
        None => (0u32, 0u32),
    };

    // 5. Fill 40-byte Header
    let magic = if executable { CPS2_MAGIC } else { CPL2_MAGIC };
    payload[0..4].copy_from_slice(magic);
    payload[4..6].copy_from_slice(&CPL2_VERSION.to_le_bytes());
    payload[6..8].copy_from_slice(&flags.to_le_bytes());
    payload[8..12].copy_from_slice(&COMPILER_ABI.to_le_bytes());
    payload[12..16].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    payload[16..20].copy_from_slice(&manifest_offset.to_le_bytes());
    payload[20..24].copy_from_slice(&manifest_len.to_le_bytes());
    payload[24..28].copy_from_slice(&index_offset.to_le_bytes());
    payload[28..32].copy_from_slice(&index_len.to_le_bytes());
    payload[32..36].copy_from_slice(&exec_offset.to_le_bytes());
    payload[36..40].copy_from_slice(&exec_len.to_le_bytes());

    // 6. Append 32-byte SHA-256 package digest
    let digest = sha256(&payload);
    payload.extend_from_slice(&digest);
    Ok(payload)
}

fn resolve_dist_output(
    cfg: &ProjectConfig,
    executable: bool,
    explicit_out: Option<&Path>,
) -> Result<PathBuf, String> {
    if Path::new(&cfg.dist_dir).is_absolute()
        || Path::new(&cfg.dist_dir)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "unsafe dist_dir path '{}': must be relative without '..'",
            cfg.dist_dir.display()
        ));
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
                || stem.chars().any(|c| {
                    matches!(
                        c,
                        '/' | '\\' | '\0' | '"' | '&' | '|' | '<' | '>' | '%' | '\r' | '\n'
                    )
                })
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
    Ok(output)
}

/// Ways 3 & 4 (`cel pack` / `cel escriptize`).
pub fn pack_project(
    cfg: &ProjectConfig,
    executable: bool,
    explicit_out: Option<&Path>,
) -> Result<PackReport, String> {
    pack_project_checked(cfg, executable, explicit_out, |_| Ok(()))
}

pub fn pack_project_checked(
    cfg: &ProjectConfig,
    executable: bool,
    explicit_out: Option<&Path>,
    check: impl FnMut(Program) -> Result<(), String>,
) -> Result<PackReport, String> {
    let pack_opts = PackOptions {
        executable,
        deterministic: true,
        ..Default::default()
    };
    pack_project_with_options(cfg, &pack_opts, explicit_out, check, |_| Ok(None))
}

pub fn pack_project_with_options(
    cfg: &ProjectConfig,
    pack_opts: &PackOptions,
    explicit_out: Option<&Path>,
    check: impl FnMut(Program) -> Result<(), String>,
    build_exec: impl FnOnce(&Program) -> Result<Option<PrelinkedImage>, String>,
) -> Result<PackReport, String> {
    let compile_opts = CompileOptions {
        force: false,
        deterministic: pack_opts.deterministic,
        debug_info: false,
        strip_debug: pack_opts.strip_debug,
        embed_source: pack_opts.embed_source,
        keep_private_names: pack_opts.keep_private_names,
        emit_symbol_map: false,
    };
    let mut artifacts = compile_project_artifacts(cfg, true, &compile_opts, check)?;
    if artifacts.ccm_modules.contains_key(super::OBSERVER_ASSET_NAME) {
        return Err("std.observer_assets is reserved for the runtime Observer frontend".into());
    }
    if pack_opts.include_sdk_libs {
        let extra = collect_referenced_sdk_ccms(&artifacts.reachable_modules, &artifacts.ccm_modules)?;
        for (k, v) in extra {
            artifacts.ccm_modules.entry(k).or_insert(v);
        }
    }
    let exec_image = match artifacts.linked_entry.as_ref() {
        Some(linked) => build_exec(linked)?,
        None => None,
    };

    let output = resolve_dist_output(cfg, pack_opts.executable, explicit_out)?;
    let payload = encode_cpl2_archive(
        cfg,
        pack_opts.executable,
        pack_opts.embed_source,
        &artifacts.ccm_modules,
        exec_image.as_ref(),
    )?;

    let mut final_bytes = Vec::with_capacity(payload.len() + 32);
    if pack_opts.executable {
        final_bytes.extend_from_slice(b"#!/usr/bin/env cel\n");
    }
    final_bytes.extend_from_slice(&payload);

    atomic_write_file(
        &output,
        if pack_opts.executable { "cps" } else { "cpl" },
        &final_bytes,
    )?;

    #[cfg(unix)]
    if pack_opts.executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&output, fs::Permissions::from_mode(0o755));
    }

    let launcher = if pack_opts.executable && cfg!(windows) {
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
        module_count: artifacts.ccm_modules.len(),
        bytes: final_bytes.len(),
        executable: pack_opts.executable,
    })
}

/// Strip an existing `CELX1` payload & footer from a base binary if `base_bytes`
/// is itself an already-bundled standalone executable.
pub fn extract_clean_base_binary(base_bytes: &[u8]) -> &[u8] {
    if base_bytes.len() >= CELX1_FOOTER_BYTES {
        let footer = &base_bytes[base_bytes.len() - CELX1_FOOTER_BYTES..];
        if &footer[56..64] == CELX1_TRAILER_MAGIC {
            let payload_off = u64::from_le_bytes(footer[0..8].try_into().unwrap()) as usize;
            let payload_len = u64::from_le_bytes(footer[8..16].try_into().unwrap()) as usize;
            let ver = u32::from_le_bytes(footer[20..24].try_into().unwrap());
            if ver == CELX1_HEADER_VERSION
                && payload_off > 0
                && payload_off
                    .checked_add(payload_len)
                    .and_then(|end| end.checked_add(CELX1_FOOTER_BYTES))
                    == Some(base_bytes.len())
            {
                return &base_bytes[..payload_off];
            }
        }
    }
    base_bytes
}

/// Build a zero-dependency standalone executable (`cel bundle-exe`) by cloning
/// `cel` itself (`current_exe()` or `--base-binary`), 4096-byte page-aligning,
/// appending a tree-shaken `CPL2` archive (including any referenced
/// `<exe_dir>/lib/<feature>/cbin/*.ccm` modules), and writing the 64-byte `CELX1` Footer.
pub fn bundle_standalone_exe(
    cfg: &ProjectConfig,
    opts: &BundleExeOptions,
    check: impl FnMut(Program) -> Result<(), String>,
    build_exec: impl FnOnce(&Program) -> Result<Option<PrelinkedImage>, String>,
) -> Result<BundleExeReport, String> {
    let compile_opts = CompileOptions {
        force: false,
        deterministic: true,
        debug_info: false,
        strip_debug: opts.strip_debug,
        embed_source: false,
        keep_private_names: opts.keep_private_names,
        emit_symbol_map: opts.emit_symbol_map,
    };
    let artifacts = compile_project_artifacts(cfg, true, &compile_opts, check)?;
    if artifacts.ccm_modules.contains_key(super::OBSERVER_ASSET_NAME) {
        return Err("std.observer_assets is reserved for the runtime Observer frontend".into());
    }

    // Tree-shake to modules reachable from `cfg.entry` + referenced external SDK feature `cbin`s.
    let reachable_set: HashSet<&str> = artifacts.reachable_modules.iter().map(String::as_str).collect();
    let mut bundled_ccms: BTreeMap<String, Vec<u8>> = artifacts
        .ccm_modules
        .into_iter()
        .filter(|(name, _)| reachable_set.is_empty() || reachable_set.contains(name.as_str()))
        .collect();
    let sdk_extra = collect_referenced_sdk_ccms(&artifacts.reachable_modules, &bundled_ccms)?;
    for (k, v) in sdk_extra {
        bundled_ccms.entry(k).or_insert(v);
    }

    let exec_image = match artifacts.linked_entry.as_ref() {
        Some(linked) => build_exec(linked)?,
        None => None,
    };
    let cpl2_bytes = encode_cpl2_archive(cfg, true, false, &bundled_ccms, exec_image.as_ref())?;

    let base_path = match &opts.base_binary {
        Some(p) => p.clone(),
        None => std::env::current_exe()
            .map_err(|e| format!("cannot locate running cel binary for self-cloning: {e}"))?,
    };
    let raw_base = fs::read(&base_path)
        .map_err(|e| format!("cannot read base binary {}: {e}", base_path.display()))?;
    let clean_base = extract_clean_base_binary(&raw_base);

    let output = match &opts.explicit_out {
        Some(p) => p.clone(),
        None => {
            if Path::new(&cfg.dist_dir).is_absolute()
                || Path::new(&cfg.dist_dir)
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "unsafe dist_dir path '{}': must be relative without '..'",
                    cfg.dist_dir.display()
                ));
            }
            let dist_dir = cfg.root.join(&cfg.dist_dir);
            fs::create_dir_all(&dist_dir)
                .map_err(|e| format!("cannot create {}: {e}", dist_dir.display()))?;
            let stem = cfg.escript_name.as_deref().unwrap_or(&cfg.app);
            let bin_is_pe = clean_base.starts_with(b"MZ");
            if bin_is_pe && !stem.ends_with(".exe") {
                dist_dir.join(format!("{stem}.exe"))
            } else {
                dist_dir.join(stem)
            }
        }
    };
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }

    let payload_offset = clean_base.len().div_ceil(CELX1_PAGE_ALIGN) * CELX1_PAGE_ALIGN;
    let payload_len = cpl2_bytes.len();
    let payload_sha = sha256(&cpl2_bytes);
    let mut celx_flags: u32 = 0;
    if opts.service_mode {
        celx_flags |= CELX1_FLAG_SERVICE;
    }
    if opts.no_io {
        celx_flags |= CELX1_FLAG_NO_IO;
    }

    let total_bytes = payload_offset + payload_len + CELX1_FOOTER_BYTES;
    let mut exe_bytes = Vec::with_capacity(total_bytes);
    exe_bytes.extend_from_slice(clean_base);
    exe_bytes.resize(payload_offset, 0u8);
    exe_bytes.extend_from_slice(&cpl2_bytes);

    let mut footer = [0u8; CELX1_FOOTER_BYTES];
    footer[0..8].copy_from_slice(&(payload_offset as u64).to_le_bytes());
    footer[8..16].copy_from_slice(&(payload_len as u64).to_le_bytes());
    footer[16..20].copy_from_slice(&celx_flags.to_le_bytes());
    footer[20..24].copy_from_slice(&CELX1_HEADER_VERSION.to_le_bytes());
    footer[24..56].copy_from_slice(&payload_sha);
    footer[56..64].copy_from_slice(CELX1_TRAILER_MAGIC);
    exe_bytes.extend_from_slice(&footer);
    debug_assert_eq!(exe_bytes.len(), total_bytes);

    atomic_write_file(&output, "celx1", &exe_bytes)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&output, fs::Permissions::from_mode(0o755));
    }

    #[cfg(target_os = "macos")]
    {
        // Re-sign Mach-O binary ad-hoc on Apple Silicon if native Mach-O header detected.
        let is_macho = matches!(
            clean_base.get(..4),
            Some([0xCF, 0xFA, 0xED, 0xFE] | [0xFE, 0xED, 0xFA, 0xCF] | [0xCA, 0xFE, 0xBA, 0xBE])
        );
        if is_macho {
            let _ = std::process::Command::new("codesign")
                .args(["-f", "-s", "-"])
                .arg(&output)
                .status();
        }
    }

    Ok(BundleExeReport {
        output,
        app: cfg.app.clone(),
        vsn: cfg.vsn.clone(),
        entry: cfg.entry.clone(),
        module_count: bundled_ccms.len(),
        payload_offset: payload_offset as u64,
        payload_bytes: payload_len,
        total_bytes,
        symbol_map_path: artifacts.report.symbol_map_path,
    })
}

/// Inspect any binary file on disk for an embedded `CELX1` standalone trailer.
/// Returns `Ok(None)` in `< 0.1 ms` (single 64-byte tail seek) for normal toolchain binaries.
pub fn inspect_celx1_file(exe_path: &Path) -> Result<Option<EmbeddedCelx1>, String> {
    let mut file =
        fs::File::open(exe_path).map_err(|e| format!("cannot open {}: {e}", exe_path.display()))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", exe_path.display()))?
        .len();
    if file_len < (CELX1_FOOTER_BYTES + CPL2_HEADER_BYTES + CPL2_DIGEST_BYTES) as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(CELX1_FOOTER_BYTES as i64)))
        .map_err(|e| e.to_string())?;
    let mut footer = [0u8; CELX1_FOOTER_BYTES];
    file.read_exact(&mut footer).map_err(|e| e.to_string())?;
    if &footer[56..64] != CELX1_TRAILER_MAGIC {
        return Ok(None);
    }
    let payload_offset = u64::from_le_bytes(footer[0..8].try_into().unwrap());
    let payload_len = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let flags = u32::from_le_bytes(footer[16..20].try_into().unwrap());
    let header_ver = u32::from_le_bytes(footer[20..24].try_into().unwrap());
    if header_ver != CELX1_HEADER_VERSION {
        return Err(format!("unsupported CELX1 trailer version {header_ver}"));
    }
    let expected_end = payload_offset
        .checked_add(payload_len)
        .and_then(|end| end.checked_add(CELX1_FOOTER_BYTES as u64))
        .ok_or("CELX1 trailer offset overflow")?;
    if expected_end != file_len || payload_len > 512 * 1024 * 1024 {
        return Err("corrupted CELX1 standalone executable trailer bounds".into());
    }
    file.seek(SeekFrom::Start(payload_offset))
        .map_err(|e| e.to_string())?;
    let mut payload = vec![0u8; payload_len as usize];
    file.read_exact(&mut payload).map_err(|e| e.to_string())?;
    if sha256(&payload) != footer[24..56] {
        return Err("corrupted CELX1 standalone payload SHA-256 checksum".into());
    }
    let package = load_package_bytes(&payload, exe_path)?;
    Ok(Some(EmbeddedCelx1 { package, flags }))
}

/// Fast boot-time self-check executed at the very start of `cel`'s `main()`.
pub fn detect_embedded_celx1() -> Result<Option<EmbeddedCelx1>, String> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(None);
    };
    inspect_celx1_file(&exe)
}

fn is_package_magic(magic: &[u8]) -> bool {
    magic == CPL2_MAGIC || magic == CPS2_MAGIC
}

/// Detect whether a byte slice starts with a `.cpl` / `.cps` (`CPL2` / `CPS2`) header.
pub fn is_package_bytes(bytes: &[u8]) -> bool {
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

fn decode_cpl2_bytes(payload: &[u8], origin: &Path) -> Result<LoadedPackage, String> {
    if payload.len() < CPL2_HEADER_BYTES + CPL2_DIGEST_BYTES {
        return Err(format!("truncated CPL2 package: {}", origin.display()));
    }
    let (body, stored_digest) = payload.split_at(payload.len() - CPL2_DIGEST_BYTES);
    if sha256(body) != stored_digest {
        return Err(format!(
            "corrupted CPL2 package SHA-256 checksum: {}",
            origin.display()
        ));
    }
    let mut pos = 4usize;
    let version = read_u16(body, &mut pos)?;
    if version != CPL2_VERSION {
        return Err(format!("unsupported .cpl/.cps version {version}"));
    }
    let flags = read_u16(body, &mut pos)?;
    if flags & !CPL2_KNOWN_FLAGS != 0 {
        return Err(format!("unsupported .cpl/.cps flags: 0x{flags:04x}"));
    }
    let abi = read_u32(body, &mut pos)?;
    if abi != COMPILER_ABI {
        return Err(format!(
            "incompatible package compiler ABI 0x{abi:08x} (expected 0x{COMPILER_ABI:08x})"
        ));
    }
    let module_count = read_u32(body, &mut pos)? as usize;
    let manifest_offset = read_u32(body, &mut pos)? as usize;
    let manifest_len = read_u32(body, &mut pos)? as usize;
    let index_offset = read_u32(body, &mut pos)? as usize;
    let index_len = read_u32(body, &mut pos)? as usize;
    let exec_offset = read_u32(body, &mut pos)? as usize;
    let exec_len = read_u32(body, &mut pos)? as usize;

    let manifest_end = manifest_offset
        .checked_add(manifest_len)
        .ok_or("CPL2 manifest overflow")?;
    if manifest_offset < CPL2_HEADER_BYTES || manifest_end > body.len() {
        return Err("CPL2 manifest out of bounds".into());
    }
    let mut mpos = manifest_offset;
    let app = read_str(body, &mut mpos)?;
    let vsn = read_str(body, &mut mpos)?;
    let entry = read_str(body, &mut mpos)?;
    let _target = read_str(body, &mut mpos)?;
    if mpos > manifest_end {
        return Err("CPL2 manifest string overrun".into());
    }

    let expected_index_len = module_count
        .checked_mul(CPL2_INDEX_ENTRY_BYTES)
        .ok_or("CPL2 index size overflow")?;
    let index_end = index_offset
        .checked_add(index_len)
        .ok_or("CPL2 index range overflow")?;
    if index_len != expected_index_len || index_offset < manifest_end || index_end > body.len() {
        return Err("invalid module count or index bounds in CPL2 package".into());
    }

    let mut ccm_modules = BTreeMap::new();
    let mut module_names = Vec::with_capacity(module_count);
    let mut max_ccm_end = index_end;
    for i in 0..module_count {
        let mut ipos = index_offset + i * CPL2_INDEX_ENTRY_BYTES;
        let stored_hash = read_u64(body, &mut ipos)?;
        let name_off = read_u32(body, &mut ipos)? as usize;
        let name_len = read_u32(body, &mut ipos)? as usize;
        let ccm_off = read_u32(body, &mut ipos)? as usize;
        let ccm_len = read_u32(body, &mut ipos)? as usize;

        let name_end = name_off.checked_add(name_len).ok_or("CPL2 name overflow")?;
        if name_off < mpos || name_end > manifest_end {
            return Err("CPL2 module name out of manifest bounds".into());
        }
        let name = std::str::from_utf8(&body[name_off..name_end])
            .map_err(|_| "invalid UTF-8 module name in CPL2")?
            .to_owned();
        if fnv1a64(name.as_bytes()) != stored_hash {
            return Err(format!("CPL2 module index hash mismatch for `{name}`"));
        }
        let ccm_end = ccm_off.checked_add(ccm_len).ok_or("CPL2 ccm range overflow")?;
        if ccm_off < index_end || !ccm_off.is_multiple_of(64) || ccm_end > body.len() {
            return Err(format!("CPL2 unaligned or out-of-bounds CCM2 payload for `{name}`"));
        }
        let ccm_slice = &body[ccm_off..ccm_end];
        if !is_ccm2_bytes(ccm_slice) {
            return Err(format!("CPL2 entry `{name}` is not a valid CCM2 module"));
        }
        if ccm_modules.insert(name.clone(), ccm_slice.to_vec()).is_some() {
            return Err(format!("duplicate module `{name}` in CPL2 package"));
        }
        if ccm_end > max_ccm_end {
            max_ccm_end = ccm_end;
        }
        module_names.push(name);
    }

    let exec_image = if (flags & FLAG_CPL2_HAS_EXEC) != 0 {
        let exec_end = exec_offset
            .checked_add(exec_len)
            .ok_or("CPL2 EXEC range overflow")?;
        if exec_len == 0 || exec_offset < max_ccm_end || exec_end != body.len() {
            return Err("CPL2 EXEC section out of bounds or unexpected trailing bytes".into());
        }
        let raw_exec = body[exec_offset..exec_end].to_vec();
        if (flags & FLAG_CPL2_EXEC_IS_LINKED_AST) != 0 {
            Some(PrelinkedImage::LinkedProgram(raw_exec))
        } else {
            Some(PrelinkedImage::SyncMir(raw_exec))
        }
    } else {
        if exec_offset != 0 || exec_len != 0 || body.len() != max_ccm_end {
            return Err("unexpected trailing bytes in CPL2 package".into());
        }
        None
    };

    Ok(LoadedPackage {
        meta: PackageMeta {
            app,
            vsn,
            entry,
            executable: (flags & FLAG_CPL2_EXECUTABLE) != 0,
            module_names,
        },
        ccm_modules,
        exec_image,
    })
}

/// Parse an in-memory `.cpl` / `.cps` (`CPL2` / `CPS2`) byte buffer.
pub fn load_package_bytes(raw: &[u8], origin: &Path) -> Result<LoadedPackage, String> {
    let payload = strip_shebang(raw);
    if payload.len() < CPL2_HEADER_BYTES + CPL2_DIGEST_BYTES || !is_package_magic(&payload[..4]) {
        return Err(format!("invalid cel package header: {}", origin.display()));
    }
    decode_cpl2_bytes(payload, origin)
}

/// Load and verify a `.cpl` / `.cps` single-file package from disk.
pub fn load_package(path: &Path) -> Result<LoadedPackage, String> {
    let raw = fs::read(path).map_err(|e| format!("cannot read package {}: {e}", path.display()))?;
    load_package_bytes(&raw, path)
}

/// Link a `.cpl` / `.cps` package directly in memory for VM execution (or optional `entry_override`).
pub fn link_package(path: &Path, entry_override: Option<&str>) -> Result<(Program, PackageMeta), String> {
    let pkg = load_package(path)?;
    let entry = entry_override.unwrap_or(&pkg.meta.entry);
    if entry_override.is_none() {
        if let Some(PrelinkedImage::LinkedProgram(raw)) = &pkg.exec_image {
            let program = celc_parser::ccm_codec::decode_linked_program_blob(raw)?;
            return Ok((program, pkg.meta));
        }
    }
    let (program, _) = load_ccm_memory_image(&pkg.ccm_modules, entry, false).map_err(|e| e.0)?;
    Ok((program, pkg.meta))
}

/// Link a project configured by `cel.config` / `rebar.config` / `Emakefile`.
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
mod cpl2_security_tests {
    use super::*;
    use celc_parser::ccm_codec::decode_ccm2;

    fn seal_cpl2(mut body: Vec<u8>) -> Vec<u8> {
        let digest = sha256(&body);
        body.extend_from_slice(&digest);
        body
    }

    fn make_valid_ccm2(module_name: &str, src: &str) -> Vec<u8> {
        let (prog, macros) = celc_parser::parse_module_file_with_macros(
            src,
            Path::new(&format!("{module_name}.cer")),
            &Default::default(),
        )
        .unwrap();
        let (anon_prog, _) = anonymize_private_symbols(&prog, module_name);
        encode_ccm2_prepared(
            &Ccm2EncodeInput {
                module_name,
                program: &prog,
                exported_macros: &macros,
                macro_refs: &[],
                referenced_modules: &[],
                artifact_info_json: "{\"format\":\"ccm\",\"format_version\":2}",
                source_digest64: fnv1a64(src.as_bytes()),
                deterministic: true,
                include_line_table: true,
                include_debug_locals: false,
                strip_private_symbols: true,
                embedded_source: None,
            },
            &anon_prog,
        )
    }

    fn make_valid_cpl2(app: &str, vsn: &str, entry: &str, mod_name: &str, ccm: &[u8]) -> Vec<u8> {
        let mut cfg = ProjectConfig::default_for(Path::new("."));
        cfg.app = app.to_owned();
        cfg.vsn = vsn.to_owned();
        cfg.entry = entry.to_owned();
        let mut map = BTreeMap::new();
        map.insert(mod_name.to_owned(), ccm.to_vec());
        encode_cpl2_archive(&cfg, false, false, &map, None).unwrap()
    }

    #[test]
    fn ccm2_checks_identity_version_lengths_and_sha256_and_rejects_legacy_magics() {
        let current = make_valid_ccm2("golden_mod", "module golden_mod.\nexport [main/0].\nmain(): i64 -> 42.\n");
        let decoded = decode_ccm2(&current, Some("golden_mod")).unwrap();
        assert_eq!(decoded.header.module_name, "golden_mod");
        assert!(decode_ccm2(&current, Some("other")).is_err());
        for length in 0..current.len() {
            assert!(decode_ccm2(&current[..length], Some("golden_mod")).is_err());
        }
        let mut tampered = current.clone();
        *tampered.last_mut().unwrap() ^= 0x01;
        assert!(decode_ccm2(&tampered, Some("golden_mod")).is_err());
        let mut legacy = current.clone();
        legacy[0..4].copy_from_slice(b"CCM1");
        assert!(decode_ccm2(&legacy, Some("golden_mod")).is_err());
        legacy[0..4].copy_from_slice(b"UCM1");
        assert!(decode_ccm2(&legacy, Some("golden_mod")).is_err());
    }

    #[test]
    fn cpl2_rejects_legacy_magics_unknown_flags_excessive_count_duplicate_and_trailing_bytes() {
        let ccm = make_valid_ccm2("main", "module main.\nexport [main/0].\nmain(): i64 -> 1.\n");
        let valid = make_valid_cpl2("app", "1.0.0", "main", "main", &ccm);
        let origin = Path::new("test.cpl");
        assert!(load_package_bytes(&valid, origin).is_ok());

        for magic in [b"CPL1", b"CPS1", b"UCP1"] {
            let mut old = valid[..valid.len() - 32].to_vec();
            old[0..4].copy_from_slice(magic);
            let sealed = seal_cpl2(old);
            assert!(!is_package_bytes(&sealed));
            assert!(load_package_bytes(&sealed, origin).is_err());
        }

        let mut bad_flags = valid[..valid.len() - 32].to_vec();
        bad_flags[6..8].copy_from_slice(&0x8000u16.to_le_bytes());
        assert!(load_package_bytes(&seal_cpl2(bad_flags), origin)
            .unwrap_err()
            .contains("unsupported .cpl/.cps flags"));

        let mut bad_count = valid[..valid.len() - 32].to_vec();
        bad_count[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(load_package_bytes(&seal_cpl2(bad_count), origin)
            .unwrap_err()
            .contains("index"));

        let mut trailing = valid[..valid.len() - 32].to_vec();
        trailing.push(0xFF);
        assert!(load_package_bytes(&seal_cpl2(trailing), origin)
            .unwrap_err()
            .contains("trailing bytes"));
    }

    #[test]
    fn compile_and_pack_emit_ccm2_cpl2_cps2_and_celx1_without_plaintext_or_observer_html() {
        let dir = std::env::temp_dir().join(format!("cel-bundle-v2-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("cel.config"),
            "{app, sample}.\n{vsn, \"0.1.0\"}.\n{entry, main}.\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/main.cer"),
            "module main.\nexport [main/0].\n// top-secret comment\nsecret_pricing_formula(x: i64): i64 -> x + 40.\nmain(): i64 -> secret_pricing_formula(2).\n",
        )
        .unwrap();

        let cfg = ProjectConfig::load(&dir).unwrap();
        assert_eq!(cfg.out_dir, PathBuf::from("cbin"));

        let comp = compile_with_options(
            &cfg,
            &CompileOptions {
                emit_symbol_map: true,
                ..Default::default()
            },
            |_| Ok(()),
        )
        .unwrap();
        let ccm_bytes = fs::read(dir.join("cbin/main.ccm")).unwrap();
        assert!(ccm_bytes.starts_with(b"CCM2"));
        assert!(!ccm_bytes
            .windows(b"secret_pricing_formula".len())
            .any(|w| w == b"secret_pricing_formula"));
        assert!(!ccm_bytes
            .windows(b"top-secret".len())
            .any(|w| w == b"top-secret"));
        assert_eq!(comp.compiled, 1);
        let sym_map_text = fs::read_to_string(dir.join("cbin/symbols.map")).unwrap();
        assert!(sym_map_text.contains("secret_pricing_formula"));
        assert!(sym_map_text.contains("_f0"));

        let lib_pkg = pack_project(&cfg, false, None).unwrap();
        assert_eq!(lib_pkg.output, cfg.root.join("dist/sample.cpl"));
        assert!(!lib_pkg.executable);
        let raw_cpl = fs::read(&lib_pkg.output).unwrap();
        assert!(raw_cpl.starts_with(b"CPL2"));
        assert!(raw_cpl.len() < 2048, "unexpected cpl size: {}", raw_cpl.len());
        assert!(!raw_cpl
            .windows(b"std.observer_assets".len())
            .any(|w| w == b"std.observer_assets"));
        let loaded_lib = load_package(&lib_pkg.output).unwrap();
        assert_eq!(loaded_lib.meta.app, "sample");
        assert!(!loaded_lib.meta.executable);
        assert_eq!(loaded_lib.ccm_modules.len(), 1);

        let script_pkg = pack_project(&cfg, true, None).unwrap();
        assert_eq!(script_pkg.output, cfg.root.join("dist/sample.cps"));
        assert!(script_pkg.executable);
        let raw_cps = fs::read(&script_pkg.output).unwrap();
        assert!(raw_cps.starts_with(b"#!/usr/bin/env cel\nCPS2"));
        let loaded_cps = load_package(&script_pkg.output).unwrap();
        assert!(loaded_cps.meta.executable);

        let fake_base = dir.join("fake-cel-base");
        fs::write(&fake_base, vec![0x7Fu8; 5000]).unwrap();
        let exe_out = dir.join("dist/sample-standalone");
        let exe_rep = bundle_standalone_exe(
            &cfg,
            &BundleExeOptions {
                base_binary: Some(fake_base),
                explicit_out: Some(exe_out.clone()),
                ..Default::default()
            },
            |_| Ok(()),
            |linked| {
                Ok(Some(PrelinkedImage::LinkedProgram(
                    celc_parser::ccm_codec::encode_linked_program_blob(linked, true, true),
                )))
            },
        )
        .unwrap();
        assert_eq!(exe_rep.payload_offset, 8192);
        let embedded = inspect_celx1_file(&exe_out).unwrap().expect("detected CELX1");
        assert_eq!(embedded.package.meta.app, "sample");
        assert!(embedded.package.exec_image.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compat_golden_ccm_and_cpl() {
        let golden_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/compat/golden/v1");
        let regen = std::env::var("CEL_REGEN_GOLDEN").as_deref() == Ok("1");
        if regen {
            fs::create_dir_all(&golden_dir).unwrap();
            let ccm = make_valid_ccm2("golden_mod", "module golden_mod.\nexport [main/0].\nmain(): i64 -> 42.\n");
            fs::write(golden_dir.join("sample.ccm"), &ccm).unwrap();

            let mut future_ccm_body = ccm[..ccm.len() - 32].to_vec();
            future_ccm_body[4..6].copy_from_slice(&999u16.to_le_bytes());
            fs::write(golden_dir.join("future_version.ccm"), seal_cpl2(future_ccm_body)).unwrap();

            let main_ccm = make_valid_ccm2("main", "module main.\nexport [main/0].\nmain(): i64 -> 42.\n");
            let cpl = make_valid_cpl2("golden_app", "0.1.0", "main", "main", &main_ccm);
            fs::write(golden_dir.join("sample.cpl"), &cpl).unwrap();

            let mut future_cpl_body = cpl[..cpl.len() - 32].to_vec();
            future_cpl_body[4..6].copy_from_slice(&999u16.to_le_bytes());
            fs::write(golden_dir.join("future_version.cpl"), seal_cpl2(future_cpl_body)).unwrap();
        }

        let raw_ccm = fs::read(golden_dir.join("sample.ccm"))
            .expect("missing golden sample.ccm; run with CEL_REGEN_GOLDEN=1 to generate");
        let decoded = decode_ccm2(&raw_ccm, Some("golden_mod")).unwrap();
        assert_eq!(decoded.header.module_name, "golden_mod");
        assert_eq!(decoded.sign.exports.len(), 1);

        let raw_future_ccm = fs::read(golden_dir.join("future_version.ccm")).unwrap();
        let err = decode_ccm2(&raw_future_ccm, Some("golden_mod")).unwrap_err();
        assert!(err.contains("999"), "{err}");

        let loaded = load_package(&golden_dir.join("sample.cpl")).unwrap();
        assert_eq!(loaded.meta.app, "golden_app");
        assert_eq!(loaded.meta.entry, "main");
        assert_eq!(loaded.ccm_modules.len(), 1);

        let err = load_package(&golden_dir.join("future_version.cpl")).unwrap_err();
        assert!(err.contains("unsupported .cpl/.cps version 999"), "{err}");
    }
}
