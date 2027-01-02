//! Unified cross-platform non-blocking filesystem watcher core (`std.fs_watch`).
//!
//! Shared by both:
//! - `std_io::protocols::fs_watch` (`ProtocolHub` / `ScheduledActor` / `CodeServer` / `eSync`), and
//! - `ProcIoBridge` (`ProcFsWatchBridge` for stackless C1M Cranelift JIT `(0, 0)` zero-fallback processes).
//!
//! Key guarantees:
//! - **Zero C1M scheduler stall (`0 µs`)**: OS kernel watching (`inotify`, `FSEvents`,
//!   `ReadDirectoryChangesW`, `kqueue`) or `PollWatcher` runs off-scheduler; waiting coroutines
//!   park cleanly and wake in coalesced batches.
//! - **True kernel-level directory pruning & rich file filtering**: On per-directory backends
//!   (`inotify`, `kqueue`, and `PollWatcher`), excluded directories (such as `.git`, `.svn`,
//!   `.hg`, `.idea`, `.vscode`, `node_modules`, hidden dirs, and user-specified subtrees) are
//!   pruned *before* registering OS watch descriptors—consuming **0 kernel watches** and generating
//!   **0 syscalls / 0 wakeups** when VCS or IDE metadata churns. Newly created subdirectories at
//!   runtime are dynamically filtered and attached off-callback without race gaps.
//! - **Zero idle timer threads**: Sliding-window debounce (`debounce_ms` with `max_batch_wait`
//!   anti-starvation cap) arms timers on demand only while events are actively coalescing.
//! - **Atomic-save & overflow safety**: Editor `write(.tmp) -> rename(target)` and `remove + create`
//!   sequences fold into `'modify'` rather than cancelling out; `Flag::Rescan` (`IN_Q_OVERFLOW`)
//!   or pending-cap saturation sets an `'overflow'` marker so callers (such as `eSync`) self-heal
//!   via incremental content-hash rescan.
//! - **Actionable unsupported-platform & restricted-container diagnostics**: Explicitly reports
//!   unsupported targets or blocked/exhausted native kernel backends in `'native'` mode, and
//!   transparently degrades to `PollWatcher` (including mid-watch `max_user_watches` exhaustion)
//!   in `'auto'` mode.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use cel_proc::{Pid, ProcHandle};
use celc_mir::sum_layout::SharedBytes;
use glob::{MatchOptions, Pattern as GlobPattern};
use indexmap::{IndexMap, IndexSet};
use notify::event::{CreateKind, EventKind, ModifyKind, RenameMode};
use notify::{
    Config as NotifyConfig, Error as NotifyError, ErrorKind as NotifyErrorKind, Event,
    PollWatcher, RecommendedWatcher, RecursiveMode, Watcher, WatcherKind,
};
use tokio::sync::Notify;
use walkdir::WalkDir;

use crate::proc_io_bridge::{on_proc_socket_owner_exit, IoPollOutcome, PendingIoOp};

/// Dedicated handle tag bit for C1M `ProcFsWatchBridge` handles (disjoint from `H3_HANDLE_BIT` bit 61
/// and `ProtocolSlab` bit 63).
pub(crate) const FS_WATCH_HANDLE_BIT: u64 = 1u64 << 59;

/// Filter flag bit 0: ignore hidden directories and hidden dotfiles (`.`-prefixed), unless matched by `allow_hidden`.
pub const FILTER_IGNORE_HIDDEN: u64 = 1 << 0;
/// Filter flag bit 1: ignore editor swap/lock/backup/temp files (`*~`, `*.swp`, `.#*`, `#*#`, `4913`, `*.tmp`, etc.).
pub const FILTER_IGNORE_TEMP: u64 = 1 << 1;
/// Filter flag bit 2: match file extensions case-insensitively.
pub const FILTER_CASE_INSENSITIVE_EXT: u64 = 1 << 2;

/// Default excluded VCS, IDE, and package-cache directory basenames pruned at the OS watch layer.
const DEFAULT_EXCLUDED_DIR_NAMES: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".bzr",
    ".jj",
    ".idea",
    ".vscode",
    ".vs",
    ".fleet",
    ".cursor",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".gradle",
    ".cache",
];

/// Maximum unique coalesced paths buffered in a single debounce window before setting `overflowed`.
const MAX_PENDING_PATHS: usize = 4096;

/// Maximum events emitted per `recv` return (`250` `{kind, path}` pairs = `500` `Binary` elements,
/// safely within `ProtocolHub::admission_parts`'s `1024`-element and `256 KiB` vector budget).
const MAX_EVENTS_PER_CHUNK: usize = 250;

static LIVE_WATCHER_INSTANCES: AtomicUsize = AtomicUsize::new(0);

/// Returns total currently live `FsWatchInstance` handles across the process (for leak verification gates).
pub fn live_fs_watch_instances() -> usize {
    LIVE_WATCHER_INSTANCES.load(Ordering::Acquire)
}

#[inline]
pub(crate) fn is_proc_fs_watch_handle(handle: u64) -> bool {
    (handle & FS_WATCH_HANDLE_BIT) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchModeReq {
    Auto,
    Native,
    Poll,
}

impl WatchModeReq {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "" | "auto" => Ok(Self::Auto),
            "native" => Ok(Self::Native),
            "poll" => Ok(Self::Poll),
            other => Err(format!(
                "invalid fs_watch mode `{other}`: expected 'auto', 'native', or 'poll'"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoalescedKind {
    Create,
    Modify,
    Remove,
    Rename,
}

impl CoalescedKind {
    #[inline]
    fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Create => b"create",
            Self::Modify => b"modify",
            Self::Remove => b"remove",
            Self::Rename => b"rename",
        }
    }

    /// Fold sequential events on the same path within one debounce window without losing
    /// editor atomic-save sequences (`remove` + `create`/`modify`/`rename` -> `modify`).
    #[inline]
    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::Create, Self::Modify) => Self::Create,
            (Self::Create, Self::Remove) => Self::Remove,
            (Self::Create, Self::Rename) => Self::Rename,
            (Self::Remove, Self::Create | Self::Modify | Self::Rename) => Self::Modify,
            (Self::Modify, Self::Create | Self::Modify) => Self::Modify,
            (Self::Modify, Self::Remove) => Self::Remove,
            (Self::Modify, Self::Rename) => Self::Modify,
            (Self::Rename, Self::Create | Self::Modify) => Self::Modify,
            (Self::Rename, Self::Remove) => Self::Remove,
            (_, other) => other,
        }
    }
}

#[derive(Clone, Debug)]
struct CompiledGlob {
    pattern: GlobPattern,
    has_slash: bool,
}

impl CompiledGlob {
    fn compile(raw: &str) -> Result<Self, String> {
        let normalized = raw.replace('\\', "/");
        let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
        let pattern = GlobPattern::new(trimmed)
            .map_err(|e| format!("invalid fs_watch glob pattern `{raw}`: {e}"))?;
        Ok(Self {
            pattern,
            has_slash: trimmed.contains('/'),
        })
    }

    #[inline]
    fn matches(&self, base_name: &str, rel_watch: &str, rel_io: Option<&str>, opts: MatchOptions) -> bool {
        if !self.has_slash && self.pattern.matches_with(base_name, opts) {
            return true;
        }
        if self.pattern.matches_with(rel_watch, opts) {
            return true;
        }
        if let Some(rio) = rel_io {
            if rio != rel_watch && self.pattern.matches_with(rio, opts) {
                return true;
            }
        }
        false
    }
}

/// Rich directory & file filter evaluated both when attaching OS kernel watch descriptors
/// (pruning excluded directory trees completely) and inside the raw event callback before
/// locking `InboxState` or arming debounce timers.
#[derive(Clone, Debug)]
pub(crate) struct WatchFilter {
    pub(crate) ignore_hidden: bool,
    pub(crate) ignore_temp: bool,
    pub(crate) case_insensitive_ext: bool,
    exclude_dir_names: HashSet<String>,
    exclude_dir_rel_prefixes: Vec<String>,
    exclude_dir_globs: Vec<CompiledGlob>,
    include_exts: HashSet<String>,
    exclude_exts: HashSet<String>,
    include_globs: Vec<CompiledGlob>,
    exclude_file_globs: Vec<CompiledGlob>,
    allow_hidden_names: HashSet<String>,
    allow_hidden_rel_prefixes: Vec<String>,
}

