//! Ordered module search directories for a VM or shell instance.
use super::{filename, Error, Result};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Default)]
pub struct CodePath {
    pub prepend: Vec<PathBuf>,
    pub append: Vec<PathBuf>,
}

impl CodePath {
    pub fn directories(&self, primary: Option<&Path>) -> Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for dir in self
            .prepend
            .iter()
            .rev()
            .map(PathBuf::as_path)
            .chain(primary)
            .chain(self.append.iter().map(PathBuf::as_path))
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
}

/// Complete one component at a time. Directories end in a dot so a caller
/// can descend without recursively walking an entire project on Tab.
pub fn module_candidates(directories: &[PathBuf], prefix: &str) -> Vec<String> {
    let (parent, _) = prefix.rsplit_once('.').unwrap_or(("", prefix));
    if !parent.is_empty() && !super::valid_module(parent) { return Vec::new(); }
    let mut names = std::collections::BTreeSet::new();
    for root in directories {
        let dir = parent.split('.').fold(root.clone(), |dir, part| dir.join(part));
        if let Some(entries) = dir.canonicalize().ok().filter(|dir| dir.starts_with(root))
            .and_then(|dir| fs::read_dir(dir).ok())
        {
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                let filename = entry.file_name();
                let Some(filename) = filename.to_str() else { continue };
                let (part, namespace) = if kind.is_dir() {
                    (filename, true)
                } else if kind.is_file() {
                    let Some(stem) = filename.strip_suffix(".cer") else { continue };
                    (stem, false)
                } else { continue };
                if !super::valid_segment(part) { continue; }
                let name = if parent.is_empty() { part.to_owned() } else { format!("{parent}.{part}") };
                if name.starts_with(prefix) && super::valid_module(&name) {
                    names.insert(if namespace { format!("{name}.") } else { name });
                }
            }
        }
        // Compiled modules are flat, including packages with dotted names.
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|kind| kind.is_file()) { continue; }
                let filename = entry.file_name();
                if let Some(name) = filename.to_str().and_then(|n| n.strip_suffix(".ccm").or_else(|| n.strip_suffix(".ucm"))) {
                    if name.starts_with(prefix) && super::valid_module(name) { names.insert(name.to_owned()); }
                }
            }
        }
    }
    names.into_iter().collect()
}

/// First matching entry wins, including a broken or forbidden entry.
pub fn which(directories: &[PathBuf], module: &str) -> Result<Option<PathBuf>> {
    if !super::valid_module(module) {
        return Err(Error("invalid module name".into()));
    }
    for dir in directories {
        for target in [
            filename(dir, module)?,
            dir.join(format!("{module}.ccm")),
            dir.join(format!("{module}.ucm")),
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

pub(super) fn read_module(path: &Path, module: &str, limit: u64, directories: &[PathBuf]) -> Result<(String, Option<String>)> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path).map_err(|e| Error(format!("cannot stat module {module}: {e}")))?;
    let actual = path.canonicalize().map_err(|e| Error(e.to_string()))?;
    if !meta.is_file() || meta.file_type().is_symlink() || !directories.iter().any(|dir| actual.starts_with(dir)) {
        return Err(Error(format!("invalid file or module attempts to escape code path: {module}")));
    }
    if actual.extension().is_some_and(|ext| ext == "ccm" || ext == "ucm") {
        return super::bundle::read_ucm(&actual, module, limit).map_err(Error);
    }
    if meta.len() > limit { return Err(Error(format!("module {module} exceeds {} KiB source size limit", limit / 1024))); }
    let mut source = String::new();
    fs::File::open(&actual).and_then(|f| f.take(limit.saturating_add(1)).read_to_string(&mut source))
        .map_err(|e| Error(format!("cannot read module {module}: {e}")))?;
    if source.len() as u64 > limit {
        return Err(Error(format!("module {module} exceeds {} KiB source size limit", limit / 1024)));
    }
    Ok((source, None))
}

pub fn canonical(name: &str) -> &str {
    super::canonical_standard_name(name).unwrap_or(name)
}
/// Resolve a file-stem call against the project's code path before falling back
/// to a bundled module. Explicit standard-library aliases select the builtin.
pub fn resolve<'a>(name: &'a str, directories: &[PathBuf], in_package: bool) -> Result<&'a str> {
    let key = canonical(name);
    if key != name && source_name(key) == name && (in_package || which(directories, name)?.is_some()) {
        return Ok(name);
    }
    Ok(key)
}
pub fn source_name(key: &str) -> &str {
    super::standard_aliases(key).first().copied().unwrap_or(key)
}
/// Use the explicit standard-library path when a local module has the same stem.
pub fn display_name(key: &str, has_local: impl FnOnce(&str) -> bool) -> &str {
    let short = source_name(key);
    if short != key && has_local(short) { key } else { short }
}
pub fn is_bundled_key(key: &str) -> bool {
    super::standard_module(key).is_some()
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
    package: Option<&std::collections::BTreeMap<String, String>>,
    module: &str,
) -> Result<(
    celc_parser::Program,
    std::collections::HashSet<String>,
    Vec<String>,
)> {
    let mut loader = super::Loader {
        root: None,
        directories: directories.to_vec(),
        in_memory: package,
        parse_cache: None,
        visiting: Default::default(),
        loaded: Default::default(),
        modules: Vec::new(),
        exported_macros: Default::default(),
        needs_module_info: true,
    };
    let module = loader.resolve(module)?;
    loader.visit(module)?;
    let root = &loader
        .modules
        .last()
        .ok_or_else(|| Error("empty module".into()))?
        .program;
    let exports = root
        .items
        .iter()
        .filter_map(|item| match item {
            celc_parser::Item::Function(f)
                if super::public_function(module, f) =>
            {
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
