//! Ordered module search directories for a VM or shell instance, including
//! boot-time `<exe_dir>/lib/<feature>/cbin` relative discovery (`add_pathz`),
//! workspace `stdlib/<feature>/{cbin,src}` Tier-2 feature discovery,
//! and `CELX1` standalone anti-hijacking seal mode.
use super::{filename, Error, Result};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// When running as a `CELX1` self-contained standalone executable (`cel bundle-exe`),
/// relative `<exe_dir>/lib/*/cbin` scanning is sealed off to prevent sibling-directory
/// `.ccm` hijacking.
static SEALED_STANDALONE_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_sealed_standalone_mode(sealed: bool) {
    SEALED_STANDALONE_MODE.store(sealed, Ordering::Release);
}

pub fn is_sealed_standalone_mode() -> bool {
    SEALED_STANDALONE_MODE.load(Ordering::Acquire)
}

/// Resolve the physical directory containing the running `cel(.exe)` binary
/// (following symlinks so `/usr/local/bin/cel -> /opt/cel/cel` resolves `/opt/cel`).
pub fn exe_install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Resolve `<exe_dir>/lib` when it exists and standalone seal mode is not active.
pub fn sdk_lib_root() -> Option<PathBuf> {
    if is_sealed_standalone_mode() {
        return None;
    }
    let lib = exe_install_dir()?.join("lib");
    let actual = lib.canonicalize().ok()?;
    actual.is_dir().then_some(actual)
}

/// Resolve workspace `stdlib/` root during source builds/tests when not sealed.
pub fn workspace_stdlib_root() -> Option<PathBuf> {
    if is_sealed_standalone_mode() {
        return None;
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let stdlib = manifest_dir.parent()?.parent()?.join("stdlib");
    let actual = stdlib.canonicalize().ok()?;
    actual.is_dir().then_some(actual)
}

/// Auto-discover `<exe_dir>/lib/<feature>/cbin` (and workspace `stdlib/<feature>/{cbin,src}`)
/// directories in deterministic ASCII lexicographical order (`code:add_pathz` boot semantics).
pub fn sdk_cbin_directories() -> Vec<PathBuf> {
    if is_sealed_standalone_mode() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(lib_root) = sdk_lib_root() {
        if let Ok(entries) = fs::read_dir(&lib_root) {
            let mut features: Vec<(String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name == "std" || name.starts_with('.') {
                    continue;
                }
                let cbin = entry.path().join("cbin");
                if let Ok(actual) = cbin.canonicalize() {
                    if actual.is_dir() && actual.starts_with(&lib_root) {
                        features.push((name, actual));
                    }
                }
            }
            features.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, path) in features {
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    }
    if let Some(stdlib_root) = workspace_stdlib_root() {
        if let Ok(entries) = fs::read_dir(&stdlib_root) {
            let mut features: Vec<(String, Vec<PathBuf>)> = Vec::new();
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name == "std" || name.starts_with('.') {
                    continue;
                }
                let mut dirs_for_feature = Vec::new();
                for sub in ["cbin", "src"] {
                    let candidate = entry.path().join(sub);
                    if let Ok(actual) = candidate.canonicalize() {
                        if actual.is_dir() && actual.starts_with(&stdlib_root) {
                            dirs_for_feature.push(actual);
                        }
                    }
                }
                if !dirs_for_feature.is_empty() {
                    features.push((name, dirs_for_feature));
                }
            }
            features.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, paths) in features {
                for path in paths {
                    if !out.contains(&path) {
                        out.push(path);
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct CodePath {
    pub prepend: Vec<PathBuf>,
    pub append: Vec<PathBuf>,
}

impl CodePath {
    /// Priority directories positioned *above* embedded `std.*` modules (`-pa` and `primary`).
    pub fn high_priority_directories(&self, primary: Option<&Path>) -> Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for dir in self
            .prepend
            .iter()
            .rev()
            .map(PathBuf::as_path)
            .chain(primary)
        {
            let actual = dir
                .canonicalize()
                .map_err(|e| Error(format!("code path {}: {e}", dir.display())))?;
            if !actual.is_dir() {
                return Err(Error(format!("not a code directory: {}", dir.display())));
            }
            if !dirs.contains(&actual) {
                dirs.push(actual);
            }
        }
        Ok(dirs)
    }

    pub fn directories(&self, primary: Option<&Path>) -> Result<Vec<PathBuf>> {
        let mut dirs = self.high_priority_directories(primary)?;
        for dir in self.append.iter().map(PathBuf::as_path) {
            let actual = dir
                .canonicalize()
                .map_err(|e| Error(format!("code path {}: {e}", dir.display())))?;
            if !actual.is_dir() {
                return Err(Error(format!("not a code directory: {}", dir.display())));
            }
            if !dirs.contains(&actual) {
                dirs.push(actual);
            }
        }
        for sdk_dir in sdk_cbin_directories() {
            if !dirs.contains(&sdk_dir) {
                dirs.push(sdk_dir);
            }
        }
        Ok(dirs)
    }
}

/// Complete one component at a time. Directories end in a dot so a caller
/// can descend without recursively walking an entire project on Tab.
pub fn module_candidates(directories: &[PathBuf], prefix: &str) -> Vec<String> {
    let (parent, _) = prefix.rsplit_once('.').unwrap_or(("", prefix));
    if !parent.is_empty() && !super::valid_module(parent) {
        return Vec::new();
    }
    let mut names = std::collections::BTreeSet::new();
    for root in directories {
        let dir = parent.split('.').fold(root.clone(), |dir, part| dir.join(part));
        if let Some(entries) = dir
            .canonicalize()
            .ok()
            .filter(|dir| dir.starts_with(root))
            .and_then(|dir| fs::read_dir(dir).ok())
        {
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                let filename = entry.file_name();
                let Some(filename) = filename.to_str() else { continue };
                let (part, namespace) = if kind.is_dir() {
                    (filename, true)
                } else if kind.is_file() {
                    let Some(stem) = filename.strip_suffix(".cer") else {
                        continue;
                    };
                    (stem, false)
                } else {
                    continue;
                };
                if !super::valid_segment(part) {
                    continue;
                }
                let name = if parent.is_empty() {
                    part.to_owned()
                } else {
                    format!("{parent}.{part}")
                };
                if name.starts_with(prefix) && super::valid_module(&name) {
                    names.insert(if namespace { format!("{name}.") } else { name });
                }
            }
        }
        // Compiled modules are flat, including packages with dotted names.
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    continue;
                }
                let filename = entry.file_name();
                if let Some(name) = filename
                    .to_str()
                    .and_then(|n| n.strip_suffix(".ccm"))
                {
                    if name.starts_with(prefix) && super::valid_module(name) {
                        names.insert(name.to_owned());
                    }
                }
            }
        }
    }
    names.into_iter().collect()
}

/// First matching entry wins, preferring precompiled `.ccm` over `.cer` within
/// the same code path directory so `cbin/` hits `CCM2` in a single `stat`.
pub fn which(directories: &[PathBuf], module: &str) -> Result<Option<PathBuf>> {
    if !super::valid_module(module) {
        return Err(Error("invalid module name".into()));
    }
    for dir in directories {
        for target in [
            dir.join(format!("{module}.ccm")),
            filename(dir, module)?,
        ] {
            match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error(format!("{}: {e}", target.display()))),
                Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
                    return Err(Error(format!("invalid module file: {}", target.display())))
                }
                _ => {}
            }
            let actual = target.canonicalize().map_err(|e| Error(e.to_string()))?;
            if !actual.starts_with(dir) {
                return Err(Error("module attempts to escape code path".into()));
            }
            return Ok(Some(actual));
        }
    }
    Ok(None)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum LoadedDiskModule {
    Precompiled(celc_parser::ccm_codec::DecodedCcm2),
    Source(String),
}

