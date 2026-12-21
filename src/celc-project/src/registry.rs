//! Static / private package registry index loader and Semver 2.0 constraint resolver.
//!
//! Supports:
//! - Semver 2.0 versions (`MAJOR.MINOR.PATCH[-PRERELEASE]`)
//! - Constraint expressions (`^1.2`, `~1.2.3`, `>=1.0, <2.0`, `=1.2.3`, `*`)
//! - Local directory (`file://` or filesystem path) and static HTTP/HTTPS registries
//! - Multiple named / private registries declared in `cel.config`'s `{registries, [...]}`
//! - Transitive dependency backtracking solver with SHA-256 integrity metadata
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Parsed Semver 2.0 version (`major.minor.patch[-pre]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl Semver {
    pub fn parse(input: &str) -> Result<Self, String> {
        let s = input.trim().strip_prefix('v').unwrap_or(input.trim());
        let s = s.split('+').next().unwrap_or(s); // ignore build metadata per Semver 2.0
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => {
                if p.is_empty() {
                    return Err(format!("invalid semver `{input}`: empty pre-release"));
                }
                (c, Some(p.to_owned()))
            }
            None => (s, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(format!("invalid semver `{input}`"));
        }
        let parse_num = |p: &str| -> Result<u64, String> {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid semver `{input}`"));
            }
            p.parse::<u64>()
                .map_err(|_| format!("invalid semver `{input}`"))
        };
        let major = parse_num(parts[0])?;
        let minor = if parts.len() >= 2 { parse_num(parts[1])? } else { 0 };
        let patch = if parts.len() == 3 { parse_num(parts[2])? } else { 0 };
        Ok(Self { major, minor, patch, pre })
    }

    pub fn format(&self) -> String {
        match &self.pre {
            Some(p) => format!("{}.{}.{}-{p}", self.major, self.minor, self.patch),
            None => format!("{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // normal release > pre-release
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Any,
    Exact(Semver),
    Gt(Semver),
    Ge(Semver),
    Lt(Semver),
    Le(Semver),
    Caret { min: Semver, upper: Semver },
    Tilde { min: Semver, upper: Semver },
}

/// Comma-separated Semver constraint expression (AND of comparators).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionReq {
    raw: String,
    ops: Vec<Op>,
}

impl VersionReq {
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return Ok(Self {
                raw: if trimmed.is_empty() { "*".into() } else { trimmed.to_owned() },
                ops: vec![Op::Any],
            });
        }
        let mut ops = Vec::new();
        for clause in trimmed.split(',') {
            let c = clause.trim();
            if c.is_empty() {
                continue;
            }
            if c == "*" {
                ops.push(Op::Any);
            } else if let Some(rest) = c.strip_prefix(">=") {
                ops.push(Op::Ge(Semver::parse(rest)?));
            } else if let Some(rest) = c.strip_prefix("<=") {
                ops.push(Op::Le(Semver::parse(rest)?));
            } else if let Some(rest) = c.strip_prefix('>') {
                ops.push(Op::Gt(Semver::parse(rest)?));
            } else if let Some(rest) = c.strip_prefix('<') {
                ops.push(Op::Lt(Semver::parse(rest)?));
            } else if let Some(rest) = c.strip_prefix('=') {
                ops.push(Op::Exact(Semver::parse(rest)?));
            } else if let Some(rest) = c.strip_prefix('^') {
                let min = Semver::parse(rest)?;
                let upper = if min.major > 0 {
                    Semver { major: min.major + 1, minor: 0, patch: 0, pre: None }
                } else if min.minor > 0 {
                    Semver { major: 0, minor: min.minor + 1, patch: 0, pre: None }
                } else {
                    Semver { major: 0, minor: 0, patch: min.patch + 1, pre: None }
                };
                ops.push(Op::Caret { min, upper });
            } else if let Some(rest) = c.strip_prefix('~') {
                let parts = rest.trim().split('.').count();
                let min = Semver::parse(rest)?;
                let upper = if parts == 1 {
                    Semver { major: min.major + 1, minor: 0, patch: 0, pre: None }
                } else {
                    Semver { major: min.major, minor: min.minor + 1, patch: 0, pre: None }
                };
                ops.push(Op::Tilde { min, upper });
            } else {
                ops.push(Op::Exact(Semver::parse(c)?));
            }
        }
        if ops.is_empty() {
            return Err(format!("empty version requirement `{input}`"));
        }
        Ok(Self { raw: trimmed.to_owned(), ops })
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn matches(&self, v: &Semver) -> bool {
        self.ops.iter().all(|op| match op {
            Op::Any => v.pre.is_none(),
            Op::Exact(target) => v == target,
            Op::Gt(target) => v > target,
            Op::Ge(target) => v >= target,
            Op::Lt(target) => v < target,
            Op::Le(target) => v <= target,
            Op::Caret { min, upper } | Op::Tilde { min, upper } => {
                if v.pre.is_some() && min.pre.is_none() {
                    return false;
                }
                v >= min && v < upper
            }
        })
    }
}

/// Source artifact descriptor inside a registry release entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseSource {
    /// Local path relative to the registry directory (or absolute path).
    Path(PathBuf),
    /// Git repository URL + exact commit / tag.
    Git { url: String, rev: String },
}

/// Single published version entry in a registry index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryRelease {
    pub name: String,
    pub version: Semver,
    pub source: ReleaseSource,
    pub sha256: Option<String>,
    pub yanked: bool,
    /// Transitive registry dependencies: `dep_name -> semver_req`.
    pub deps: BTreeMap<String, String>,
    pub registry_name: String,
}

/// Resolved package chosen by the Semver solver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPackage {
    pub name: String,
    pub release: RegistryRelease,
}

/// Resolve a registry location string (named registry from `cel.config`, or `CEL_REGISTRY` env).
pub fn resolve_registry_location(
    registry_name: Option<&str>,
    registries: &BTreeMap<String, String>,
    project_root: &Path,
) -> Result<(String, String), String> {
    let key = registry_name.unwrap_or("default");
    if let Some(loc) = registries.get(key) {
        return Ok((key.to_owned(), normalize_registry_location(loc, project_root)));
    }
    if registry_name.is_none() {
        if let Ok(env_loc) = std::env::var("CEL_REGISTRY") {
            let trimmed = env_loc.trim();
            if !trimmed.is_empty() {
                return Ok((
                    "default".to_owned(),
                    normalize_registry_location(trimmed, project_root),
                ));
            }
        }
    }
    Err(format!(
        "unknown registry `{key}`; declare `{{registries, [{{{key}, \"<dir-or-url>\"}}]}}.` in cel.config or set CEL_REGISTRY"
    ))
}

fn normalize_registry_location(loc: &str, project_root: &Path) -> String {
    let trimmed = loc.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.trim_end_matches('/').to_owned();
    }
    let stripped = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let p = Path::new(stripped);
    if p.is_absolute() {
        p.to_string_lossy().into_owned()
    } else {
        project_root.join(p).to_string_lossy().into_owned()
    }
}

/// Load all published releases for `package` from a local directory or static HTTP/HTTPS registry.
pub fn load_package_releases(
    registry_name: &str,
    registry_loc: &str,
    package: &str,
) -> Result<Vec<RegistryRelease>, String> {
    let raw_json = if registry_loc.starts_with("http://") || registry_loc.starts_with("https://") {
        let pkg_url = format!("{registry_loc}/packages/{package}.json");
        fetch_http_text(&pkg_url).or_else(|_| {
            let idx_url = format!("{registry_loc}/index.json");
            fetch_http_text(&idx_url)
        })?
    } else {
        let dir = Path::new(registry_loc);
        let per_pkg = dir.join("packages").join(format!("{package}.json"));
        let combined = dir.join("index.json");
        if per_pkg.is_file() {
            fs::read_to_string(&per_pkg)
                .map_err(|e| format!("cannot read registry index {}: {e}", per_pkg.display()))?
        } else if combined.is_file() {
            fs::read_to_string(&combined)
                .map_err(|e| format!("cannot read registry index {}: {e}", combined.display()))?
        } else {
            return Err(format!(
                "package `{package}` not found in registry `{registry_name}` ({registry_loc})"
            ));
        }
    };

    let base_dir = if registry_loc.starts_with("http://") || registry_loc.starts_with("https://") {
        None
    } else {
        Some(PathBuf::from(registry_loc))
    };
    parse_releases_json(&raw_json, package, registry_name, base_dir.as_deref())
}

fn fetch_http_text(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "15", url])
        .output()
        .map_err(|e| format!("failed to invoke curl for {url}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("HTTP fetch {url} failed: {}", stderr.trim()));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("non-UTF-8 response from {url}: {e}"))
}

/// Parse either a per-package JSON array (`[ {...}, ... ]`) or a combined index object
/// (`{ "packages": { "<name>": [ {...}, ... ] } }`).
pub fn parse_releases_json(
    raw: &str,
    package: &str,
    registry_name: &str,
    registry_dir: Option<&Path>,
) -> Result<Vec<RegistryRelease>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid registry JSON for `{package}`: {e}"))?;
    let arr = if let Some(a) = val.as_array() {
        a
    } else if let Some(a) = val
        .get("packages")
        .and_then(|p| p.get(package))
        .and_then(|v| v.as_array())
    {
        a
    } else if let Some(a) = val.get("versions").and_then(|v| v.as_array()) {
        a
    } else {
        return Err(format!(
            "package `{package}` not found in registry `{registry_name}` index"
        ));
    };

    let mut releases = Vec::with_capacity(arr.len());
    for entry in arr {
        let ver_str = entry
            .get("version")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("missing `version` field in `{package}` registry entry"))?;
        let version = Semver::parse(ver_str)?;
        let yanked = entry
            .get("yanked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sha256 = entry
            .get("sha256")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned());
        let source = parse_release_source(entry, package, registry_dir)?;
        let mut deps = BTreeMap::new();
        if let Some(obj) = entry.get("deps").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                let req = v.as_str().ok_or_else(|| {
                    format!("invalid dependency constraint for `{k}` in `{package}@{ver_str}`")
                })?;
                // Validate constraint syntax upfront
                let _ = VersionReq::parse(req)?;
                deps.insert(k.clone(), req.to_owned());
            }
        }
        releases.push(RegistryRelease {
            name: package.to_owned(),
            version,
            source,
            sha256,
            yanked,
            deps,
            registry_name: registry_name.to_owned(),
        });
    }
    // Sort descending so highest compatible version is preferred first.
    releases.sort_by(|a, b| b.version.cmp(&a.version));
    Ok(releases)
}

