//! Dependency fetcher (`cel get-deps`) and auto-fetch before compilation.
//! Supports local path dependencies and Git dependencies (default/branch/tag/rev),
//! transitive `cel.config` resolution, and deterministic `cel.lock` generation.
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use crate::config::{DepSpec, GitRef, ProjectConfig};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepsReport {
    pub deps_dir: PathBuf,
    pub fetched: usize,
    pub updated: usize,
    pub cached: usize,
    pub local: usize,
    pub lock_file: Option<PathBuf>,
    pub names: Vec<String>,
}

/// Ensure all declared (and transitive) dependencies are present without
/// forcing network updates on already-fetched dependencies.
pub fn ensure_deps(cfg: &ProjectConfig) -> Result<DepsReport, String> {
    fetch_deps(cfg, false)
}

/// Fetch all direct and transitive dependencies into `<root>/_build/deps/<name>`.
/// When `update` is true, existing Git checkouts are refreshed from their remotes.
pub fn fetch_deps(cfg: &ProjectConfig, update: bool) -> Result<DepsReport, String> {
    let deps_dir = cfg.deps_dir();
    let mut queue: VecDeque<(String, DepSpec, PathBuf)> = VecDeque::new();
    for (name, spec) in &cfg.deps {
        queue.push_back((name.clone(), spec.clone(), cfg.root.clone()));
    }

    let mut resolved_specs: BTreeMap<String, DepSpec> = BTreeMap::new();
    let lock_read_path = {
        let cel_lock = cfg.root.join("cel.lock");
        if cel_lock.is_file() {
            cel_lock
        } else {
            cfg.root.join("ucell.lock")
        }
    };
    let existing_lock = load_lock_file(&lock_read_path)?;
    let mut locked: BTreeMap<String, (String, String, Option<String>)> = BTreeMap::new();
    let mut fetched = 0usize;
    let mut updated = 0usize;
    let mut cached = 0usize;
    let mut local = 0usize;
    let mut names = Vec::new();

    while let Some((name, spec, owner_root)) = queue.pop_front() {
        let spec = match spec {
            DepSpec::Path(ref path) => DepSpec::Path(owner_root.join(path).canonicalize()
                .map_err(|e| format!("local dependency `{name}` not found at {}: {e}", owner_root.join(path).display()))?),
            other => other,
        };
        if let Some(prev) = resolved_specs.get(&name) {
            if prev != &spec {
                return Err(format!(
                    "conflicting declarations for dependency `{name}`: `{prev:?}` vs `{spec:?}`"
                ));
            }
            continue;
        }
        resolved_specs.insert(name.clone(), spec.clone());
        names.push(name.clone());

        let dep_root = match spec {
            DepSpec::Path(rel) => {
                let target = owner_root.join(&rel);
                if !target.is_dir() {
                    return Err(format!(
                        "local dependency `{name}` not found at {}",
                        target.display()
                    ));
                }
                local += 1;
                target
            }
            DepSpec::Git { url, git_ref } => {
                validate_dep_name(&name)?;
                fs::create_dir_all(&deps_dir)
                    .map_err(|e| format!("cannot create {}: {e}", deps_dir.display()))?;
                let target = deps_dir.join(&name);
                let pinned = if !update { existing_lock.get(&name) } else { None };
                if let Some((locked_url, _, _)) = pinned {
                    if locked_url != &url {
                        return Err(format!(
                            "dependency `{name}` URL changed from locked `{locked_url}` to `{url}`; run with update to refresh cel.lock"
                        ));
                    }
                }
                if target.is_dir() {
                    if update {
                        sync_origin_url(&target, &url)?;
                        run_git(&target, &["fetch", "--all", "--tags", "--prune"])?;
                        checkout_remote_ref(&target, &git_ref)?;
                        updated += 1;
                    } else {
                        if let Some((_, locked_rev, _)) = pinned {
                            verify_clean_worktree(&target, &name)?;
                            let cur = git_head_rev(&target)?;
                            if &cur != locked_rev
                                && run_git(&target, &["checkout", "--detach", locked_rev, "--"]).is_err()
                            {
                                sync_origin_url(&target, &url)?;
                                run_git(&target, &["fetch", "--all", "--tags"])?;
                                run_git(&target, &["checkout", "--detach", locked_rev, "--"])?;
                            }
                        }
                        cached += 1;
                    }
                } else {
                    clone_git(&url, &target, &git_ref)?;
                    if let Some((_, locked_rev, _)) = pinned {
                        run_git(&target, &["checkout", "--detach", locked_rev, "--"])?;
                    }
                    fetched += 1;
                }
                let rev = git_head_rev(&target)?;
                let content_hash = compute_dir_sha256(&target)?;
                if !update {
                    if let Some((_, _, Some(locked_hash))) = pinned {
                        if locked_hash != &content_hash {
                            return Err(format!(
                                "dependency `{name}` content hash mismatch: expected `{locked_hash}`, got `{content_hash}`; run with --update to refresh cel.lock"
                            ));
                        }
                    }
                }
                locked.insert(name.clone(), (url, rev, Some(content_hash)));
                target
            }
        };

        // Load transitive dependencies if the dependency has its own cel.config / ucell.config / rebar.config.
        let has_config = ["cel.config", "ucell.config", "rebar.config", "uMakefile", "Emakefile"]
            .iter()
            .any(|f| dep_root.join(f).is_file());
        if has_config {
            let sub_cfg = ProjectConfig::load(&dep_root)
                .map_err(|e| format!("invalid config in dependency `{name}`: {e}"))?;
            for (sub_name, sub_spec) in sub_cfg.deps {
                // Push even if already seen so conflicting transitive declarations are diagnosed.
                queue.push_back((sub_name, sub_spec, dep_root.clone()));
            }
        }
    }

    let lock_file = if !locked.is_empty() {
        let path = cfg.root.join("cel.lock");
        let mut content = String::from("%% Auto-generated by cel get-deps\n{cel_lock, 1, [\n");
        for (idx, (name, (url, rev, hash))) in locked.iter().enumerate() {
            let comma = if idx + 1 < locked.len() { "," } else { "" };
            let url_esc = url.replace('\\', "\\\\").replace('"', "\\\"");
            if let Some(digest) = hash {
                content.push_str(&format!("  {{{name}, {{git, \"{url_esc}\", \"{rev}\", \"{digest}\"}}}}{comma}\n"));
            } else {
                content.push_str(&format!("  {{{name}, {{git, \"{url_esc}\", \"{rev}\"}}}}{comma}\n"));
            }
        }
        content.push_str("]}.\n");
        atomic_write_lock(&path, content.as_bytes())?;
        Some(path)
    } else {
        None
    };

    Ok(DepsReport {
        deps_dir,
        fetched,
        updated,
        cached,
        local,
        lock_file,
        names,
    })
}