pub(super) fn read_loaded_module(
    path: &Path,
    module: &str,
    limit: u64,
    directories: &[PathBuf],
) -> Result<LoadedDiskModule> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| Error(format!("cannot stat module {module}: {e}")))?;
    let actual = path.canonicalize().map_err(|e| Error(e.to_string()))?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || !directories.iter().any(|dir| actual.starts_with(dir))
    {
        return Err(Error(format!(
            "invalid file or module attempts to escape code path: {module}"
        )));
    }
    if actual.extension().is_some_and(|ext| ext == "ccm") {
        let max_pkg_bytes = limit.saturating_mul(4).saturating_add(256 * 1024);
        let mut raw = Vec::new();
        fs::File::open(&actual)
            .and_then(|f| f.take(max_pkg_bytes.saturating_add(1)).read_to_end(&mut raw))
            .map_err(|e| Error(format!("cannot read package {}: {e}", actual.display())))?;
        if raw.len() as u64 > max_pkg_bytes {
            return Err(Error(format!("module {module} package exceeds size limit")));
        }
        let decoded = celc_parser::ccm_codec::decode_ccm2(&raw, Some(module)).map_err(Error)?;
        return Ok(LoadedDiskModule::Precompiled(decoded));
    }
    if meta.len() > limit {
        return Err(Error(format!(
            "module {module} exceeds {} KiB source size limit",
            limit / 1024
        )));
    }
    let mut source = String::new();
    fs::File::open(&actual)
        .and_then(|f| f.take(limit.saturating_add(1)).read_to_string(&mut source))
        .map_err(|e| Error(format!("cannot read module {module}: {e}")))?;
    if source.len() as u64 > limit {
        return Err(Error(format!(
            "module {module} exceeds {} KiB source size limit",
            limit / 1024
        )));
    }
    Ok(LoadedDiskModule::Source(source))
}