fn parse_release_source(
    entry: &serde_json::Value,
    package: &str,
    registry_dir: Option<&Path>,
) -> Result<ReleaseSource, String> {
    if let Some(src) = entry.get("source") {
        if let Some(p) = src.get("path").and_then(|v| v.as_str()) {
            let pb = Path::new(p);
            let resolved = if pb.is_absolute() {
                pb.to_path_buf()
            } else if let Some(base) = registry_dir {
                base.join(pb)
            } else {
                pb.to_path_buf()
            };
            return Ok(ReleaseSource::Path(resolved));
        }
        if let Some(git) = src.get("git") {
            let url = git
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("missing `source.git.url` for `{package}`"))?;
            let rev = git
                .get("rev")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("missing `source.git.rev` for `{package}`"))?;
            return Ok(ReleaseSource::Git {
                url: url.to_owned(),
                rev: rev.to_owned(),
            });
        }
    }
    if let Some(p) = entry.get("path").and_then(|v| v.as_str()) {
        let pb = Path::new(p);
        let resolved = if pb.is_absolute() {
            pb.to_path_buf()
        } else if let Some(base) = registry_dir {
            base.join(pb)
        } else {
            pb.to_path_buf()
        };
        return Ok(ReleaseSource::Path(resolved));
    }
    Err(format!(
        "missing valid `source` (`path` or `git`) in registry entry for `{package}`"
    ))
}