fn validate_git_arg(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('-')
        || value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        return Err(format!("invalid git {label}: `{value}`"));
    }
    Ok(())
}

fn clone_git(url: &str, target: &Path, git_ref: &GitRef) -> Result<(), String> {
    validate_git_arg(url, "url")?;
    let mut cmd = Command::new("git");
    cmd.arg("clone").arg("--quiet");
    match git_ref {
        GitRef::Branch(b) | GitRef::Tag(b) => {
            validate_git_arg(b, "ref")?;
            cmd.arg("--branch").arg(b);
        }
        GitRef::Rev(rev) => {
            validate_git_arg(rev, "rev")?;
        }
        GitRef::Default => {}
    }
    cmd.arg("--").arg(url).arg(target);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git clone for {url}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git clone {url} failed: {}", stderr.trim()));
    }
    if let GitRef::Rev(rev) = git_ref {
        run_git(target, &["checkout", "--quiet", "--detach", rev, "--"])?;
    }
    Ok(())
}

fn sync_origin_url(target: &Path, expected_url: &str) -> Result<(), String> {
    validate_git_arg(expected_url, "url")?;
    let out = Command::new("git")
        .current_dir(target)
        .args(["remote", "get-url", "origin"])
        .output()
        .map_err(|e| format!("failed to inspect git remote: {e}"))?;
    if out.status.success() {
        let current = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if current != expected_url {
            run_git(target, &["remote", "set-url", "origin", "--", expected_url])?;
        }
    }
    Ok(())
}

fn atomic_write_lock(target: &Path, bytes: &[u8]) -> Result<(), String> {
    static NEXT_LOCK_TMP: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_LOCK_TMP.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = target.with_file_name(format!(".cel.lock.{pid}.{seq}.tmp"));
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

fn verify_clean_worktree(target: &Path, name: &str) -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(target)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|e| format!("failed to verify worktree for `{name}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git status failed while verifying locked dependency `{name}`: {}",
            stderr.trim()
        ));
    }
    if !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
        return Err(format!(
            "locked dependency `{name}` has local uncommitted modifications; clean it or re-fetch"
        ));
    }
    Ok(())
}