#[inline]
fn path_has_rel_prefix(path: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

#[inline]
fn clean_rel_rule_str(io_root: &Path, raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let as_path = Path::new(trimmed);
    if as_path.is_absolute() {
        let cleaned = strip_verbatim_prefix(as_path);
        if let Ok(stripped) = cleaned.strip_prefix(io_root) {
            if let Some(rel) = components_to_forward_slash(stripped) {
                if rel != "." {
                    return (rel, true);
                }
            }
        }
        if let Ok(canon) = canonicalize_clean(&cleaned) {
            if let Ok(stripped) = canon.strip_prefix(io_root) {
                if let Some(rel) = components_to_forward_slash(stripped) {
                    if rel != "." {
                        return (rel, true);
                    }
                }
            }
        }
    }
    let unified = trimmed.replace('\\', "/");
    let had_leading_dot_slash = unified.starts_with("./");
    let mut s = unified.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let s = s.trim_matches('/');
    let anchored = had_leading_dot_slash || s.contains('/');
    (s.to_owned(), anchored)
}

#[inline]
fn normalize_ext_token(raw: &str, lower: bool) -> String {
    let trimmed = raw.trim().trim_start_matches('.');
    if lower {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

#[inline]
fn is_temp_or_backup_filename(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.ends_with('~')
        || name.starts_with(".#")
        || (name.len() >= 2 && name.starts_with('#') && name.ends_with('#'))
        || name == "4913"
        || name.eq_ignore_ascii_case("thumbs.db")
        || name == ".DS_Store"
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    const TEMP_SUFFIXES: &[&str] = &[
        ".swp",
        ".swo",
        ".swx",
        ".swn",
        ".tmp",
        ".temp",
        ".bak",
        ".orig",
        ".jb_tmp___",
        ".jb_old___",
        ".jb_bak___",
        ".part",
        ".crdownload",
    ];
    TEMP_SUFFIXES.iter().any(|suf| lower.ends_with(suf))
}

impl WatchFilter {
    /// Default out-of-the-box filter active on `fs_watch:open()`:
    /// prunes `.git`, `.svn`, `.hg`, `.idea`, `.vscode`, `node_modules`, hidden dotfiles/dotdirs,
    /// and editor swap/temp/backup files right at the OS watch layer.
    pub(crate) fn default_preset() -> Self {
        let mut exclude_dir_names = HashSet::with_capacity(DEFAULT_EXCLUDED_DIR_NAMES.len());
        for &d in DEFAULT_EXCLUDED_DIR_NAMES {
            exclude_dir_names.insert(d.to_owned());
        }
        Self {
            ignore_hidden: true,
            ignore_temp: true,
            case_insensitive_ext: true,
            exclude_dir_names,
            exclude_dir_rel_prefixes: Vec::new(),
            exclude_dir_globs: Vec::new(),
            include_exts: HashSet::new(),
            exclude_exts: HashSet::new(),
            include_globs: Vec::new(),
            exclude_file_globs: Vec::new(),
            allow_hidden_names: HashSet::new(),
            allow_hidden_rel_prefixes: Vec::new(),
        }
    }

    pub(crate) fn from_flags_and_rules(
        io_root: &Path,
        flags: u64,
        rules: &[String],
    ) -> Result<Self, String> {
        let ignore_hidden = (flags & FILTER_IGNORE_HIDDEN) != 0;
        let ignore_temp = (flags & FILTER_IGNORE_TEMP) != 0;
        let case_insensitive_ext = (flags & FILTER_CASE_INSENSITIVE_EXT) != 0;

        let mut filter = Self {
            ignore_hidden,
            ignore_temp,
            case_insensitive_ext,
            exclude_dir_names: HashSet::new(),
            exclude_dir_rel_prefixes: Vec::new(),
            exclude_dir_globs: Vec::new(),
            include_exts: HashSet::new(),
            exclude_exts: HashSet::new(),
            include_globs: Vec::new(),
            exclude_file_globs: Vec::new(),
            allow_hidden_names: HashSet::new(),
            allow_hidden_rel_prefixes: Vec::new(),
        };

        for rule in rules {
            let trimmed = rule.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((tag, payload)) = trimmed.split_once(':') else {
                return Err(format!(
                    "invalid fs_watch filter rule `{trimmed}`: expected `<tag>:<pattern>` (ed/ie/ee/ig/eg/ah)"
                ));
            };
            let val = payload.trim();
            if val.is_empty() {
                continue;
            }
            match tag {
                "ed" => {
                    let (cleaned, anchored) = clean_rel_rule_str(io_root, val);
                    if !cleaned.is_empty() {
                        if anchored {
                            if !filter.exclude_dir_rel_prefixes.contains(&cleaned) {
                                filter.exclude_dir_rel_prefixes.push(cleaned);
                            }
                        } else {
                            filter.exclude_dir_names.insert(cleaned);
                        }
                    }
                }
                "ie" => {
                    let ext = normalize_ext_token(val, case_insensitive_ext);
                    if !ext.is_empty() {
                        filter.include_exts.insert(ext);
                    }
                }
                "ee" => {
                    let ext = normalize_ext_token(val, case_insensitive_ext);
                    if !ext.is_empty() {
                        filter.exclude_exts.insert(ext);
                    }
                }
                "ig" => {
                    filter.include_globs.push(CompiledGlob::compile(val)?);
                }
                "eg" => {
                    if let Some(dir_pat) = val.strip_suffix('/') {
                        if !dir_pat.trim().is_empty() {
                            filter
                                .exclude_dir_globs
                                .push(CompiledGlob::compile(dir_pat.trim())?);
                        }
                    } else {
                        filter.exclude_file_globs.push(CompiledGlob::compile(val)?);
                    }
                }
                "ah" => {
                    let (cleaned, anchored) = clean_rel_rule_str(io_root, val);
                    if !cleaned.is_empty() {
                        if anchored {
                            if !filter.allow_hidden_rel_prefixes.contains(&cleaned) {
                                filter.allow_hidden_rel_prefixes.push(cleaned);
                            }
                        } else {
                            filter.allow_hidden_names.insert(cleaned);
                        }
                    }
                }
                other => {
                    return Err(format!(
                        "unknown fs_watch filter rule tag `{other}` in `{trimmed}`: expected ed, ie, ee, ig, eg, or ah"
                    ));
                }
            }
        }

        Ok(filter)
    }

    #[inline]
    fn glob_match_options(&self) -> MatchOptions {
        MatchOptions {
            case_sensitive: !self.case_insensitive_ext,
            require_literal_separator: false,
            require_literal_leading_dot: false,
        }
    }

    #[inline]
    fn is_hidden_allowed(&self, seg: &str, rel_watch: &str, rel_io: Option<&str>) -> bool {
        if self.allow_hidden_names.contains(seg) {
            return true;
        }
        for prefix in &self.allow_hidden_rel_prefixes {
            if path_has_rel_prefix(rel_watch, prefix)
                || rel_io.is_some_and(|rio| path_has_rel_prefix(rio, prefix))
            {
                return true;
            }
        }
        false
    }

    /// Checks whether a directory at `rel_watch` (relative to its watched logical root) and
    /// `rel_io` (relative to `io_root`) is allowed to be traversed and watched by the OS kernel.
    pub(crate) fn allows_dir_rel(&self, rel_io: Option<&str>, rel_watch: &str) -> bool {
        for prefix in &self.exclude_dir_rel_prefixes {
            if (!rel_watch.is_empty() && path_has_rel_prefix(rel_watch, prefix))
                || rel_io.is_some_and(|rio| rio != "." && path_has_rel_prefix(rio, prefix))
            {
                return false;
            }
        }

        if rel_watch.is_empty() || rel_watch == "." {
            return true;
        }

        let opts = self.glob_match_options();
        let mut prefix_end = 0usize;
        for (idx, seg) in rel_watch.split('/').enumerate() {
            if seg.is_empty() {
                continue;
            }
            if idx == 0 {
                prefix_end = seg.len();
            } else {
                prefix_end += 1 + seg.len();
            }
            let partial_watch = &rel_watch[..prefix_end];
            if self.exclude_dir_names.contains(seg) {
                return false;
            }
            if self.ignore_hidden
                && seg.starts_with('.')
                && seg != "."
                && seg != ".."
                && !self.is_hidden_allowed(seg, partial_watch, rel_io)
            {
                return false;
            }
            for dg in &self.exclude_dir_globs {
                if dg.matches(seg, partial_watch, rel_io, opts) {
                    return false;
                }
            }
        }

        true
    }

    pub(crate) fn allows_dir_abs(&self, io_root: &Path, watch_root: &Path, dir: &Path) -> bool {
        let Ok(stripped_watch) = dir.strip_prefix(watch_root) else {
            return false;
        };
        let Some(rel_watch) = components_to_forward_slash(stripped_watch) else {
            return false;
        };
        let rel_watch_str = if rel_watch == "." { "" } else { rel_watch.as_str() };
        let rel_io_owned = dir
            .strip_prefix(io_root)
            .ok()
            .and_then(components_to_forward_slash);
        self.allows_dir_rel(rel_io_owned.as_deref(), rel_watch_str)
    }

    /// Checks whether a file at `rel_watch` (relative to its matched `LogicalRoot`) and `rel_io`
    /// (relative to `io_root`) passes all directory, hidden, temp/swap, extension, and glob filters.
    pub(crate) fn allows_file_rel(&self, rel_io: &str, rel_watch: &str, is_single_file_root: bool) -> bool {
        let (parent_watch, base_name) = if is_single_file_root || rel_watch.is_empty() || rel_watch == "." {
            let b = rel_io.rsplit('/').next().unwrap_or(rel_io);
            ("", b)
        } else if let Some((parent, base)) = rel_watch.rsplit_once('/') {
            (parent, base)
        } else {
            ("", rel_watch)
        };

        if base_name.is_empty() || base_name == "." {
            return false;
        }

        if !parent_watch.is_empty() {
            let parent_io = rel_io.rsplit_once('/').map(|(p, _)| p);
            if !self.allows_dir_rel(parent_io, parent_watch) {
                return false;
            }
        } else if let Some((parent_io, _)) = rel_io.rsplit_once('/') {
            // Even for direct children of `watch_root`, reject if `watch_root` itself lies inside an
            // explicitly excluded `io_root`-relative subtree (`ed:sub/blocked`).
            for prefix in &self.exclude_dir_rel_prefixes {
                if path_has_rel_prefix(parent_io, prefix) {
                    return false;
                }
            }
        }

        let rel_for_match = if rel_watch.is_empty() || rel_watch == "." {
            rel_io
        } else {
            rel_watch
        };

        if self.ignore_hidden
            && !is_single_file_root
            && base_name.starts_with('.')
            && !self.is_hidden_allowed(base_name, rel_for_match, Some(rel_io))
        {
            return false;
        }

        let file_ext = Path::new(base_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                if self.case_insensitive_ext {
                    e.to_ascii_lowercase()
                } else {
                    e.to_owned()
                }
            });

        let explicitly_included_ext = file_ext
            .as_deref()
            .is_some_and(|ext| self.include_exts.contains(ext));

        if self.ignore_temp && !explicitly_included_ext && is_temp_or_backup_filename(base_name) {
            return false;
        }

        if let Some(ext) = file_ext.as_deref() {
            if self.exclude_exts.contains(ext) {
                return false;
            }
        }

        let opts = self.glob_match_options();
        for eg in &self.exclude_file_globs {
            if eg.matches(base_name, rel_for_match, Some(rel_io), opts) {
                return false;
            }
        }

        let has_pos_ext = !self.include_exts.is_empty();
        let has_pos_glob = !self.include_globs.is_empty();
        if has_pos_ext || has_pos_glob {
            if explicitly_included_ext {
                return true;
            }
            if has_pos_glob
                && self
                    .include_globs
                    .iter()
                    .any(|ig| ig.matches(base_name, rel_for_match, Some(rel_io), opts))
            {
                return true;
            }
            return false;
        }

        true
    }
}

#[inline]
fn native_kind_label(kind: WatcherKind) -> Option<&'static str> {
    match kind {
        WatcherKind::Inotify => Some("inotify"),
        WatcherKind::Fsevent => Some("fsevents"),
        WatcherKind::ReadDirectoryChangesWatcher => Some("windows"),
        WatcherKind::Kqueue => Some("kqueue"),
        _ => None,
    }
}

/// Returns whether a `WatcherKind` attaches per-directory watches (benefiting from pruned-tree
/// `NonRecursive` directory registration so `.git`/`.svn`/`.idea`/`node_modules` get **0** watches).
#[inline]
fn backend_uses_per_dir_pruning(is_poll: bool) -> bool {
    if is_poll {
        return true;
    }
    matches!(
        <RecommendedWatcher as Watcher>::kind(),
        WatcherKind::Inotify | WatcherKind::Kqueue | WatcherKind::PollWatcher
    )
}

/// Returns whether the compiled target platform provides a native OS kernel filesystem event backend.
pub fn is_native_platform_supported() -> bool {
    if cfg!(target_family = "wasm") {
        return false;
    }
    native_kind_label(<RecommendedWatcher as Watcher>::kind()).is_some()
}

/// Returns whether background `PollWatcher` threads are supported on the compiled target platform.
pub fn is_poll_platform_supported() -> bool {
    !cfg!(target_family = "wasm")
}

/// Structured single-line capability summary for startup checks and diagnostics.
pub fn platform_info_string() -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let native = if cfg!(target_family = "wasm") {
        "unsupported"
    } else {
        native_kind_label(<RecommendedWatcher as Watcher>::kind()).unwrap_or("unsupported")
    };
    let poll = if is_poll_platform_supported() {
        "supported"
    } else {
        "unsupported"
    };
    format!("os={os},arch={arch},native={native},poll={poll}")
}

fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let Some(s) = p.to_str() else {
        return p.to_path_buf();
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

fn canonicalize_clean(p: &Path) -> io::Result<PathBuf> {
    p.canonicalize().map(|c| strip_verbatim_prefix(&c))
}

fn components_to_forward_slash(rel: &Path) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os_str) => {
                let s = os_str.to_str()?;
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        Some(".".to_owned())
    } else {
        Some(parts.join("/"))
    }
}

fn resolve_event_abs_under_root(io_root: &Path, raw: &Path) -> Option<(PathBuf, String)> {
    let cleaned = strip_verbatim_prefix(raw);
    let abs = if cleaned.starts_with(io_root) {
        cleaned
    } else if let Ok(canon) = canonicalize_clean(&cleaned) {
        if !canon.starts_with(io_root) {
            return None;
        }
        canon
    } else {
        let parent = cleaned.parent()?;
        let canon_parent = canonicalize_clean(parent).ok()?;
        if !canon_parent.starts_with(io_root) {
            return None;
        }
        canon_parent.join(cleaned.file_name()?)
    };

    let stripped = abs.strip_prefix(io_root).ok()?;
    let rel_io = components_to_forward_slash(stripped)?;
    Some((abs, rel_io))
}

fn is_quota_or_unsupported_err(err: &NotifyError) -> bool {
    match &err.kind {
        NotifyErrorKind::MaxFilesWatch => true,
        NotifyErrorKind::Io(io_err) => matches!(
            io_err.raw_os_error(),
            Some(1 | 13 | 23 | 24 | 28 | 38 | 45 | 95)
        ) || matches!(
            io_err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
        ),
        NotifyErrorKind::Generic(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("unsupported")
                || lower.contains("not implemented")
                || lower.contains("watch limit")
                || lower.contains("too many open files")
                || lower.contains("no space left")
        }
        _ => false,
    }
}

fn classify_fallback_tag(err: &NotifyError) -> &'static str {
    match &err.kind {
        NotifyErrorKind::MaxFilesWatch => "max_watches_exceeded",
        NotifyErrorKind::Io(io_err) => match io_err.raw_os_error() {
            Some(23 | 24) => "inotify_fd_limit_reached",
            Some(28) => "inotify_watch_quota_exceeded",
            Some(38 | 45 | 95) => "kernel_syscall_unsupported",
            Some(1 | 13) => "container_sandbox_blocked",
            _ if io_err.kind() == io::ErrorKind::Unsupported => "kernel_syscall_unsupported",
            _ => "native_init_io_error",
        },
        _ => "native_backend_error",
    }
}

fn format_native_startup_error(stage: &str, err: &NotifyError) -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    match &err.kind {
        NotifyErrorKind::MaxFilesWatch => format!(
            "fs_watch native backend failed during {stage} on {os}/{arch}: OS watch quota exhausted ({err}); \
             increase sysctl fs.inotify.max_user_watches / fs.inotify.max_user_instances, or use mode 'auto'/'poll' (CEL_FS_WATCH_POLL_MS=500)"
        ),
        NotifyErrorKind::Io(io_err) if matches!(io_err.raw_os_error(), Some(23 | 24 | 28)) => format!(
            "fs_watch native backend failed during {stage} on {os}/{arch}: OS file descriptor or inotify instance/watch quota exhausted ({io_err}); \
             increase ulimit -n and sysctl fs.inotify.max_user_instances / fs.inotify.max_user_watches, or use mode 'auto'/'poll' (CEL_FS_WATCH_POLL_MS=500)"
        ),
        NotifyErrorKind::Io(io_err)
            if matches!(io_err.raw_os_error(), Some(1 | 13 | 38 | 45 | 95))
                || io_err.kind() == io::ErrorKind::Unsupported =>
        {
            format!(
                "fs_watch native backend is unsupported or blocked by host kernel/container sandbox during {stage} on {os}/{arch} ({io_err}); \
                 switch to mode 'auto' or 'poll' (or set CEL_FS_WATCH_POLL_MS=500)"
            )
        }
        _ => format!(
            "fs_watch native backend failed during {stage} on {os}/{arch}: {err}; \
             switch to mode 'auto' or 'poll' (or set CEL_FS_WATCH_POLL_MS=500)"
        ),
    }
}

#[derive(Clone, Debug)]
struct LogicalRoot {
    path: PathBuf,
    recursive: bool,
    is_dir: bool,
}

fn find_best_logical_root<'a>(roots: &'a [LogicalRoot], abs_path: &Path) -> Option<&'a LogicalRoot> {
    let mut best: Option<&'a LogicalRoot> = None;
    let mut best_len = 0usize;
    for r in roots {
        if abs_path.starts_with(&r.path) {
            let len = r.path.as_os_str().len();
            let better = match best {
                None => true,
                Some(prev) => len > best_len || (len == best_len && r.recursive && !prev.recursive),
            };
            if better {
                best = Some(r);
                best_len = len;
            }
        }
    }
    best
}

struct InboxState {
    pending_map: IndexMap<String, CoalescedKind>,
    overflowed: bool,
    first_event_at: Option<Instant>,
    last_event_at: Option<Instant>,
    ready_batches: VecDeque<Vec<SharedBytes>>,
    c1m_waiter: Option<(ProcHandle, Pid)>,
    c1m_timer_armed: bool,
}