/// Resolve a set of root registry requirements `(name, req_str, registry_name)` with full
/// transitive backtracking. Prefers locked versions (when `pinned` matches) and otherwise
/// selects the highest non-yanked compatible Semver release for every package.
pub fn resolve_registry_deps<F>(
    roots: &[(String, String, String)],
    pinned: &BTreeMap<String, (String, Semver)>,
    mut loader: F,
) -> Result<BTreeMap<String, RegistryRelease>, String>
where
    F: FnMut(&str, &str) -> Result<Vec<RegistryRelease>, String>,
{
    let mut cache: BTreeMap<(String, String), Vec<RegistryRelease>> = BTreeMap::new();
    let mut constraints: BTreeMap<String, Vec<(String, VersionReq, String)>> = BTreeMap::new();
    for (name, req_str, reg_name) in roots {
        let req = VersionReq::parse(req_str)?;
        constraints
            .entry(name.clone())
            .or_default()
            .push(("root".into(), req, reg_name.clone()));
    }

    let mut chosen: BTreeMap<String, RegistryRelease> = BTreeMap::new();
    if solve_backtrack(&mut constraints, &mut chosen, pinned, &mut cache, &mut loader)? {
        Ok(chosen)
    } else {
        let summary: Vec<String> = constraints
            .iter()
            .map(|(pkg, reqs)| {
                let list: Vec<String> = reqs
                    .iter()
                    .map(|(by, r, _)| format!("{} (by {by})", r.raw()))
                    .collect();
                format!("{pkg}: [{}]", list.join(", "))
            })
            .collect();
        Err(format!(
            "cannot resolve compatible Semver versions for registry dependencies: {}",
            summary.join("; ")
        ))
    }
}

