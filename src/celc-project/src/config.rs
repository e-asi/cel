//! Erlang-style `cel.config` and `uMakefile` project loader
//! (also accepts `rebar.config` / `Emakefile` aliases).
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitRef {
    Default,
    Branch(String),
    Tag(String),
    Rev(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepSpec {
    Path(PathBuf),
    Git { url: String, git_ref: GitRef },
    Registry { req: String, registry: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectConfig {
    pub root: PathBuf,
    pub app: String,
    pub vsn: String,
    pub entry: String,
    pub src_dirs: Vec<PathBuf>,
    pub out_dir: PathBuf,
    pub dist_dir: PathBuf,
    pub deps: Vec<(String, DepSpec)>,
    pub registries: BTreeMap<String, String>,
    pub escript_name: Option<String>,
    pub nifs: Vec<(String, PathBuf)>,
    pub config_source: Option<PathBuf>,
}

impl ProjectConfig {
    pub fn default_for(root: &Path) -> Self {
        let app = root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("app")
            .to_owned();
        let src_dir = if root.join("src").is_dir() {
            PathBuf::from("src")
        } else {
            PathBuf::from(".")
        };
        Self {
            root: root.to_path_buf(),
            app,
            vsn: "0.1.0".into(),
            entry: "main".into(),
            src_dirs: vec![src_dir],
            out_dir: PathBuf::from("cbin"),
            dist_dir: PathBuf::from("dist"),
            deps: Vec::new(),
            registries: BTreeMap::new(),
            escript_name: None,
            nifs: Vec::new(),
            config_source: None,
        }
    }

    /// Load `cel.config` or `uMakefile` from `root`
    /// (also accepts `cel.config` / `rebar.config` / `Emakefile` as compatibility aliases).
    pub fn load(root: &Path) -> Result<Self, String> {
        let raw_root = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve project root {}: {e}", root.display()))?;
        let root = strip_verbatim_prefix(&raw_root);
        let cel_cfg = root.join("cel.config");
        let legacy_cfg = root.join("ucell.config");
        if cel_cfg.is_file() && legacy_cfg.is_file() {
            return Err(format!(
                "conflicting project configuration in {}: both cel.config and ucell.config exist; keep only cel.config",
                root.display()
            ));
        }
        let mut cfg = Self::default_for(&root);
        for candidate in ["cel.config", "ucell.config", "rebar.config"] {
            let path = root.join(candidate);
            if path.is_file() {
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                parse_rebar_config(&text, &mut cfg)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                cfg.config_source = Some(path);
                return Ok(cfg);
            }
        }
        for candidate in ["uMakefile", "Emakefile"] {
            let emake = root.join(candidate);
            if emake.is_file() {
                let text = fs::read_to_string(&emake)
                    .map_err(|e| format!("cannot read {}: {e}", emake.display()))?;
                parse_emakefile(&text, &mut cfg)
                    .map_err(|e| format!("{}: {e}", emake.display()))?;
                cfg.config_source = Some(emake);
                return Ok(cfg);
            }
        }
        Ok(cfg)
    }

    pub fn deps_dir(&self) -> PathBuf {
        self.root.join("_build").join("deps")
    }

    /// Follow the declared dependency graph. All Git checkouts belong to the root project.
    pub fn discover_modules(&self) -> Result<BTreeMap<String, PathBuf>, String> {
        self.collect_modules(false)
    }

    pub(crate) fn collect_modules(&self, portable: bool) -> Result<BTreeMap<String, PathBuf>, String> {
        let mut modules = BTreeMap::new();
        let mut pending = vec![self.clone()];
        let mut visited = std::collections::HashSet::new();
        while let Some(project) = pending.pop() {
            if !visited.insert(project.root.clone()) { continue; }
            if portable && !project.nifs.is_empty() {
                return Err(format!("portable packages cannot load NIF libraries from {}; use run-project with the native libraries installed", project.root.display()));
            }
            for source in &project.src_dirs {
                let dir = project.root.join(source);
                if dir.is_dir() { scan_cer_files(&dir, &mut modules)?; }
            }
            for (name, spec) in &project.deps {
                let dir = match spec {
                    DepSpec::Path(path) => project.root.join(path),
                    DepSpec::Git { .. } | DepSpec::Registry { .. } => {
                        super::deps::validate_dep_name(name)?;
                        self.deps_dir().join(name)
                    }
                };
                pending.push(Self::load(&dir)?);
            }
        }
        Ok(modules)
    }

}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        return PathBuf::from(s);
    }
    path.to_path_buf()
}

fn scan_cer_files(root: &Path, out: &mut BTreeMap<String, PathBuf>) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("cannot read directory {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue; };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if matches!(name, "target" | "cbin" | "ebin" | "dist" | "_build" | ".git" | "node_modules") {
                    continue;
                }
                stack.push(path);
            } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("cer") {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| format!("invalid module filename: {}", path.display()))?
                    .to_owned();
                let stem = if dir != root {
                    let source = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                    let declared = celc_parser::declared_module(&source)
                        .map_err(|errors| format!("{}: {}", path.display(), errors[0].message))?;
                    match declared {
                        Some(name) if name.contains('.') && super::valid_module(&name)
                            && (name == stem || path.ends_with(super::filename(Path::new(""), &name).map_err(|e| e.0)?)) => name,
                        _ => stem,
                    }
                } else { stem };
                if let Some(existing) = out.get(&stem) {
                    if existing != &path {
                        return Err(format!(
                            "duplicate module name `{stem}`: {} and {}",
                            existing.display(),
                            path.display()
                        ));
                    }
                }
                out.insert(stem, path);
            }
        }
    }
    Ok(())
}