pub(crate) struct WatchInbox {
    io_root: PathBuf,
    debounce: Duration,
    max_batch_wait: Duration,
    closed: AtomicBool,
    pruned_tree_active: AtomicBool,
    filter: RwLock<Arc<WatchFilter>>,
    logical_roots: RwLock<Arc<Vec<LogicalRoot>>>,
    known_watched_dirs: RwLock<Arc<HashSet<PathBuf>>>,
    owner_instance: OnceLock<Weak<FsWatchInstance>>,
    state: Mutex<InboxState>,
    async_notify: Notify,
}

enum AuxCmd {
    DebounceWake(Arc<WatchInbox>, Duration),
    DynamicDirs {
        instance: Weak<FsWatchInstance>,
        added: Vec<PathBuf>,
        removed: Vec<PathBuf>,
    },
}

fn fswatch_aux_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("failed to initialize fs_watch auxiliary runtime")
    })
}

static AUX_THREAD_STARTED: AtomicBool = AtomicBool::new(false);
static AUX_TX: OnceLock<tokio::sync::mpsc::UnboundedSender<AuxCmd>> = OnceLock::new();

fn send_aux_cmd(cmd: AuxCmd) {
    let tx = AUX_TX.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AuxCmd>();
        if !AUX_THREAD_STARTED.swap(true, Ordering::AcqRel) {
            std::thread::Builder::new()
                .name("cel-fswatch-aux".into())
                .stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES)
                .spawn(move || {
                    fswatch_aux_runtime().block_on(async move {
                        while let Some(cmd) = rx.recv().await {
                            match cmd {
                                AuxCmd::DebounceWake(inbox, dur) => {
                                    tokio::spawn(async move {
                                        let mut wait = dur;
                                        loop {
                                            tokio::time::sleep(wait).await;
                                            if inbox.closed.load(Ordering::Acquire) {
                                                inbox.disarm_and_wake_c1m();
                                                break;
                                            }
                                            match inbox.try_flush_or_remaining_c1m(Instant::now()) {
                                                Ok(waker_opt) => {
                                                    if let Some((ph, pid)) = waker_opt {
                                                        let _ = ph.notify_io_ready(pid);
                                                    }
                                                    break;
                                                }
                                                Err(rem) => {
                                                    wait = rem;
                                                }
                                            }
                                        }
                                    });
                                }
                                AuxCmd::DynamicDirs {
                                    instance,
                                    added,
                                    removed,
                                } => {
                                    if let Some(inst) = instance.upgrade() {
                                        inst.handle_dynamic_dir_changes(&added, &removed);
                                    }
                                }
                            }
                        }
                    });
                })
                .expect("failed to spawn cel-fswatch-aux thread");
        }
        tx
    });
    let _ = tx.send(cmd);
}

fn schedule_c1m_debounce_wakeup(inbox: Arc<WatchInbox>, initial_sleep: Duration) {
    send_aux_cmd(AuxCmd::DebounceWake(inbox, initial_sleep));
}