fn solve_backtrack<F>(
    constraints: &mut BTreeMap<String, Vec<(String, VersionReq, String)>>,
    chosen: &mut BTreeMap<String, RegistryRelease>,
    pinned: &BTreeMap<String, (String, Semver)>,
    cache: &mut BTreeMap<(String, String), Vec<RegistryRelease>>,
    loader: &mut F,
) -> Result<bool, String>
where
    F: FnMut(&str, &str) -> Result<Vec<RegistryRelease>, String>,
{
    // Pick the next unresolved package in deterministic alphabetical order.
    let next_pkg = constraints
        .keys()
        .find(|pkg| !chosen.contains_key(*pkg))
        .cloned();
    let Some(pkg) = next_pkg else {
        return Ok(true);
    };

    let reqs = constraints.get(&pkg).cloned().unwrap_or_default();
    let reg_name = reqs
        .first()
        .map(|(_, _, r)| r.clone())
        .unwrap_or_else(|| "default".into());
    // Ensure all constraints on `pkg` agree on the same registry if explicitly specified.
    if let Some((_, _, other_reg)) = reqs.iter().find(|(_, _, r)| r != &reg_name) {
        return Err(format!(
            "conflicting registries for package `{pkg}`: `{reg_name}` vs `{other_reg}`"
        ));
    }

    let key = (reg_name.clone(), pkg.clone());
    if !cache.contains_key(&key) {
        let loaded = loader(&reg_name, &pkg)?;
        cache.insert(key.clone(), loaded);
    }
    let all_releases = cache.get(&key).cloned().unwrap_or_default();

    // Order candidates: pinned compatible version first (if any), then highest non-yanked.
    let mut candidates: Vec<RegistryRelease> = Vec::new();
    if let Some((pin_reg, pin_ver)) = pinned.get(&pkg) {
        if pin_reg == &reg_name {
            if let Some(rel) = all_releases.iter().find(|r| &r.version == pin_ver) {
                if reqs.iter().all(|(_, req, _)| req.matches(&rel.version)) {
                    candidates.push(rel.clone());
                }
            }
        }
    }
    for rel in &all_releases {
        if rel.yanked {
            continue;
        }
        if candidates.iter().any(|c| c.version == rel.version) {
            continue;
        }
        if reqs.iter().all(|(_, req, _)| req.matches(&rel.version)) {
            candidates.push(rel.clone());
        }
    }

    for cand in candidates {
        // Check transitive deps against already-chosen packages first.
        let mut parsed_deps = Vec::with_capacity(cand.deps.len());
        let mut compatible = true;
        for (dep_name, dep_req_str) in &cand.deps {
            let dep_req = VersionReq::parse(dep_req_str)?;
            if let Some(already) = chosen.get(dep_name) {
                if !dep_req.matches(&already.version) {
                    compatible = false;
                    break;
                }
            }
            parsed_deps.push((dep_name.clone(), dep_req));
        }
        if !compatible {
            continue;
        }

        let origin = format!("{}@{}", pkg, cand.version.format());
        chosen.insert(pkg.clone(), cand.clone());
        for (dep_name, dep_req) in &parsed_deps {
            constraints
                .entry(dep_name.clone())
                .or_default()
                .push((origin.clone(), dep_req.clone(), reg_name.clone()));
        }

        if solve_backtrack(constraints, chosen, pinned, cache, loader)? {
            return Ok(true);
        }

        // Backtrack
        chosen.remove(&pkg);
        for (dep_name, _) in &parsed_deps {
            if let Some(list) = constraints.get_mut(dep_name) {
                list.pop();
                if list.is_empty() {
                    constraints.remove(dep_name);
                }
            }
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_ordering_and_requirements() {
        let v100 = Semver::parse("1.0.0").unwrap();
        let v123 = Semver::parse("1.2.3").unwrap();
        let v123_alpha = Semver::parse("1.2.3-alpha.1").unwrap();
        let v200 = Semver::parse("2.0.0").unwrap();
        assert!(v123_alpha < v123);
        assert!(v100 < v123 && v123 < v200);

        let caret = VersionReq::parse("^1.2.0").unwrap();
        assert!(caret.matches(&v123));
        assert!(!caret.matches(&v100));
        assert!(!caret.matches(&v200));
        assert!(!caret.matches(&v123_alpha));

        let caret_zero = VersionReq::parse("^0.2.1").unwrap();
        assert!(caret_zero.matches(&Semver::parse("0.2.9").unwrap()));
        assert!(!caret_zero.matches(&Semver::parse("0.3.0").unwrap()));

        let tilde = VersionReq::parse("~1.2.0").unwrap();
        assert!(tilde.matches(&v123));
        assert!(!tilde.matches(&Semver::parse("1.3.0").unwrap()));

        let range = VersionReq::parse(">=1.0.0, <1.5.0").unwrap();
        assert!(range.matches(&v123));
        assert!(!range.matches(&Semver::parse("1.5.0").unwrap()));
    }

    #[test]
    fn backtracking_resolver_handles_diamond_and_yanked_releases() {
        let index = r#"{
          "packages": {
            "app_a": [
              { "version": "1.1.0", "path": "a-1.1", "deps": { "shared": "^2.0" } },
              { "version": "1.0.0", "path": "a-1.0", "deps": { "shared": "^1.0" } }
            ],
            "app_b": [
              { "version": "1.0.0", "path": "b-1.0", "deps": { "shared": "^1.2" } }
            ],
            "shared": [
              { "version": "2.0.0", "path": "s-2.0" },
              { "version": "1.5.0", "path": "s-1.5", "yanked": true },
              { "version": "1.4.2", "path": "s-1.4.2" },
              { "version": "1.1.0", "path": "s-1.1.0" }
            ]
          }
        }"#;

        let roots = vec![
            ("app_a".into(), "^1.0".into(), "default".into()),
            ("app_b".into(), "^1.0".into(), "default".into()),
        ];
        let solved = resolve_registry_deps(&roots, &BTreeMap::new(), |reg, pkg| {
            parse_releases_json(index, pkg, reg, None)
        })
        .unwrap();

        // Solver must backtrack from app_a@1.1.0 (needs shared ^2.0) to app_a@1.0.0,
        // and skip yanked shared@1.5.0 to pick shared@1.4.2.
        assert_eq!(solved["app_a"].version.format(), "1.0.0");
        assert_eq!(solved["app_b"].version.format(), "1.0.0");
        assert_eq!(solved["shared"].version.format(), "1.4.2");
    }

    #[test]
    fn resolver_reports_unsatisfiable_conflict() {
        let index = r#"{
          "packages": {
            "a": [{ "version": "1.0.0", "path": "a", "deps": { "core": "^1.0" } }],
            "b": [{ "version": "1.0.0", "path": "b", "deps": { "core": "^2.0" } }],
            "core": [
              { "version": "1.0.0", "path": "c1" },
              { "version": "2.0.0", "path": "c2" }
            ]
          }
        }"#;
        let roots = vec![
            ("a".into(), "^1.0".into(), "default".into()),
            ("b".into(), "^1.0".into(), "default".into()),
        ];
        let err = resolve_registry_deps(&roots, &BTreeMap::new(), |reg, pkg| {
            parse_releases_json(index, pkg, reg, None)
        })
        .unwrap_err();
        assert!(err.contains("cannot resolve compatible Semver versions"));
    }
}