/// Map a compiled `.../lib/<feature>/cbin/<mod>.ccm` (or project `.../cbin/<mod>.ccm`)
/// back to its sibling `.cer` source file for IDE / `cel lsp` Go-to-Definition.
pub fn resolve_companion_source(compiled_path: &Path, module: &str) -> Option<PathBuf> {
    if !compiled_path
        .extension()
        .is_some_and(|ext| ext == "ccm")
    {
        return Some(compiled_path.to_path_buf());
    }
    let parent = compiled_path.parent()?;
    // 1. Check sibling `../src/<mod_path>.cer` or `../src/<flat>.cer`
    if let Some(feature_root) = parent.parent() {
        let src_root = feature_root.join("src");
        if let Ok(nested) = filename(&src_root, module) {
            if nested.is_file() {
                return Some(nested);
            }
        }
        let flat = src_root.join(format!("{module}.cer"));
        if flat.is_file() {
            return Some(flat);
        }
        if let Some((_, tail)) = module.split_once('.') {
            if let Ok(stripped) = filename(&src_root, tail) {
                if stripped.is_file() {
                    return Some(stripped);
                }
            }
        }
    }
    // 2. Same-directory `.cer` fallback
    let same_dir = compiled_path.with_extension("cer");
    same_dir.is_file().then_some(same_dir)
}

pub fn canonical(name: &str) -> &str {
    super::canonical_standard_name(name).unwrap_or(name)
}

/// Resolve a file-stem call against high-priority local/prepend code paths before
/// falling back to a bundled `std.*` module. Tail SDK feature `cbin` paths do not
/// shadow bundled core `std.*` modules.
pub fn resolve<'a>(name: &'a str, directories: &[PathBuf], in_package: bool) -> Result<&'a str> {
    let key = canonical(name);
    if key != name && source_name(key) == name {
        if in_package {
            return Ok(name);
        }
        let sdk_dirs = sdk_cbin_directories();
        let non_sdk: Vec<PathBuf> = directories
            .iter()
            .filter(|d| !sdk_dirs.contains(d))
            .cloned()
            .collect();
        if which(&non_sdk, name)?.is_some() {
            return Ok(name);
        }
    }
    Ok(key)
}

pub fn source_name(key: &str) -> &str {
    super::standard_aliases(key).first().copied().unwrap_or(key)
}

/// Use the explicit standard-library path when a local module has the same stem.
pub fn display_name(key: &str, has_local: impl FnOnce(&str) -> bool) -> &str {
    let short = source_name(key);
    if short != key && has_local(short) {
        key
    } else {
        short
    }
}

pub fn is_bundled_key(key: &str) -> bool {
    super::is_standard_module(key)
}

pub fn bundled(name: &str) -> bool {
    super::canonical_standard_name(name).is_some()
}

pub fn aliases(canonical_name: &str) -> &'static [&'static str] {
    super::standard_aliases(canonical_name)
}

/// Load and link a library without requiring an application entry point.
pub fn library(
    directories: &[PathBuf],
    package: Option<&BTreeMap<String, String>>,
    module: &str,
) -> Result<(celc_parser::Program, HashSet<String>, Vec<String>)> {
    library_with_ccm(directories, package, None, module)
}

pub fn library_with_ccm(
    directories: &[PathBuf],
    package: Option<&BTreeMap<String, String>>,
    package_ccm: Option<&BTreeMap<String, Vec<u8>>>,
    module: &str,
) -> Result<(celc_parser::Program, HashSet<String>, Vec<String>)> {
    let mut loader = super::Loader {
        root: None,
        directories: directories.to_vec(),
        in_memory: package,
        in_memory_ccm: package_ccm,
        parse_cache: None,
        visiting: Default::default(),
        loaded: Default::default(),
        modules: Vec::new(),
        exported_macros: Default::default(),
        needs_module_info: false,
    };
    let module = loader.resolve(module)?.to_owned();
    let module = module.as_str();
    loader.visit(module)?;
    loader.attach_root_module_info(module)?;
    let root = &loader
        .modules
        .iter()
        .find(|m| m.name == module)
        .ok_or_else(|| Error("empty module".into()))?
        .program;
    let exports = root
        .items
        .iter()
        .filter_map(|item| match item {
            celc_parser::Item::Function(f) if super::public_function(module, f) => {
                Some(f.name.clone())
            }
            _ => None,
        })
        .collect();
    let program = super::link_modules(&loader.modules, module, false, Some(module))?;
    Ok((
        program,
        exports,
        loader.modules.into_iter().map(|m| m.name).collect(),
    ))
}

pub fn referenced(program: &celc_parser::Program) -> Vec<String> {
    super::discovery::discover(program, true)
        .into_iter()
        .filter(|name| super::valid_module(name))
        .collect()
}