// --- Lightweight Erlang Term Parser for `rebar.config` & `Emakefile` ---

#[derive(Clone, Debug, PartialEq, Eq)]
enum Term {
    Atom(String),
    Str(String),
    Int(i64),
    Tuple(Vec<Term>),
    List(Vec<Term>),
}

struct TermParser<'a> {
    src: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> TermParser<'a> {
    fn new(text: &'a str) -> Self {
        Self { src: text.as_bytes(), pos: 0, depth: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else if b == b'%' || (b == b'/' && self.src.get(self.pos + 1) == Some(&b'/')) {
                while self.pos < self.src.len() && self.src[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn parse_all(&mut self) -> Result<Vec<Term>, String> {
        let mut terms = Vec::new();
        loop {
            self.skip_ws();
            if self.pos >= self.src.len() {
                break;
            }
            terms.push(self.parse_term()?);
            self.skip_ws();
            if self.pos < self.src.len() && self.src[self.pos] == b'.' {
                self.pos += 1;
            } else {
                return Err(format!("expected '.' after term at byte {}", self.pos));
            }
        }
        Ok(terms)
    }

    fn parse_term(&mut self) -> Result<Term, String> {
        self.skip_ws();
        let b = *self.src.get(self.pos).ok_or_else(|| "unexpected EOF in config".to_owned())?;
        match b {
            b'{' => self.parse_seq(b'{', b'}').map(Term::Tuple),
            b'[' => self.parse_seq(b'[', b']').map(Term::List),
            b'"' => self.parse_string().map(Term::Str),
            b'\'' => self.parse_quoted_atom().map(Term::Atom),
            b'-' | b'0'..=b'9' => self.parse_int().map(Term::Int),
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.parse_atom().map(Term::Atom),
            _ => Err(format!("unexpected character '{}' at byte {}", b as char, self.pos)),
        }
    }

    fn parse_seq(&mut self, open: u8, close: u8) -> Result<Vec<Term>, String> {
        if self.depth >= 128 {
            return Err("config nesting depth exceeds limit (128)".to_owned());
        }
        debug_assert_eq!(self.src[self.pos], open);
        self.pos += 1;
        self.depth += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.src.get(self.pos) == Some(&close) {
                self.pos += 1;
                self.depth -= 1;
                return Ok(items);
            }
            let term = self.parse_term();
            match term {
                Ok(t) => items.push(t),
                Err(e) => {
                    self.depth -= 1;
                    return Err(e);
                }
            }
            self.skip_ws();
            match self.src.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&c) if c == close => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(items);
                }
                _ => {
                    self.depth -= 1;
                    return Err(format!("expected ',' or '{}' at byte {}", close as char, self.pos));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = Vec::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            if b == b'"' {
                return String::from_utf8(out)
                    .map_err(|_| "invalid UTF-8 in string literal in config".to_owned());
            }
            if b == b'\\' && self.pos < self.src.len() {
                let esc = self.src[self.pos];
                self.pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    other => out.push(other),
                }
            } else {
                out.push(b);
            }
        }
        Err("unterminated string literal in config".into())
    }

    fn parse_quoted_atom(&mut self) -> Result<String, String> {
        self.pos += 1;
        let start = self.pos;
        while self.pos < self.src.len() && self.src[self.pos] != b'\'' {
            self.pos += 1;
        }
        if self.pos >= self.src.len() {
            return Err("unterminated quoted atom in config".into());
        }
        let s = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| "invalid UTF-8 in atom".to_owned())?
            .to_owned();
        self.pos += 1;
        Ok(s)
    }

    fn parse_atom(&mut self) -> Result<String, String> {
        let start = self.pos;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| "invalid UTF-8 in atom".to_owned())?
            .to_owned())
    }

    fn parse_int(&mut self) -> Result<i64, String> {
        let start = self.pos;
        if self.src[self.pos] == b'-' {
            self.pos += 1;
        }
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| "invalid int".to_owned())?;
        s.parse::<i64>().map_err(|_| format!("invalid integer `{s}` in config"))
    }
}