impl WatchInbox {
    fn new(io_root: PathBuf, debounce_ms: u64, filter: Arc<WatchFilter>, pruned: bool) -> Arc<Self> {
        let clamped_ms = debounce_ms.min(60_000);
        let debounce = Duration::from_millis(clamped_ms);
        let max_batch_wait = if clamped_ms == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis((clamped_ms.saturating_mul(4)).clamp(40, 60_000))
        };
        Arc::new(Self {
            io_root,
            debounce,
            max_batch_wait,
            closed: AtomicBool::new(false),
            pruned_tree_active: AtomicBool::new(pruned),
            filter: RwLock::new(filter),
            logical_roots: RwLock::new(Arc::new(Vec::new())),
            known_watched_dirs: RwLock::new(Arc::new(HashSet::new())),
            owner_instance: OnceLock::new(),
            state: Mutex::new(InboxState {
                pending_map: IndexMap::new(),
                overflowed: false,
                first_event_at: None,
                last_event_at: None,
                ready_batches: VecDeque::new(),
                c1m_waiter: None,
                c1m_timer_armed: false,
            }),
            async_notify: Notify::new(),
        })
    }

    fn disarm_and_wake_c1m(&self) {
        let waiter = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.c1m_timer_armed = false;
            g.c1m_waiter.take()
        };
        if let Some((ph, pid)) = waiter {
            let _ = ph.notify_io_ready(pid);
        }
    }

    fn remaining_debounce_locked(&self, st: &InboxState, now: Instant) -> Option<Duration> {
        if st.pending_map.is_empty() && !st.overflowed {
            return None;
        }
        if self.debounce.is_zero() {
            return Some(Duration::ZERO);
        }
        let first = st.first_event_at.unwrap_or(now);
        let last = st.last_event_at.unwrap_or(now);
        let since_first = now.saturating_duration_since(first);
        let since_last = now.saturating_duration_since(last);
        if since_last >= self.debounce || since_first >= self.max_batch_wait {
            return Some(Duration::ZERO);
        }
        let rem_debounce = self.debounce.saturating_sub(since_last);
        let rem_max = self.max_batch_wait.saturating_sub(since_first);
        Some(rem_debounce.min(rem_max))
    }

    fn drain_pending_into_batches_locked(st: &mut InboxState) {
        if !st.overflowed && st.pending_map.is_empty() {
            return;
        }
        let mut current = Vec::with_capacity(
            ((st.pending_map.len() + usize::from(st.overflowed)).min(MAX_EVENTS_PER_CHUNK)) * 2,
        );
        let mut pairs_in_chunk = 0usize;

        if st.overflowed {
            st.overflowed = false;
            current.push(SharedBytes::from(b"overflow".as_slice()));
            current.push(SharedBytes::new());
            pairs_in_chunk += 1;
        }

        for (path, kind) in st.pending_map.drain(..) {
            if pairs_in_chunk >= MAX_EVENTS_PER_CHUNK {
                st.ready_batches.push_back(std::mem::take(&mut current));
                pairs_in_chunk = 0;
            }
            current.push(SharedBytes::from(kind.as_bytes()));
            current.push(SharedBytes::from_vec(path.into_bytes()));
            pairs_in_chunk += 1;
        }
        if !current.is_empty() {
            st.ready_batches.push_back(current);
        }
        st.first_event_at = None;
        st.last_event_at = None;
    }

    fn try_flush_or_remaining_c1m(
        &self,
        now: Instant,
    ) -> Result<Option<(ProcHandle, Pid)>, Duration> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match self.remaining_debounce_locked(&g, now) {
            None => {
                g.c1m_timer_armed = false;
                Ok(if !g.ready_batches.is_empty() {
                    g.c1m_waiter.take()
                } else {
                    None
                })
            }
            Some(rem) if rem.is_zero() => {
                Self::drain_pending_into_batches_locked(&mut g);
                g.c1m_timer_armed = false;
                Ok(g.c1m_waiter.take())
            }
            Some(rem) => Err(rem),
        }
    }

    fn record_rel_locked(st: &mut InboxState, rel: String, kind: CoalescedKind, now: Instant) {
        if let Some(existing) = st.pending_map.get_mut(&rel) {
            *existing = existing.merge(kind);
        } else if st.pending_map.len() >= MAX_PENDING_PATHS {
            st.overflowed = true;
        } else {
            st.pending_map.insert(rel, kind);
        }
        if st.first_event_at.is_none() {
            st.first_event_at = Some(now);
        }
        st.last_event_at = Some(now);
    }

    fn push_ready_rel_events(self: &Arc<Self>, events: &[(String, CoalescedKind)]) {
        if events.is_empty() || self.closed.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let mut c1m_immediate_wake = None;
        let mut c1m_schedule_delay = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for (rel, kind) in events {
                Self::record_rel_locked(&mut st, rel.clone(), *kind, now);
            }
            if self.debounce.is_zero() {
                Self::drain_pending_into_batches_locked(&mut st);
                c1m_immediate_wake = st.c1m_waiter.take();
            } else if st.c1m_waiter.is_some() && !st.c1m_timer_armed {
                st.c1m_timer_armed = true;
                c1m_schedule_delay = Some(self.debounce.min(self.max_batch_wait));
            }
        }
        self.async_notify.notify_waiters();
        if let Some((ph, pid)) = c1m_immediate_wake {
            let _ = ph.notify_io_ready(pid);
        } else if let Some(delay) = c1m_schedule_delay {
            schedule_c1m_debounce_wakeup(Arc::clone(self), delay);
        }
    }

    /// Evaluates one raw candidate path against logical roots and `WatchFilter` BEFORE acquiring
    /// the `InboxState` mutex. Returns `Some((rel_io, kind))` only for permitted file events.
    fn classify_candidate_path(
        &self,
        filter: &WatchFilter,
        roots: &[LogicalRoot],
        known_dirs: &HashSet<PathBuf>,
        pruned_mode: bool,
        raw_path: &Path,
        kind: CoalescedKind,
        may_create_dir: bool,
        new_dirs_out: &mut Vec<PathBuf>,
        removed_dirs_out: &mut Vec<PathBuf>,
    ) -> Option<(String, CoalescedKind)> {
        let (abs, rel_io) = resolve_event_abs_under_root(&self.io_root, raw_path)?;
        let root = find_best_logical_root(roots, &abs)?;

        if !root.is_dir {
            // Single-file watch root (`abs == root.path`)
            if abs == root.path && filter.allows_file_rel(&rel_io, "", true) {
                return Some((rel_io, kind));
            }
            return None;
        }

        let stripped_watch = abs.strip_prefix(&root.path).ok()?;
        let rel_watch_raw = components_to_forward_slash(stripped_watch)?;
        if rel_watch_raw == "." {
            // Ignore metadata/open events on the watched root directory inode itself.
            return None;
        }

        // Enforce NonRecursive (`addOnly`) isolation across ALL OS backends (including macOS FSEvents).
        if !root.recursive && rel_watch_raw.contains('/') {
            return None;
        }

        if kind == CoalescedKind::Remove {
            if known_dirs.contains(&abs) {
                if pruned_mode {
                    removed_dirs_out.push(abs);
                }
                return None;
            }
        } else if abs.is_dir() {
            // Directory creation or move-in: attach dynamic pruned watches ONLY if under a recursive root
            // and permitted by `WatchFilter` (so `.git`, `.svn`, `.idea`, `node_modules` get 0 watches!).
            if pruned_mode
                && may_create_dir
                && root.recursive
                && !known_dirs.contains(&abs)
                && filter.allows_dir_rel(Some(&rel_io), &rel_watch_raw)
            {
                new_dirs_out.push(abs);
            }
            return None;
        }

        if filter.allows_file_rel(&rel_io, &rel_watch_raw, false) {
            Some((rel_io, kind))
        } else {
            None
        }
    }

    fn handle_notify_result(self: &Arc<Self>, res: notify::Result<Event>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }

        let filter = self
            .filter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let roots = self
            .logical_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let known_dirs = self
            .known_watched_dirs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let pruned_mode = self.pruned_tree_active.load(Ordering::Acquire);

        let mut accepted: Vec<(String, CoalescedKind)> = Vec::new();
        let mut new_dirs: Vec<PathBuf> = Vec::new();
        let mut removed_dirs: Vec<PathBuf> = Vec::new();
        let mut set_overflow = false;

        match res {
            Ok(event) => {
                if event.need_rescan() {
                    set_overflow = true;
                }
                match event.kind {
                    EventKind::Access(_) | EventKind::Other => {}
                    EventKind::Create(ck) => {
                        let may_dir = matches!(ck, CreateKind::Folder | CreateKind::Any | CreateKind::Other);
                        for p in &event.paths {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                CoalescedKind::Create,
                                may_dir,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Remove(_) => {
                        for p in &event.paths {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                CoalescedKind::Remove,
                                false,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                        for p in &event.paths {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                CoalescedKind::Remove,
                                false,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                        for p in &event.paths {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                CoalescedKind::Modify,
                                true,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                        if let Some(from_p) = event.paths.first() {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                from_p,
                                CoalescedKind::Remove,
                                false,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                        if let Some(to_p) = event.paths.get(1) {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                to_p,
                                CoalescedKind::Modify,
                                true,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(_)) => {
                        for p in &event.paths {
                            let exists = p.exists();
                            let k = if exists {
                                CoalescedKind::Modify
                            } else {
                                CoalescedKind::Remove
                            };
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                k,
                                exists,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                    EventKind::Modify(_) | EventKind::Any => {
                        for p in &event.paths {
                            if let Some(item) = self.classify_candidate_path(
                                &filter,
                                &roots,
                                &known_dirs,
                                pruned_mode,
                                p,
                                CoalescedKind::Modify,
                                false,
                                &mut new_dirs,
                                &mut removed_dirs,
                            ) {
                                accepted.push(item);
                            }
                        }
                    }
                }
            }
            Err(_) => {
                set_overflow = true;
            }
        }

        if !new_dirs.is_empty() || !removed_dirs.is_empty() {
            if let Some(weak_inst) = self.owner_instance.get() {
                send_aux_cmd(AuxCmd::DynamicDirs {
                    instance: weak_inst.clone(),
                    added: new_dirs,
                    removed: removed_dirs,
                });
            }
        }

        // Fast exit: if every path in this event was pruned/filtered (e.g. `.idea/workspace.xml`,
        // `.git/index.lock`, `.foo.cer.swp`, non-monitored extensions), do NOT lock `InboxState`
        // and do NOT arm any timer or wake any Actor!
        if accepted.is_empty() && !set_overflow {
            return;
        }

        let now = Instant::now();
        let mut c1m_immediate_wake: Option<(ProcHandle, Pid)> = None;
        let mut c1m_schedule_delay: Option<Duration> = None;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if set_overflow {
                st.overflowed = true;
                if st.first_event_at.is_none() {
                    st.first_event_at = Some(now);
                }
                st.last_event_at = Some(now);
            }
            for (rel, kind) in accepted {
                Self::record_rel_locked(&mut st, rel, kind, now);
            }
            if self.debounce.is_zero() {
                Self::drain_pending_into_batches_locked(&mut st);
                c1m_immediate_wake = st.c1m_waiter.take();
            } else if st.c1m_waiter.is_some() && !st.c1m_timer_armed {
                st.c1m_timer_armed = true;
                c1m_schedule_delay = Some(self.debounce.min(self.max_batch_wait));
            }
        }

        self.async_notify.notify_waiters();
        if let Some((ph, pid)) = c1m_immediate_wake {
            let _ = ph.notify_io_ready(pid);
        } else if let Some(delay) = c1m_schedule_delay {
            schedule_c1m_debounce_wakeup(Arc::clone(self), delay);
        }
    }

    pub(crate) fn try_pop_ready_sync(&self) -> Option<Result<Vec<SharedBytes>, String>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rem) = self.remaining_debounce_locked(&st, Instant::now()) {
            if rem.is_zero() {
                Self::drain_pending_into_batches_locked(&mut st);
            }
        }
        if let Some(batch) = st.ready_batches.pop_front() {
            return Some(Ok(batch));
        }
        if self.closed.load(Ordering::Acquire) {
            return Some(Err("fs_watch handle closed".into()));
        }
        None
    }

    pub(crate) async fn recv_async(&self) -> Result<Vec<SharedBytes>, String> {
        loop {
            let notified = self.async_notify.notified();
            let sleep_opt = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rem) = self.remaining_debounce_locked(&st, Instant::now()) {
                    if rem.is_zero() {
                        Self::drain_pending_into_batches_locked(&mut st);
                    }
                }
                if let Some(batch) = st.ready_batches.pop_front() {
                    return Ok(batch);
                }
                if self.closed.load(Ordering::Acquire) {
                    return Err("fs_watch handle closed".into());
                }
                self.remaining_debounce_locked(&st, Instant::now())
            };

            match sleep_opt {
                Some(rem) if !rem.is_zero() => {
                    tokio::time::sleep(rem).await;
                }
                Some(_) => {
                    tokio::task::yield_now().await;
                }
                None => {
                    notified.await;
                }
            }
        }
    }

    pub(crate) fn inject_overflow_signal(self: &Arc<Self>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let mut c1m_wake = None;
        let mut c1m_delay = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.overflowed = true;
            if st.first_event_at.is_none() {
                st.first_event_at = Some(now);
            }
            st.last_event_at = Some(now);
            if self.debounce.is_zero() {
                Self::drain_pending_into_batches_locked(&mut st);
                c1m_wake = st.c1m_waiter.take();
            } else if st.c1m_waiter.is_some() && !st.c1m_timer_armed {
                st.c1m_timer_armed = true;
                c1m_delay = Some(self.debounce.min(self.max_batch_wait));
            }
        }
        self.async_notify.notify_waiters();
        if let Some((ph, pid)) = c1m_wake {
            let _ = ph.notify_io_ready(pid);
        } else if let Some(delay) = c1m_delay {
            schedule_c1m_debounce_wakeup(Arc::clone(self), delay);
        }
    }
}

enum ActiveWatcher {
    Native(RecommendedWatcher),
    Poll(PollWatcher),
    Closed,
}

impl ActiveWatcher {
    fn watch_one(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        match self {
            Self::Native(w) => w.watch(path, mode),
            Self::Poll(w) => w.watch(path, mode),
            Self::Closed => Err(NotifyError::generic("fs_watch handle closed")),
        }
    }

    fn unwatch_one(&mut self, path: &Path) -> notify::Result<()> {
        match self {
            Self::Native(w) => w.unwatch(path),
            Self::Poll(w) => w.unwatch(path),
            Self::Closed => Err(NotifyError::generic("fs_watch handle closed")),
        }
    }

    #[inline]
    fn is_poll(&self) -> bool {
        matches!(self, Self::Poll(_))
    }
}

struct WatcherInner {
    active: ActiveWatcher,
    /// User-requested logical roots (`path -> LogicalRoot`).
    logical_roots: IndexMap<PathBuf, LogicalRoot>,
    /// Actual OS / `PollWatcher` descriptors currently registered (`path -> RecursiveMode`).
    kernel_watches: IndexMap<PathBuf, RecursiveMode>,
    backend_label: String,
}

pub(crate) struct FsWatchInstance {
    mode: WatchModeReq,
    poll_interval: Duration,
    io_root: PathBuf,
    inner: Mutex<WatcherInner>,
    pub(crate) inbox: Arc<WatchInbox>,
}

fn make_poll_watcher(inbox: &Arc<WatchInbox>, poll_interval: Duration) -> Result<PollWatcher, String> {
    let inbox_cb = Arc::clone(inbox);
    let cfg = NotifyConfig::default()
        .with_poll_interval(poll_interval)
        .with_compare_contents(true)
        .with_follow_symlinks(false);
    PollWatcher::new(
        move |res| {
            inbox_cb.handle_notify_result(res);
        },
        cfg,
    )
    .map_err(|e| {
        format!(
            "fs_watch PollWatcher failed to start on {}/{}: {e}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

fn make_native_watcher(inbox: &Arc<WatchInbox>) -> Result<(RecommendedWatcher, &'static str), NotifyError> {
    let Some(label) = native_kind_label(<RecommendedWatcher as Watcher>::kind()) else {
        return Err(NotifyError::generic(
            "native kernel filesystem watcher is not supported on this target OS",
        ));
    };
    let inbox_cb = Arc::clone(inbox);
    let cfg = NotifyConfig::default().with_follow_symlinks(false);
    let watcher = RecommendedWatcher::new(
        move |res| {
            inbox_cb.handle_notify_result(res);
        },
        cfg,
    )?;
    Ok((watcher, label))
}

fn simulated_native_error(env_map: Option<&HashMap<String, String>>) -> Option<NotifyError> {
    let val = env_map
        .and_then(|m| m.get("CEL_FS_WATCH_SIMULATE_NATIVE_ERR"))
        .map(String::as_str)?;
    match val.trim() {
        "unsupported_os" => Some(NotifyError::io(io::Error::new(
            io::ErrorKind::Unsupported,
            "simulated unsupported host OS kernel",
        ))),
        "quota_exceeded" => Some(NotifyError::new(NotifyErrorKind::MaxFilesWatch)),
        "seccomp_blocked" => Some(NotifyError::io(io::Error::from_raw_os_error(38))),
        _ => None,
    }
}

fn resolve_env_poll_ms(env_map: Option<&HashMap<String, String>>) -> Option<u64> {
    let raw = env_map
        .and_then(|m| m.get("CEL_FS_WATCH_POLL_MS").cloned())
        .or_else(|| std::env::var("CEL_FS_WATCH_POLL_MS").ok())?;
    let parsed = raw.trim().parse::<u64>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Collects ONLY allowed directories under `root` by pruning excluded subtrees (`filter_entry`)
/// so `WalkDir` never even calls `readdir()` inside `.git`, `.svn`, `.idea`, `node_modules`, etc.
fn collect_pruned_watch_dirs(
    io_root: &Path,
    watch_root: &Path,
    filter: &WatchFilter,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let iter = WalkDir::new(watch_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                filter.allows_dir_abs(io_root, watch_root, entry.path())
            } else {
                false
            }
        });
    for entry in iter.flatten() {
        if entry.file_type().is_dir() {
            dirs.push(entry.into_path());
        }
    }
    dirs
}

/// Computes the exact desired `(PathBuf, RecursiveMode)` descriptor map for all active `logical_roots`.
fn compute_desired_kernel_watches(
    io_root: &Path,
    logical_roots: &IndexMap<PathBuf, LogicalRoot>,
    filter: &WatchFilter,
    per_dir_pruning: bool,
) -> IndexMap<PathBuf, RecursiveMode> {
    let mut desired: IndexMap<PathBuf, RecursiveMode> = IndexMap::new();
    for root in logical_roots.values() {
        if !root.path.exists() {
            continue;
        }
        if !root.is_dir || !root.recursive {
            desired
                .entry(root.path.clone())
                .or_insert(RecursiveMode::NonRecursive);
        } else if per_dir_pruning {
            for d in collect_pruned_watch_dirs(io_root, &root.path, filter) {
                desired.insert(d, RecursiveMode::NonRecursive);
            }
        } else {
            // Single-handle tree backends (`FSEvents` on macOS, `ReadDirectoryChangesW` on Windows).
            desired.insert(root.path.clone(), RecursiveMode::Recursive);
        }
    }
    desired
}

impl FsWatchInstance {
    pub(crate) fn open(
        raw_io_root: &Path,
        env_map: Option<&HashMap<String, String>>,
        mode_str: &str,
        debounce_ms: u64,
        poll_interval_ms: u64,
    ) -> Result<Arc<Self>, String> {
        let mode = WatchModeReq::parse(mode_str)?;
        if !is_poll_platform_supported() {
            return Err(format!(
                "fs_watch unsupported on target platform {}/{}: neither native kernel file events nor background PollWatcher threads are available on this target",
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
        }

        let io_root = canonicalize_clean(raw_io_root).map_err(|e| {
            format!(
                "fs_watch invalid sandbox I/O root `{}`: {e}",
                raw_io_root.display()
            )
        })?;

        let default_poll_ms = if poll_interval_ms == 0 {
            500
        } else {
            poll_interval_ms
        };
        let env_poll_ms = resolve_env_poll_ms(env_map);
        let effective_poll_ms = env_poll_ms.unwrap_or(default_poll_ms).clamp(20, 60_000);
        let poll_interval = Duration::from_millis(effective_poll_ms);
        let default_filter = Arc::new(WatchFilter::default_preset());
        let inbox = WatchInbox::new(io_root.clone(), debounce_ms, default_filter, true);

        let sim_err = simulated_native_error(env_map);

        let (active, backend_label) = match mode {
            WatchModeReq::Poll => {
                let pw = make_poll_watcher(&inbox, poll_interval)?;
                (ActiveWatcher::Poll(pw), "poll".to_owned())
            }
            WatchModeReq::Native => {
                if let Some(err) = sim_err {
                    return Err(format_native_startup_error("open", &err));
                }
                if !is_native_platform_supported() {
                    return Err(format!(
                        "fs_watch native kernel backend is not supported on platform {}/{} (no inotify/FSEvents/ReadDirectoryChangesW/kqueue); \
                         switch to mode 'auto' or 'poll' (or set CEL_FS_WATCH_POLL_MS=500)",
                        std::env::consts::OS,
                        std::env::consts::ARCH
                    ));
                }
                let (nw, label) = make_native_watcher(&inbox)
                    .map_err(|e| format_native_startup_error("open", &e))?;
                (ActiveWatcher::Native(nw), label.to_owned())
            }
            WatchModeReq::Auto => {
                if env_poll_ms.is_some() {
                    let pw = make_poll_watcher(&inbox, poll_interval)?;
                    (
                        ActiveWatcher::Poll(pw),
                        "poll(env:CEL_FS_WATCH_POLL_MS)".to_owned(),
                    )
                } else if let Some(err) = sim_err {
                    let tag = classify_fallback_tag(&err);
                    let pw = make_poll_watcher(&inbox, poll_interval)?;
                    (ActiveWatcher::Poll(pw), format!("poll(fallback:{tag})"))
                } else if !is_native_platform_supported() {
                    let pw = make_poll_watcher(&inbox, poll_interval)?;
                    (
                        ActiveWatcher::Poll(pw),
                        format!(
                            "poll(fallback:unsupported_native_os:{})",
                            std::env::consts::OS
                        ),
                    )
                } else {
                    match make_native_watcher(&inbox) {
                        Ok((nw, label)) => (ActiveWatcher::Native(nw), label.to_owned()),
                        Err(err) => {
                            let tag = classify_fallback_tag(&err);
                            let pw = make_poll_watcher(&inbox, poll_interval)?;
                            (ActiveWatcher::Poll(pw), format!("poll(fallback:{tag})"))
                        }
                    }
                }
            }
        };

        let per_dir = backend_uses_per_dir_pruning(active.is_poll());
        inbox.pruned_tree_active.store(per_dir, Ordering::Release);

        LIVE_WATCHER_INSTANCES.fetch_add(1, Ordering::AcqRel);
        let inst = Arc::new(Self {
            mode,
            poll_interval,
            io_root,
            inner: Mutex::new(WatcherInner {
                active,
                logical_roots: IndexMap::new(),
                kernel_watches: IndexMap::new(),
                backend_label,
            }),
            inbox,
        });
        let _ = inst.inbox.owner_instance.set(Arc::downgrade(&inst));
        Ok(inst)
    }

    fn resolve_sandboxed_target(&self, raw_path: &str) -> Result<PathBuf, String> {
        if raw_path.is_empty() || raw_path.contains('\0') {
            return Err("fs_watch path cannot be empty or contain NUL bytes".into());
        }
        let req_path = Path::new(raw_path);
        let candidate = if req_path.is_absolute() {
            req_path.to_path_buf()
        } else {
            self.io_root.join(req_path)
        };
        if !candidate.exists() {
            return Err(format!("fs_watch target path `{raw_path}` does not exist"));
        }
        let canon = canonicalize_clean(&candidate)
            .map_err(|e| format!("fs_watch failed to resolve path `{raw_path}`: {e}"))?;
        if !canon.starts_with(&self.io_root) {
            return Err(format!(
                "fs_watch path `{raw_path}` escapes sandbox I/O root"
            ));
        }
        Ok(canon)
    }

    fn publish_inbox_snapshots(&self, guard: &WatcherInner) {
        let roots_vec: Vec<LogicalRoot> = guard.logical_roots.values().cloned().collect();
        let known_set: HashSet<PathBuf> = guard.kernel_watches.keys().cloned().collect();
        let per_dir = backend_uses_per_dir_pruning(guard.active.is_poll());
        self.inbox
            .pruned_tree_active
            .store(per_dir, Ordering::Release);
        *self
            .inbox
            .logical_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(roots_vec);
        *self
            .inbox
            .known_watched_dirs
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(known_set);
    }

    /// Reconciles `guard.kernel_watches` to match `desired`, transparently degrading to `PollWatcher`
    /// in `'auto'` mode if adding watches hits OS `max_user_watches` / `EMFILE` / `ENOSPC`.
    fn reconcile_kernel_watches_locked(
        &self,
        guard: &mut WatcherInner,
        filter: &WatchFilter,
        stage_label: &str,
    ) -> Result<(), String> {
        if matches!(guard.active, ActiveWatcher::Closed) {
            return Err("fs_watch handle closed".into());
        }

        let per_dir = backend_uses_per_dir_pruning(guard.active.is_poll());
        let desired =
            compute_desired_kernel_watches(&self.io_root, &guard.logical_roots, filter, per_dir);

        // 1. Unwatch stale descriptors no longer in `desired` (or whose mode changed).
        let stale: Vec<PathBuf> = guard
            .kernel_watches
            .iter()
            .filter_map(|(p, prev_m)| match desired.get(p) {
                Some(next_m) if next_m == prev_m => None,
                _ => Some(p.clone()),
            })
            .collect();
        for p in stale {
            let _ = guard.active.unwatch_one(&p);
            guard.kernel_watches.shift_remove(&p);
        }

        // 2. Attach missing descriptors.
        for (dir, mode) in &desired {
            if guard.kernel_watches.get(dir) == Some(mode) {
                continue;
            }
            if let Err(err) = guard.active.watch_one(dir, *mode) {
                // If dir disappeared concurrently between WalkDir and watch_one, skip gracefully.
                if !dir.exists() && !guard.logical_roots.contains_key(dir) {
                    continue;
                }
                if self.mode == WatchModeReq::Auto
                    && matches!(guard.active, ActiveWatcher::Native(_))
                    && is_quota_or_unsupported_err(&err)
                {
                    let tag = classify_fallback_tag(&err);
                    let mut pw = make_poll_watcher(&self.inbox, self.poll_interval)?;
                    let poll_desired = compute_desired_kernel_watches(
                        &self.io_root,
                        &guard.logical_roots,
                        filter,
                        true,
                    );
                    let mut new_map = IndexMap::with_capacity(poll_desired.len());
                    for (pd, pm) in poll_desired {
                        if !pd.exists() && !guard.logical_roots.contains_key(&pd) {
                            continue;
                        }
                        pw.watch(&pd, pm).map_err(|e| {
                            format!("fs_watch fallback PollWatcher failed during {stage_label}: {e}")
                        })?;
                        new_map.insert(pd, pm);
                    }
                    guard.active = ActiveWatcher::Poll(pw);
                    guard.kernel_watches = new_map;
                    guard.backend_label = format!("poll(fallback:{tag})");
                    self.publish_inbox_snapshots(guard);
                    return Ok(());
                }

                if matches!(guard.active, ActiveWatcher::Native(_)) {
                    return Err(format_native_startup_error(stage_label, &err));
                } else {
                    return Err(format!("fs_watch failed during {stage_label}: {err}"));
                }
            }
            guard.kernel_watches.insert(dir.clone(), *mode);
        }

        self.publish_inbox_snapshots(guard);
        Ok(())
    }

    pub(crate) fn set_filter(&self, flags: u64, rules: &[String]) -> Result<bool, String> {
        let compiled = Arc::new(WatchFilter::from_flags_and_rules(
            &self.io_root,
            flags,
            rules,
        )?);
        *self.inbox.filter.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&compiled);

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.active, ActiveWatcher::Closed) {
            return Err("fs_watch handle closed".into());
        }
        if !guard.logical_roots.is_empty() {
            self.reconcile_kernel_watches_locked(&mut guard, &compiled, "set_filter")?;
        }
        Ok(true)
    }

    pub(crate) fn watch(&self, raw_path: &str, recursive: bool) -> Result<bool, String> {
        let target = self.resolve_sandboxed_target(raw_path)?;
        let is_dir = target.is_dir();
        let filter = self
            .inbox
            .filter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.active, ActiveWatcher::Closed) {
            return Err("fs_watch handle closed".into());
        }
        let prev = guard.logical_roots.insert(
            target.clone(),
            LogicalRoot {
                path: target.clone(),
                recursive: recursive && is_dir,
                is_dir,
            },
        );
        if let Err(e) = self.reconcile_kernel_watches_locked(
            &mut guard,
            &filter,
            &format!("watch(`{raw_path}`)"),
        ) {
            if let Some(old) = prev {
                guard.logical_roots.insert(target, old);
            } else {
                guard.logical_roots.shift_remove(&target);
            }
            let _ = self.reconcile_kernel_watches_locked(&mut guard, &filter, "watch_rollback");
            return Err(e);
        }
        Ok(true)
    }

    pub(crate) fn unwatch(&self, raw_path: &str) -> Result<bool, String> {
        let target = match self.resolve_sandboxed_target(raw_path) {
            Ok(t) => t,
            Err(_) => {
                let req = Path::new(raw_path);
                if req.is_absolute() {
                    strip_verbatim_prefix(req)
                } else {
                    self.io_root.join(req)
                }
            }
        };
        let filter = self
            .inbox
            .filter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.active, ActiveWatcher::Closed) {
            return Err("fs_watch handle closed".into());
        }
        let existed = guard.logical_roots.shift_remove(&target).is_some();
        if existed {
            self.reconcile_kernel_watches_locked(
                &mut guard,
                &filter,
                &format!("unwatch(`{raw_path}`)"),
            )?;
        }
        Ok(existed)
    }

    /// Off-callback dynamic handler invoked on `cel-fswatch-aux` when directories are created,
    /// moved in, or deleted under a pruned-tree recursive watch root.
    fn handle_dynamic_dir_changes(&self, added: &[PathBuf], removed: &[PathBuf]) {
        if self.inbox.closed.load(Ordering::Acquire) {
            return;
        }
        let filter = self
            .inbox
            .filter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut newly_watched_dirs: IndexSet<PathBuf> = IndexSet::new();
        let mut matched_roots_snapshot: Vec<LogicalRoot> = Vec::new();

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(guard.active, ActiveWatcher::Closed) {
                return;
            }
            if !backend_uses_per_dir_pruning(guard.active.is_poll()) {
                return;
            }

            let mut changed = false;
            for rem in removed {
                let to_drop: Vec<PathBuf> = guard
                    .kernel_watches
                    .keys()
                    .filter(|k| k.starts_with(rem) && !guard.logical_roots.contains_key(*k))
                    .cloned()
                    .collect();
                for k in to_drop {
                    let _ = guard.active.unwatch_one(&k);
                    guard.kernel_watches.shift_remove(&k);
                    changed = true;
                }
            }

            let roots_vec: Vec<LogicalRoot> = guard.logical_roots.values().cloned().collect();
            for add_dir in added {
                if !add_dir.is_dir() {
                    continue;
                }
                let Some(root) = find_best_logical_root(&roots_vec, add_dir) else {
                    continue;
                };
                if !root.is_dir || !root.recursive {
                    continue;
                }
                if !filter.allows_dir_abs(&self.io_root, &root.path, add_dir) {
                    continue;
                }
                for sub in collect_pruned_watch_dirs(&self.io_root, add_dir, &filter) {
                    if guard.kernel_watches.contains_key(&sub) {
                        continue;
                    }
                    if guard
                        .active
                        .watch_one(&sub, RecursiveMode::NonRecursive)
                        .is_ok()
                    {
                        guard
                            .kernel_watches
                            .insert(sub.clone(), RecursiveMode::NonRecursive);
                        newly_watched_dirs.insert(sub);
                        changed = true;
                    }
                }
            }

            if changed {
                self.publish_inbox_snapshots(&guard);
                matched_roots_snapshot = roots_vec;
            }
        }

        // Catch up any allowed files created inside `newly_watched_dirs` during the microsecond
        // window between `mkdir -p` and `watch_one(&sub, NonRecursive)`.
        if !newly_watched_dirs.is_empty() {
            let mut catchup_events: Vec<(String, CoalescedKind)> = Vec::new();
            for dir in &newly_watched_dirs {
                let Ok(rd) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if ft.is_dir() || ft.is_symlink() {
                        continue;
                    }
                    let path = entry.path();
                    let Some((abs, rel_io)) = resolve_event_abs_under_root(&self.io_root, &path)
                    else {
                        continue;
                    };
                    let Some(root) = find_best_logical_root(&matched_roots_snapshot, &abs) else {
                        continue;
                    };
                    let Ok(stripped_watch) = abs.strip_prefix(&root.path) else {
                        continue;
                    };
                    let Some(rel_watch) = components_to_forward_slash(stripped_watch) else {
                        continue;
                    };
                    if filter.allows_file_rel(&rel_io, &rel_watch, false) {
                        catchup_events.push((rel_io, CoalescedKind::Create));
                    }
                }
            }
            if !catchup_events.is_empty() {
                self.inbox.push_ready_rel_events(&catchup_events);
            }
        }
    }

    pub(crate) fn backend(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .backend_label
            .clone()
    }

    pub(crate) fn watched_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kernel_watches
            .len() as u64
    }

    pub(crate) fn close_now(&self) -> bool {
        let was_open = !self.inbox.closed.swap(true, Ordering::AcqRel);
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.logical_roots.clear();
            guard.kernel_watches.clear();
            guard.active = ActiveWatcher::Closed;
            self.publish_inbox_snapshots(&guard);
        }
        self.inbox.async_notify.notify_waiters();
        self.inbox.disarm_and_wake_c1m();
        was_open
    }
}