fn checkout_remote_ref(target: &Path, git_ref: &GitRef) -> Result<(), String> {
    match git_ref {
        GitRef::Default => {
            if run_git(target, &["checkout", "--quiet", "--detach", "origin/HEAD", "--"]).is_err() {
                run_git(target, &["pull", "--ff-only", "--quiet"])?;
            }
            Ok(())
        }
        GitRef::Branch(b) => {
            validate_git_arg(b, "branch")?;
            let remote_ref = format!("origin/{b}");
            if run_git(target, &["checkout", "--quiet", "--detach", &remote_ref, "--"]).is_err() {
                run_git(target, &["checkout", "--quiet", b, "--"])?;
            }
            Ok(())
        }
        GitRef::Tag(t) => {
            validate_git_arg(t, "tag")?;
            run_git(target, &["checkout", "--quiet", "--detach", t, "--"])
        }
        GitRef::Rev(r) => {
            validate_git_arg(r, "rev")?;
            run_git(target, &["checkout", "--quiet", "--detach", r, "--"])
        }
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git {:?} in {}: {e}", args, dir.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {:?} failed: {}", args, stderr.trim()));
    }
    Ok(())
}

fn git_head_rev(dir: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("failed to read git HEAD in {}: {e}", dir.display()))?;
    if !out.status.success() {
        return Err(format!("git rev-parse HEAD failed in {}", dir.display()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) fn validate_dep_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(format!("invalid dependency name `{name}`"));
    }
    Ok(())
}

fn is_valid_git_sha(rev: &str) -> bool {
    (rev.len() == 40 || rev.len() == 64) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_quoted_str(input: &str) -> Result<(String, &str), String> {
    let s = input.trim_start();
    let Some(rest) = s.strip_prefix('"') else {
        return Err("expected quoted string in cel.lock".into());
    };
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &rest[idx + 1..])),
            '\\' => {
                let Some((_, esc)) = chars.next() else {
                    return Err("unterminated escape in cel.lock".into());
                };
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    Err("unterminated string in cel.lock".into())
}

fn load_lock_file(path: &Path) -> Result<BTreeMap<String, (String, String, Option<String>)>, String> {
    let mut out = BTreeMap::new();
    if !path.is_file() {
        return Ok(out);
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut saw_header = false;
    let mut saw_footer = false;
    for (line_no, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('%') {
            continue;
        }
        if !saw_header {
            if trimmed == "{cel_lock, 1, [" || trimmed == "{ucell_lock, 1, [" {
                saw_header = true;
                continue;
            }
            return Err(format!(
                "malformed cel.lock header at line {}: `{trimmed}`",
                line_no + 1
            ));
        }
        if trimmed == "]}." {
            saw_footer = true;
            continue;
        }
        if saw_footer {
            return Err(format!("trailing content after cel.lock footer at line {}", line_no + 1));
        }
        let entry = trimmed.strip_suffix(',').unwrap_or(trimmed);
        let Some(inner) = entry.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return Err(format!("malformed cel.lock entry at line {}", line_no + 1));
        };
        let Some((name_part, rest)) = inner.split_once(',') else {
            return Err(format!("malformed cel.lock entry at line {}", line_no + 1));
        };
        let name = name_part.trim();
        validate_dep_name(name)?;
        let Some(git_inner) = rest
            .trim()
            .strip_prefix("{git,")
            .and_then(|s| s.strip_suffix('}'))
        else {
            return Err(format!("malformed git spec in cel.lock at line {}", line_no + 1));
        };
        let (url, after_url) = parse_quoted_str(git_inner)?;
        let Some(after_comma) = after_url.trim_start().strip_prefix(',') else {
            return Err(format!("missing rev comma in cel.lock at line {}", line_no + 1));
        };
        let (rev, trailing) = parse_quoted_str(after_comma)?;
        let content_hash = if trailing.trim().is_empty() {
            None
        } else {
            let Some(after_hash_comma) = trailing.trim_start().strip_prefix(',') else {
                return Err(format!("unexpected trailing tokens in cel.lock at line {}", line_no + 1));
            };
            let (digest, rest2) = parse_quoted_str(after_hash_comma)?;
            if !rest2.trim().is_empty() {
                return Err(format!("unexpected trailing tokens in cel.lock at line {}", line_no + 1));
            }
            if !is_valid_content_hash(&digest) {
                return Err(format!("invalid locked content hash `{digest}` at line {}", line_no + 1));
            }
            Some(digest)
        };
        if !is_valid_git_sha(&rev) {
            return Err(format!("invalid locked git revision `{rev}` at line {}", line_no + 1));
        }
        if out.insert(name.to_owned(), (url, rev, content_hash)).is_some() {
            return Err(format!("duplicate dependency `{name}` in cel.lock"));
        }
    }
    if !saw_header || !saw_footer {
        return Err("incomplete cel.lock file".into());
    }
    Ok(out)
}