fn term_as_str(t: &Term) -> Option<&str> {
    match t {
        Term::Str(s) | Term::Atom(s) => Some(s.as_str()),
        _ => None,
    }
}

fn parse_rebar_config(text: &str, cfg: &mut ProjectConfig) -> Result<(), String> {
    let terms = TermParser::new(text).parse_all()?;
    for term in terms {
        let Term::Tuple(elems) = term else { continue; };
        if elems.len() != 2 {
            continue;
        }
        let Some(key) = term_as_str(&elems[0]) else { continue; };
        match key {
            "app" => if let Some(v) = term_as_str(&elems[1]) { cfg.app = v.to_owned(); },
            "vsn" => if let Some(v) = term_as_str(&elems[1]) { cfg.vsn = v.to_owned(); },
            "entry" | "escript_main_app" => if let Some(v) = term_as_str(&elems[1]) { cfg.entry = v.to_owned(); },
            "out_dir" | "outdir" => if let Some(v) = term_as_str(&elems[1]) { cfg.out_dir = PathBuf::from(v); },
            "dist_dir" => if let Some(v) = term_as_str(&elems[1]) { cfg.dist_dir = PathBuf::from(v); },
            "escript_name" => if let Some(v) = term_as_str(&elems[1]) { cfg.escript_name = Some(v.to_owned()); },
            "src_dirs" => {
                if let Term::List(dirs) = &elems[1] {
                    let parsed: Vec<PathBuf> = dirs.iter().filter_map(term_as_str).map(PathBuf::from).collect();
                    if !parsed.is_empty() {
                        cfg.src_dirs = parsed;
                    }
                }
            }
            "deps" => {
                if let Term::List(items) = &elems[1] {
                    for item in items {
                        if let Term::Tuple(pair) = item {
                            if pair.len() == 2 {
                                if let Some(name) = term_as_str(&pair[0]) {
                                    match &pair[1] {
                                        Term::Str(p) => cfg.deps.push((name.to_owned(), DepSpec::Path(PathBuf::from(p)))),
                                        Term::Tuple(spec) if spec.len() >= 2 => {
                                            match term_as_str(&spec[0]) {
                                                Some("path") => {
                                                    if let Some(p) = term_as_str(&spec[1]) {
                                                        cfg.deps.push((name.to_owned(), DepSpec::Path(PathBuf::from(p))));
                                                    }
                                                }
                                                Some("git") => {
                                                    if let Some(url) = term_as_str(&spec[1]) {
                                                        let git_ref = match spec.get(2) {
                                                            Some(Term::Tuple(r)) if r.len() == 2 => {
                                                                match (term_as_str(&r[0]), term_as_str(&r[1])) {
                                                                    (Some("branch"), Some(v)) => GitRef::Branch(v.to_owned()),
                                                                    (Some("tag"), Some(v)) => GitRef::Tag(v.to_owned()),
                                                                    (Some("ref" | "rev"), Some(v)) => GitRef::Rev(v.to_owned()),
                                                                    _ => GitRef::Default,
                                                                }
                                                            }
                                                            Some(Term::Str(v)) => GitRef::Branch(v.to_owned()),
                                                            _ => GitRef::Default,
                                                        };
                                                        cfg.deps.push((name.to_owned(), DepSpec::Git {
                                                            url: url.to_owned(),
                                                            git_ref,
                                                        }));
                                                    }
                                                }
                                                Some("registry" | "vsn") => {
                                                    if let Some(req) = term_as_str(&spec[1]) {
                                                        let registry = spec
                                                            .get(2)
                                                            .and_then(term_as_str)
                                                            .map(|s| s.to_owned());
                                                        cfg.deps.push((name.to_owned(), DepSpec::Registry {
                                                            req: req.to_owned(),
                                                            registry,
                                                        }));
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "registries" => {
                if let Term::List(items) = &elems[1] {
                    for item in items {
                        if let Term::Tuple(pair) = item {
                            if pair.len() == 2 {
                                if let (Some(name), Some(loc)) = (term_as_str(&pair[0]), term_as_str(&pair[1])) {
                                    cfg.registries.insert(name.to_owned(), loc.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            "nifs" => {
                if let Term::List(items) = &elems[1] {
                    for item in items {
                        if let Term::Tuple(pair) = item {
                            if pair.len() == 2 {
                                if let (Some(name), Some(p)) = (term_as_str(&pair[0]), term_as_str(&pair[1])) {
                                    cfg.nifs.push((name.to_owned(), PathBuf::from(p)));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_emakefile(text: &str, cfg: &mut ProjectConfig) -> Result<(), String> {
    let terms = TermParser::new(text).parse_all()?;
    let mut dirs = Vec::new();
    for term in terms {
        let Term::Tuple(elems) = term else { continue; };
        if elems.len() != 2 {
            continue;
        }
        let mut push_pattern = |pat: &str| {
            let trimmed = pat.trim_end_matches("/*").trim_end_matches('*').trim_end_matches('/');
            let p = if trimmed.is_empty() { PathBuf::from(".") } else { PathBuf::from(trimmed) };
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        };
        match &elems[0] {
            Term::Str(s) => push_pattern(s),
            Term::List(list) => {
                for item in list {
                    if let Some(s) = term_as_str(item) {
                        push_pattern(s);
                    }
                }
            }
            _ => {}
        }
        if let Term::List(opts) = &elems[1] {
            for opt in opts {
                if let Term::Tuple(pair) = opt {
                    if pair.len() == 2 {
                        match (term_as_str(&pair[0]), term_as_str(&pair[1])) {
                            (Some("outdir" | "out_dir"), Some(v)) => cfg.out_dir = PathBuf::from(v),
                            (Some("dist_dir"), Some(v)) => cfg.dist_dir = PathBuf::from(v),
                            (Some("entry"), Some(v)) => cfg.entry = v.to_owned(),
                            (Some("app"), Some(v)) => cfg.app = v.to_owned(),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    if !dirs.is_empty() {
        cfg.src_dirs = dirs;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rebar_config_and_emakefile() {
        let mut cfg = ProjectConfig::default_for(Path::new("demo"));
        parse_rebar_config(
            r#"
            % Erlang style comment
            {app, order_srv}.
            {vsn, "1.2.0"}.
            {entry, main}.
            {src_dirs, ["src", "lib"]}.
            {out_dir, "ebin"}.
            {dist_dir, "dist"}.
            {escript_name, "order_cli"}.
            {deps, [{math_lib, {path, "../math_lib"}}]}.
            {nifs, [{fast_hash, "native/fast_hash"}]}.
            "#,
            &mut cfg,
        )
        .unwrap();
        assert_eq!(cfg.app, "order_srv");
        assert_eq!(cfg.vsn, "1.2.0");
        assert_eq!(cfg.src_dirs, vec![PathBuf::from("src"), PathBuf::from("lib")]);
        assert_eq!(cfg.escript_name.as_deref(), Some("order_cli"));
        assert_eq!(cfg.deps.len(), 1);
        assert_eq!(cfg.nifs.len(), 1);

        let mut emake_cfg = ProjectConfig::default_for(Path::new("small"));
        parse_emakefile(
            r#"{["src/*", "extra/*"], [{outdir, "build/ebin"}, {entry, app_main}]}."#,
            &mut emake_cfg,
        )
        .unwrap();
        assert_eq!(emake_cfg.src_dirs, vec![PathBuf::from("src"), PathBuf::from("extra")]);
        assert_eq!(emake_cfg.out_dir, PathBuf::from("build/ebin"));
        assert_eq!(emake_cfg.entry, "app_main");
    }

    #[test]
    fn loads_cel_config_defaults_to_cbin_and_diagnoses_legacy_conflict() {
        let base = std::env::temp_dir().join(format!("cel-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 1. Default out_dir is cbin
        let default_cfg = ProjectConfig::default_for(&base);
        assert_eq!(default_cfg.out_dir, PathBuf::from("cbin"));

        // 2. cel.config loads cleanly with cbin default
        fs::write(base.join("cel.config"), "{app, demo_cel}.\n{vsn, \"0.2.0\"}.\n").unwrap();
        let loaded = ProjectConfig::load(&base).unwrap();
        assert_eq!(loaded.app, "demo_cel");
        assert_eq!(loaded.out_dir, PathBuf::from("cbin"));

        // 3. Conflict when both cel.config and ucell.config exist
        fs::write(base.join("ucell.config"), "{app, legacy}.\n").unwrap();
        let err = ProjectConfig::load(&base).unwrap_err();
        assert!(err.contains("conflicting project configuration"), "unexpected error: {err}");

        // 4. Fallback to cel.config when cel.config is absent
        fs::remove_file(base.join("cel.config")).unwrap();
        let fallback = ProjectConfig::load(&base).unwrap();
        assert_eq!(fallback.app, "legacy");

        let _ = fs::remove_dir_all(&base);
    }
}