impl Drop for FsWatchInstance {
    fn drop(&mut self) {
        self.close_now();
        LIVE_WATCHER_INSTANCES.fetch_sub(1, Ordering::AcqRel);
    }
}

// ============================================================================
// C1M Stackless Zero-Fallback Bridge (`ProcFsWatchBridge`)
// ============================================================================

struct ProcWatchEntry {
    owner_pid: AtomicU64,
    instance: Arc<FsWatchInstance>,
}

pub(crate) struct PendingFsWatchRecv {
    instance: Arc<FsWatchInstance>,
}

impl PendingFsWatchRecv {
    pub(crate) fn abort(&self) {
        let mut st = self
            .instance
            .inbox
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.c1m_waiter = None;
    }
}

pub(crate) struct ProcFsWatchBridge {
    proc_handle: ProcHandle,
    io_config: Option<crate::std_io::Config>,
    next_id: AtomicU64,
    entries: RwLock<HashMap<u64, Arc<ProcWatchEntry>>>,
}

impl ProcFsWatchBridge {
    pub(crate) fn new(proc_handle: ProcHandle, io_config: Option<crate::std_io::Config>) -> Self {
        Self {
            proc_handle,
            io_config,
            next_id: AtomicU64::new(1),
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn open(
        &self,
        owner: Pid,
        mode: &str,
        debounce_ms: u64,
        poll_interval_ms: u64,
    ) -> Result<u64, String> {
        let Some(cfg) = self.io_config.as_ref() else {
            return Err(
                "fs_watch unavailable: filesystem I/O is disabled (remove --no-io or pass --allow-io)"
                    .into(),
            );
        };
        let instance = FsWatchInstance::open(
            &cfg.root,
            Some(&cfg.environment),
            mode,
            debounce_ms,
            poll_interval_ms,
        )?;
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = FS_WATCH_HANDLE_BIT | (seq & (FS_WATCH_HANDLE_BIT - 1));
        let entry = Arc::new(ProcWatchEntry {
            owner_pid: AtomicU64::new(owner.raw()),
            instance,
        });
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle, Arc::clone(&entry));
        if !self
            .proc_handle
            .attach_owned_resource(owner, handle, on_proc_socket_owner_exit)
        {
            if let Some(removed) = self
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle)
            {
                removed.instance.close_now();
            }
            return Err("owning process already exiting".into());
        }
        Ok(handle)
    }