fn is_valid_content_hash(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else { return false; };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Deterministic SHA-256 digest over all non-git files under `dir`.
pub fn compute_dir_sha256(dir: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    collect_files_for_hash(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for rel in files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        hasher.update(rel_str.as_bytes());
        hasher.update(&[0u8]);
        let bytes = fs::read(dir.join(&rel))
            .map_err(|e| format!("cannot read {} for lock hash: {e}", rel.display()))?;
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in digest {
        hex.push(HEX[(b >> 4) as usize] as char);
        hex.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(hex)
}

fn collect_files_for_hash(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(cur)
        .map_err(|e| format!("cannot read directory {}: {e}", cur.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == "_build" || name_str == "target" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| format!("file_type error: {e}"))?;
        if ft.is_dir() {
            collect_files_for_hash(root, &path, out)?;
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
    Ok(())
}

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }
    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        for chunk in data.chunks_exact(64) {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = data.chunks_exact(64).remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }
    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] { *b = 0; }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] { *b = 0; }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
            0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
            0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
            0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
            0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
            0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
            0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}

#[cfg(test)]
mod lock_security_tests {
    use super::*;

    #[test]
    fn load_lock_file_roundtrips_escaped_quotes_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("cel-lock-sec-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let good = dir.join("good.lock");
        fs::write(
            &good,
            format!("%% Auto-generated\n{{cel_lock, 1, [\n  {{demo, {{git, \"https://example.com/a\\\"b.git\", \"{sha}\"}}}}\n]}}.\n"),
        )
        .unwrap();
        let parsed = load_lock_file(&good).expect("valid lock should parse");
        assert_eq!(parsed.get("demo").unwrap().0, "https://example.com/a\"b.git");
        assert_eq!(parsed.get("demo").unwrap().1, sha);

        let bad_sha = dir.join("bad_sha.lock");
        fs::write(
            &bad_sha,
            "{cel_lock, 1, [\n  {demo, {git, \"https://example.com/a.git\", \"--upload-pack=evil\"}}\n]}.\n",
        )
        .unwrap();
        assert!(load_lock_file(&bad_sha).is_err());

        let bad_line = dir.join("bad_line.lock");
        fs::write(&bad_line, "{cel_lock, 1, [\n  corrupted_entry\n]}.\n").unwrap();
        assert!(load_lock_file(&bad_line).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_clean_worktree_fails_closed_on_non_git_dir_and_atomic_lock_roundtrips() {
        let dir = std::env::temp_dir().join(format!("cel-deps-aud07-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A non-git directory must fail closed rather than silently succeeding.
        assert!(verify_clean_worktree(&dir, "broken_dep").is_err());

        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let lock = dir.join("cel.lock");
        let body = format!(
            "%% Auto-generated by cel get-deps\n{{cel_lock, 1, [\n  {{dep, {{git, \"https://example.com/d.git\", \"{sha}\"}}}}\n]}}.\n"
        );
        atomic_write_lock(&lock, body.as_bytes()).unwrap();
        let parsed = load_lock_file(&lock).unwrap();
        assert_eq!(parsed.get("dep").unwrap().1, sha);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_args_reject_leading_dash_and_control_chars() {
        assert!(validate_git_arg("--upload-pack=evil", "url").is_err());
        assert!(validate_git_arg("-oProxyCommand=evil", "ref").is_err());
        assert!(validate_git_arg("https://example.com/a.git
", "url").is_err());
        assert!(validate_git_arg("https://example.com/a.git", "url").is_ok());
        assert!(validate_git_arg("main", "branch").is_ok());
    }

    #[test]
    fn content_hash_roundtrips_in_lock_and_detects_tampering() {
        let dir = std::env::temp_dir().join(format!("cel-lock-hash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.cer"), "module a. f(): i64 -> 1.\n").unwrap();
        let h1 = compute_dir_sha256(&dir).unwrap();
        assert!(is_valid_content_hash(&h1));

        let lock_path = dir.join("cel.lock");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let body = format!("{{cel_lock, 1, [\n  {{demo, {{git, \"https://example.com/demo.git\", \"{sha}\", \"{h1}\"}}}}\n]}}.\n");
        atomic_write_lock(&lock_path, body.as_bytes()).unwrap();
        let parsed = load_lock_file(&lock_path).unwrap();
        assert_eq!(parsed.get("demo").unwrap().2.as_deref(), Some(h1.as_str()));

        fs::write(dir.join("src/a.cer"), "module a. f(): i64 -> 2.\n").unwrap();
        let h2 = compute_dir_sha256(&dir).unwrap();
        assert_ne!(h1, h2);
        let _ = fs::remove_dir_all(&dir);
    }
}