    fn get(&self, handle: u64) -> Result<Arc<ProcWatchEntry>, String> {
        if !is_proc_fs_watch_handle(handle) {
            return Err("unknown or closed fs_watch handle".into());
        }
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned()
            .ok_or_else(|| "unknown or closed fs_watch handle".into())
    }

    pub(crate) fn set_filter(
        &self,
        handle: u64,
        flags: u64,
        rules: &[String],
    ) -> Result<bool, String> {
        let entry = self.get(handle)?;
        entry.instance.set_filter(flags, rules)
    }

    pub(crate) fn watch(&self, handle: u64, path: &str, recursive: bool) -> Result<bool, String> {
        let entry = self.get(handle)?;
        entry.instance.watch(path, recursive)
    }

    pub(crate) fn unwatch(&self, handle: u64, path: &str) -> Result<bool, String> {
        let entry = self.get(handle)?;
        entry.instance.unwatch(path)
    }

    pub(crate) fn backend(&self, handle: u64) -> Result<String, String> {
        let entry = self.get(handle)?;
        Ok(entry.instance.backend())
    }

    pub(crate) fn watched_count(&self, handle: u64) -> Result<u64, String> {
        let entry = self.get(handle)?;
        Ok(entry.instance.watched_count())
    }

    pub(crate) fn inject_overflow(&self, handle: u64) -> Result<bool, String> {
        let entry = self.get(handle)?;
        entry.instance.inbox.inject_overflow_signal();
        Ok(true)
    }

    pub(crate) fn close(&self, _caller: Pid, handle: u64) -> Result<bool, String> {
        if !is_proc_fs_watch_handle(handle) {
            return Ok(false);
        }
        let removed = self
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
        if let Some(entry) = removed {
            let prev_owner = entry.owner_pid.load(Ordering::Acquire);
            let closed = entry.instance.close_now();
            if prev_owner != 0 {
                let _ = self
                    .proc_handle
                    .detach_owned_resource(Pid::from_raw(prev_owner), handle);
            }
            return Ok(closed);
        }
        Ok(false)
    }

    pub(crate) fn close_if_owned_by(&self, handle: u64, owner: Pid) -> bool {
        if !is_proc_fs_watch_handle(handle) {
            return false;
        }
        let should_remove = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .is_some_and(|e| e.owner_pid.load(Ordering::Acquire) == owner.raw());
        if should_remove {
            if let Some(removed) = self
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle)
            {
                removed.instance.close_now();
            }
            return true;
        }
        false
    }

    pub(crate) fn shutdown_all(&self) {
        let drained: Vec<Arc<ProcWatchEntry>> = self
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, v)| v)
            .collect();
        for entry in drained {
            entry.instance.close_now();
        }
    }

    pub(crate) fn recv_start(&self, owner: Pid, handle: u64, timeout_ms: u64) -> IoPollOutcome {
        let entry = match self.get(handle) {
            Ok(e) => e,
            Err(msg) => return IoPollOutcome::ReadyBinVec(Err(msg)),
        };
        let instance = Arc::clone(&entry.instance);
        let mut schedule_delay = None;
        {
            let mut st = instance
                .inbox
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rem) = instance.inbox.remaining_debounce_locked(&st, Instant::now()) {
                if rem.is_zero() {
                    WatchInbox::drain_pending_into_batches_locked(&mut st);
                }
            }
            if let Some(batch) = st.ready_batches.pop_front() {
                return IoPollOutcome::ReadyBinVec(Ok(batch));
            }
            if instance.inbox.closed.load(Ordering::Acquire) {
                return IoPollOutcome::ReadyBinVec(Err("fs_watch handle closed".into()));
            }
            if timeout_ms == 0 {
                return IoPollOutcome::ReadyBinVec(Err("timed out".into()));
            }
            st.c1m_waiter = Some((self.proc_handle.clone(), owner));
            if let Some(rem) = instance.inbox.remaining_debounce_locked(&st, Instant::now()) {
                if !st.c1m_timer_armed {
                    st.c1m_timer_armed = true;
                    schedule_delay = Some(rem);
                }
            }
        }
        if let Some(delay) = schedule_delay {
            schedule_c1m_debounce_wakeup(Arc::clone(&instance.inbox), delay);
        }
        IoPollOutcome::Armed(PendingIoOp::FsWatchRecv(PendingFsWatchRecv { instance }))
    }

    pub(crate) fn resume_pending(
        &self,
        owner: Pid,
        pending: PendingFsWatchRecv,
        timed_out: bool,
    ) -> IoPollOutcome {
        let instance = pending.instance;
        let mut schedule_delay = None;
        {
            let mut st = instance
                .inbox
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rem) = instance.inbox.remaining_debounce_locked(&st, Instant::now()) {
                if rem.is_zero() {
                    WatchInbox::drain_pending_into_batches_locked(&mut st);
                }
            }
            if let Some(batch) = st.ready_batches.pop_front() {
                st.c1m_waiter = None;
                return IoPollOutcome::ReadyBinVec(Ok(batch));
            }
            if instance.inbox.closed.load(Ordering::Acquire) {
                st.c1m_waiter = None;
                return IoPollOutcome::ReadyBinVec(Err("fs_watch handle closed".into()));
            }
            if timed_out {
                st.c1m_waiter = None;
                return IoPollOutcome::ReadyBinVec(Err("timed out".into()));
            }
            st.c1m_waiter = Some((self.proc_handle.clone(), owner));
            if let Some(rem) = instance.inbox.remaining_debounce_locked(&st, Instant::now()) {
                if !st.c1m_timer_armed {
                    st.c1m_timer_armed = true;
                    schedule_delay = Some(rem);
                }
            }
        }
        if let Some(delay) = schedule_delay {
            schedule_c1m_debounce_wakeup(Arc::clone(&instance.inbox), delay);
        }
        IoPollOutcome::Armed(PendingIoOp::FsWatchRecv(PendingFsWatchRecv { instance }))
    }
}
