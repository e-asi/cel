//! Runtime health snapshots and lock-free panic crash dumps (`cel_crash.dump`),
//! plus the `cel crash-dump <file>` CLI inspector.
//!
//! Two strictly separated dump kinds share one versioned JSON schema:
//! - `"healthy_snapshot"`: collected on a healthy thread via `observer::Handle`;
//!   includes live VM scheduler, Actor mailbox, ETS/shared table, and I/O stats.
//! - `"panic_crash"`: written inside the panic hook without acquiring any VM,
//!   Actor, or ETS locks (only OS process metrics, panic payload/location, and
//!   backtrace), preventing deadlocks or double-panics on a crashing thread.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use cel_nested_vm::scheduled_actor::observer::{ActorSort, Handle};
use serde_json::{json, Value as Json};

pub const FORMAT_VERSION: u64 = 1;
pub const KIND_HEALTHY_SNAPSHOT: &str = "healthy_snapshot";
pub const KIND_PANIC_CRASH: &str = "panic_crash";
pub const DEFAULT_CRASH_DUMP_PATH: &str = "cel_crash.dump";
pub const DEFAULT_SNAPSHOT_PATH: &str = "cel_snapshot.dump";

const MAX_DUMP_ACTORS: usize = 256;
const MAX_DUMP_TABLES: usize = 256;

const CLI_USAGE: &str = "usage:
  cel crash-dump <FILE> [--json] [--actors] [--tables] [--backtrace] [--top N]

Inspect a Cel runtime health snapshot or panic crash dump (.dump).

options:
  --json       Print the raw structured JSON dump
  --actors     Include all captured Actors (default shows top N by mailbox)
  --tables     Include all captured shared/ETS tables (default shows top N by bytes)
  --backtrace  Include the captured backtrace (shown automatically for panic_crash)
  --top N      Number of top Actors and tables to show in summary mode (default: 10)
  -h, --help   Show this help message";

static HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
static DEFAULT_HOOK_PATH: OnceLock<Option<String>> = OnceLock::new();
static IN_PANIC_DUMP: AtomicBool = AtomicBool::new(false);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn current_thread_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned()
}

fn host_json() -> Json {
    let host = crate::observer::host_sample();
    let cpus = std::thread::available_parallelism().ok().map(|n| n.get());
    json!({
        "rss_bytes": host.rss,
        "peak_rss_bytes": host.peak,
        "commit_bytes": host.commit,
        "cpu_us": host.cpu_us,
        "io_read_bytes": host.read,
        "io_write_bytes": host.write,
        "cpus": cpus
    })
}

fn atoms_json() -> Json {
    json!({
        "count": celc_mir::atom::atom_count(),
        "limit": celc_mir::atom::configured_limit(),
        "name_bytes": celc_mir::atom::atom_name_bytes()
    })
}

fn vm_snapshot_json(handle: &Handle) -> Option<Json> {
    let summary = handle.summary()?;
    let (domain, uptime_ms, max_actors) = handle.identity()?;
    let (injector, workers) = handle.scheduler()?;
    let life = handle.lifecycle_summary()?;
    let io = handle.io();
    let names = handle.type_names();

    let parked_workers = workers.iter().filter(|w| w.1).count();
    let ready_queue = workers
        .iter()
        .map(|w| w.0)
        .fold(injector, usize::saturating_add);

    let (actors_vec, actors_truncated) = handle
        .actors_query(
            None,
            MAX_DUMP_ACTORS,
            ActorSort::Mailbox,
            true,
            None,
            None,
            &names,
        )
        .unwrap_or_else(|| (Vec::new(), false));

    let actors: Vec<Json> = actors_vec
        .into_iter()
        .map(|a| {
            let stats = a.stats.as_ref().filter(|s| !s.jit_unaccounted);
            let type_name = a
                .name
                .as_deref()
                .map(str::to_owned)
                .or_else(|| names.get(&a.actor_type).cloned())
                .unwrap_or_else(|| format!("{:032x}", a.actor_type));
            json!({
                "id": a.id.to_string(),
                "registered_name": a.registered_name,
                "type": type_name,
                "status": a.status,
                "pending": a.pending,
                "mailbox_limit": a.mailbox.map(|m| m.0),
                "mailbox_bytes": a.mailbox.map(|m| m.1),
                "fuel_used": stats.map(|s| s.fuel_used),
                "peak_memory_bytes": stats.map(|s| s.peak_memory_bytes),
                "code_version": a.version
            })
        })
        .collect();

    let (tables_count, mut tables_vec) = handle
        .tables_with_count(None, MAX_DUMP_TABLES)
        .unwrap_or_else(|| (summary.tables, Vec::new()));
    tables_vec.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
    let tables_truncated = tables_count > tables_vec.len();
    let tables: Vec<Json> = tables_vec
        .into_iter()
        .map(|t| {
            json!({
                "id": t.id.to_string(),
                "name": t.name,
                "kind": t.kind,
                "owner": t.owner.to_string(),
                "rows": t.rows,
                "bytes": t.bytes,
                "access": t.access,
                "max_rows": (t.limits.0 != usize::MAX).then_some(t.limits.0),
                "max_bytes": (t.limits.1 != usize::MAX).then_some(t.limits.1)
            })
        })
        .collect();

    let io_json = io.flatten().map(|(s, file_workers)| {
        json!({
            "file_workers": file_workers,
            "inflight": s.inflight,
            "request_bytes": s.request_bytes,
            "submitted": s.submitted,
            "delivered": s.delivered,
            "discarded": s.discarded,
            "sockets": s.sockets
        })
    });

    Some(json!({
        "domain": domain.to_string(),
        "uptime_ms": uptime_ms,
        "max_actors": max_actors,
        "actors_count": summary.actors,
        "tables_count": tables_count,
        "workers": summary.workers,
        "parked_workers": parked_workers,
        "ready_queue": ready_queue,
        "waits": {
            "pending": summary.waits.pending,
            "ready": summary.waits.ready,
            "deadline_entries": summary.waits.deadline_entries,
            "reply_bytes": summary.waits.reply_bytes,
            "reply_budget": (summary.waits.reply_budget != usize::MAX).then_some(summary.waits.reply_budget)
        },
        "lifecycle": {
            "links": life.links,
            "monitors": life.monitors,
            "names": life.names,
            "groups": life.groups,
            "restarts": life.restarts,
            "exits": life.exits
        },
        "io": io_json,
        "actors": actors,
        "actors_truncated": actors_truncated || summary.actors > MAX_DUMP_ACTORS,
        "tables": tables,
        "tables_truncated": tables_truncated
    }))
}

/// Build a full runtime health snapshot on a healthy thread.
/// Safe to call from Shell `:dump`, Observer Web UI, or tests.
pub fn build_healthy_snapshot(handle: Option<&Handle>, reason: &str) -> Json {
    json!({
        "format_version": FORMAT_VERSION,
        "kind": KIND_HEALTHY_SNAPSHOT,
        "timestamp_unix_ms": now_unix_ms(),
        "cel_version": celc_project::RUNTIME_VERSION,
        "build_target": celc_project::BUILD_TARGET,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "pid": std::process::id(),
        "thread_name": current_thread_name(),
        "reason": reason,
        "panic_location": Json::Null,
        "backtrace": Json::Null,
        "host": host_json(),
        "atoms": atoms_json(),
        "vm": handle.and_then(vm_snapshot_json)
    })
}

/// Build a minimal, lock-free crash dump for an unhandled Rust panic.
/// Never touches VM, Actor, or ETS locks.
pub fn build_panic_dump(reason: &str, location: Option<&str>, backtrace: &str) -> Json {
    json!({
        "format_version": FORMAT_VERSION,
        "kind": KIND_PANIC_CRASH,
        "timestamp_unix_ms": now_unix_ms(),
        "cel_version": celc_project::RUNTIME_VERSION,
        "build_target": celc_project::BUILD_TARGET,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "pid": std::process::id(),
        "thread_name": current_thread_name(),
        "reason": reason,
        "panic_location": location,
        "backtrace": backtrace,
        "host": host_json(),
        "atoms": Json::Null,
        "vm": Json::Null
    })
}

fn write_json_atomic(path: &Path, value: &Json) -> Result<(), String> {
    let encoded = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("failed to serialize crash dump: {e}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create dump directory {}: {e}", parent.display()))?;
        }
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cel_dump"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    if std::fs::write(&tmp_path, &encoded).is_ok() {
        if std::fs::rename(&tmp_path, path).is_ok() {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
    std::fs::write(path, &encoded)
        .map_err(|e| format!("failed to write dump file {}: {e}", path.display()))
}

pub fn write_healthy_snapshot(
    path: &Path,
    handle: Option<&Handle>,
    reason: &str,
) -> Result<Json, String> {
    let snapshot = build_healthy_snapshot(handle, reason);
    write_json_atomic(path, &snapshot)?;
    Ok(snapshot)
}

pub fn write_panic_dump(
    path: &Path,
    reason: &str,
    location: Option<&str>,
    backtrace: &str,
) -> Result<(), String> {
    let dump = build_panic_dump(reason, location, backtrace);
    write_json_atomic(path, &dump)
}

fn resolve_panic_dump_path() -> Option<PathBuf> {
    if let Ok(env_val) = std::env::var("CEL_CRASH_DUMP").or_else(|_| std::env::var("UCELL_CRASH_DUMP")) {
        let trimmed = env_val.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed == "0"
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    DEFAULT_HOOK_PATH
        .get()
        .and_then(|opt| opt.as_ref())
        .map(PathBuf::from)
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Install a process-wide panic hook that writes a lock-free `panic_crash` dump
/// before delegating to the previous panic hook.
///
/// The dump path is controlled by `CEL_CRASH_DUMP` (or legacy `UCELL_CRASH_DUMP`; set to `off`/`0`/`none` to
/// disable) and falls back to `default_path` when the environment variable is unset.
#[cfg(unix)]
mod fatal_signal {
    use super::{FORMAT_VERSION, KIND_PANIC_CRASH};
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use std::sync::OnceLock;

    static INSTALLED: OnceLock<()> = OnceLock::new();
    static IN_SIGNAL: AtomicBool = AtomicBool::new(false);
    static DUMP_PATH_CSTR: AtomicPtr<libc::c_char> = AtomicPtr::new(std::ptr::null_mut());

    struct StackBuf<'a> {
        buf: &'a mut [u8],
        pos: usize,
    }

    impl<'a> StackBuf<'a> {
        fn new(buf: &'a mut [u8]) -> Self {
            Self { buf, pos: 0 }
        }
        fn push_bytes(&mut self, bytes: &[u8]) {
            let rem = self.buf.len().saturating_sub(self.pos);
            let n = bytes.len().min(rem);
            self.buf[self.pos..self.pos + n].copy_from_slice(&bytes[..n]);
            self.pos += n;
        }
        fn push_str(&mut self, s: &str) {
            self.push_bytes(s.as_bytes());
        }
        fn push_u64(&mut self, mut n: u64) {
            let mut tmp = [0u8; 20];
            let mut i = tmp.len();
            if n == 0 {
                self.push_bytes(b"0");
                return;
            }
            while n > 0 {
                i -= 1;
                tmp[i] = b'0' + (n % 10) as u8;
                n /= 10;
            }
            self.push_bytes(&tmp[i..]);
        }
        fn push_i32(&mut self, n: i32) {
            if n < 0 {
                self.push_bytes(b"-");
                self.push_u64(n.unsigned_abs() as u64);
            } else {
                self.push_u64(n as u64);
            }
        }
        fn push_hex(&mut self, mut n: usize) {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            self.push_bytes(b"0x");
            let mut tmp = [0u8; 16];
            let mut i = tmp.len();
            if n == 0 {
                self.push_bytes(b"0");
                return;
            }
            while n > 0 {
                i -= 1;
                tmp[i] = HEX[n & 0xf];
                n >>= 4;
            }
            self.push_bytes(&tmp[i..]);
        }
        fn len(&self) -> usize {
            self.pos
        }
    }

    fn signal_name(sig: i32) -> &'static str {
        match sig {
            libc::SIGSEGV => "SIGSEGV",
            libc::SIGBUS => "SIGBUS",
            libc::SIGILL => "SIGILL",
            libc::SIGFPE => "SIGFPE",
            libc::SIGABRT => "SIGABRT",
            _ => "SIGNAL",
        }
    }

    /// Format a valid `panic_crash` JSON dump into a fixed stack buffer using zero
    /// heap allocation and zero locks (strictly async-signal-safe).
    pub(super) fn format_dump(
        buf: &mut [u8; 2048],
        sig: i32,
        si_code: i32,
        addr: usize,
        pid: u32,
        ts_ms: u64,
    ) -> usize {
        let mut w = StackBuf::new(buf);
        let name = signal_name(sig);
        w.push_str("{\n  \"format_version\": ");
        w.push_u64(FORMAT_VERSION);
        w.push_str(",\n  \"kind\": \"");
        w.push_str(KIND_PANIC_CRASH);
        w.push_str("\",\n  \"timestamp_unix_ms\": ");
        w.push_u64(ts_ms);
        w.push_str(",\n  \"cel_version\": \"");
        w.push_str(celc_project::RUNTIME_VERSION);
        w.push_str("\",\n  \"build_target\": \"");
        w.push_str(celc_project::BUILD_TARGET);
        w.push_str("\",\n  \"os\": \"");
        w.push_str(std::env::consts::OS);
        w.push_str("\",\n  \"arch\": \"");
        w.push_str(std::env::consts::ARCH);
        w.push_str("\",\n  \"pid\": ");
        w.push_u64(pid as u64);
        w.push_str(",\n  \"thread_name\": \"<signal-handler>\",\n  \"reason\": \"fatal signal ");
        w.push_str(name);
        w.push_str(" (sig=");
        w.push_i32(sig);
        w.push_str(", code=");
        w.push_i32(si_code);
        w.push_str(", addr=");
        w.push_hex(addr);
        w.push_str(")\",\n  \"panic_location\": null,\n  \"backtrace\": \"async-signal-safe handler (no heap backtrace)\",\n  \"host\": null,\n  \"atoms\": null,\n  \"vm\": null\n}\n");
        w.len()
    }

    extern "C" fn handler(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        _ucontext: *mut libc::c_void,
    ) {
        if !IN_SIGNAL.swap(true, Ordering::AcqRel) {
            let path_ptr = DUMP_PATH_CSTR.load(Ordering::Acquire);
            if !path_ptr.is_null() {
                let (si_code, addr) = if !info.is_null() {
                    unsafe { ((*info).si_code, (*info).si_addr() as usize) }
                } else {
                    (0, 0)
                };
                let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
                let ts_ms = unsafe {
                    if libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) == 0 && ts.tv_sec >= 0 {
                        (ts.tv_sec as u64)
                            .saturating_mul(1000)
                            .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000_000)
                    } else {
                        0
                    }
                };
                let pid = unsafe { libc::getpid().max(0) as u32 };
                let mut buf = [0u8; 2048];
                let len = format_dump(&mut buf, sig, si_code, addr, pid, ts_ms);
                let fd = unsafe {
                    libc::open(
                        path_ptr,
                        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                        0o644,
                    )
                };
                if fd >= 0 {
                    let mut written = 0usize;
                    while written < len {
                        let rc = unsafe {
                            libc::write(
                                fd,
                                buf.as_ptr().add(written).cast::<libc::c_void>(),
                                len - written,
                            )
                        };
                        if rc <= 0 {
                            break;
                        }
                        written += rc as usize;
                    }
                    unsafe {
                        libc::close(fd);
                    }
                }
                let mut notice = [0u8; 160];
                let mut nw = StackBuf::new(&mut notice);
                nw.push_str("cel: fatal signal ");
                nw.push_str(signal_name(sig));
                nw.push_str(" (crash dump written)\n");
                let nlen = nw.len();
                unsafe {
                    let _ = libc::write(
                        libc::STDERR_FILENO,
                        notice.as_ptr().cast::<libc::c_void>(),
                        nlen,
                    );
                }
            }
        }
        unsafe {
            libc::raise(sig);
        }
    }

    pub(super) fn install(path: &std::path::Path) {
        let Ok(cstr) = CString::new(path.to_string_lossy().as_bytes()) else {
            return;
        };
        let leaked = cstr.into_raw();
        let prev = DUMP_PATH_CSTR.swap(leaked, Ordering::Release);
        if !prev.is_null() {
            // Retain leaked allocation so an in-flight signal handler can never observe UAF.
            let _ = prev;
        }
        INSTALLED.get_or_init(|| unsafe {
            let stack_size = (libc::SIGSTKSZ).max(64 * 1024);
            let stack_mem = libc::malloc(stack_size);
            if !stack_mem.is_null() {
                let ss = libc::stack_t {
                    ss_sp: stack_mem,
                    ss_flags: 0,
                    ss_size: stack_size,
                };
                let _ = libc::sigaltstack(&ss, std::ptr::null_mut());
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESETHAND;
            libc::sigemptyset(&mut action.sa_mask);
            for sig in [
                libc::SIGSEGV,
                libc::SIGBUS,
                libc::SIGILL,
                libc::SIGFPE,
                libc::SIGABRT,
            ] {
                let _ = libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        });
    }
}

pub fn install_panic_dump_hook(default_path: Option<&str>) {
    let _ = DEFAULT_HOOK_PATH.set(default_path.map(str::to_owned));
    #[cfg(unix)]
    if let Some(path) = resolve_panic_dump_path() {
        fatal_signal::install(&path);
    }
    HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !IN_PANIC_DUMP.swap(true, Ordering::AcqRel) {
                if let Some(path) = resolve_panic_dump_path() {
                    let reason = panic_payload_message(info.payload());
                    let location = info
                        .location()
                        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
                    let bt = std::backtrace::Backtrace::force_capture().to_string();
                    if write_panic_dump(&path, &reason, location.as_deref(), &bt).is_ok() {
                        eprintln!("cel: crash dump written to {}", path.display());
                    }
                }
                IN_PANIC_DUMP.store(false, Ordering::Release);
            }
            prev(info);
        }));
    });
}

/// Parse and validate a serialized dump JSON string.
pub fn parse_dump(text: &str) -> Result<Json, String> {
    let value: Json =
        serde_json::from_str(text).map_err(|e| format!("invalid crash dump JSON: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("crash dump root must be a JSON object".into());
    };
    let Some(version) = obj.get("format_version").and_then(Json::as_u64) else {
        return Err("crash dump missing integer `format_version`".into());
    };
    if version != FORMAT_VERSION {
        return Err(format!(
            "unsupported crash dump format_version {version} (expected {FORMAT_VERSION})"
        ));
    }
    let Some(kind) = obj.get("kind").and_then(Json::as_str) else {
        return Err("crash dump missing string `kind`".into());
    };
    if kind != KIND_HEALTHY_SNAPSHOT && kind != KIND_PANIC_CRASH {
        return Err(format!("unknown crash dump kind `{kind}`"));
    }
    Ok(value)
}

#[derive(Clone, Debug)]
pub struct ViewOptions {
    pub json: bool,
    pub show_all_actors: bool,
    pub show_all_tables: bool,
    pub show_backtrace: bool,
    pub top: usize,
}

impl Default for ViewOptions {
    fn default() -> Self {
        Self {
            json: false,
            show_all_actors: false,
            show_all_tables: false,
            show_backtrace: false,
            top: 10,
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn opt_bytes(v: &Json) -> String {
    v.as_u64().map(format_bytes).unwrap_or_else(|| "-".into())
}

fn opt_str(v: &Json) -> &str {
    v.as_str().unwrap_or("-")
}

/// Render a human-readable diagnostic report from a parsed dump JSON value.
pub fn format_dump_report(dump: &Json, opts: &ViewOptions) -> String {
    let mut out = String::new();
    let kind = opt_str(&dump["kind"]);
    let kind_label = match kind {
        KIND_HEALTHY_SNAPSHOT => "Healthy Runtime Snapshot",
        KIND_PANIC_CRASH => "Unhandled Panic Crash Dump",
        other => other,
    };

    let _ = writeln!(out, "=== Cel Dump Report ({kind_label}) ===");
    let _ = writeln!(
        out,
        "Format: v{} | Timestamp: {} ms | PID: {} | Thread: {}",
        dump["format_version"].as_u64().unwrap_or(0),
        dump["timestamp_unix_ms"].as_u64().unwrap_or(0),
        dump["pid"].as_u64().unwrap_or(0),
        opt_str(&dump["thread_name"])
    );
    let _ = writeln!(
        out,
        "Runtime: cel {} ({} / {}, target {})",
        opt_str(&dump["cel_version"]),
        opt_str(&dump["os"]),
        opt_str(&dump["arch"]),
        opt_str(&dump["build_target"])
    );
    let _ = writeln!(out, "Reason: {}", opt_str(&dump["reason"]));
    if let Some(loc) = dump["panic_location"].as_str() {
        let _ = writeln!(out, "Panic Location: {loc}");
    }

    let host = &dump["host"];
    if host.is_object() {
        let _ = writeln!(out, "\n[Host & Memory]");
        let _ = writeln!(
            out,
            "  RSS: {} | Peak RSS: {} | Commit: {} | CPUs: {}",
            opt_bytes(&host["rss_bytes"]),
            opt_bytes(&host["peak_rss_bytes"]),
            opt_bytes(&host["commit_bytes"]),
            host["cpus"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".into())
        );
        if host["io_read_bytes"].is_u64() || host["io_write_bytes"].is_u64() {
            let _ = writeln!(
                out,
                "  Process I/O: read {} | write {}",
                opt_bytes(&host["io_read_bytes"]),
                opt_bytes(&host["io_write_bytes"])
            );
        }
    }

    let atoms = &dump["atoms"];
    if atoms.is_object() {
        let _ = writeln!(
            out,
            "  Atoms: {} / {} ({})",
            atoms["count"].as_u64().unwrap_or(0),
            atoms["limit"].as_u64().unwrap_or(0),
            opt_bytes(&atoms["name_bytes"])
        );
    }

    let vm = &dump["vm"];
    if vm.is_object() {
        let _ = writeln!(out, "\n[VM & Scheduler]");
        let _ = writeln!(
            out,
            "  Domain: {} | Uptime: {} ms | Workers: {} (parked: {}) | Ready Queue: {}",
            opt_str(&vm["domain"]),
            vm["uptime_ms"].as_u64().unwrap_or(0),
            vm["workers"].as_u64().unwrap_or(0),
            vm["parked_workers"].as_u64().unwrap_or(0),
            vm["ready_queue"].as_u64().unwrap_or(0)
        );
        let _ = writeln!(
            out,
            "  Actors: {} / {} | Tables: {} | Waits: {} pending / {} ready (reply bytes: {})",
            vm["actors_count"].as_u64().unwrap_or(0),
            vm["max_actors"].as_u64().unwrap_or(0),
            vm["tables_count"].as_u64().unwrap_or(0),
            vm["waits"]["pending"].as_u64().unwrap_or(0),
            vm["waits"]["ready"].as_u64().unwrap_or(0),
            opt_bytes(&vm["waits"]["reply_bytes"])
        );
        let life = &vm["lifecycle"];
        if life.is_object() {
            let _ = writeln!(
                out,
                "  Lifecycle: {} names | {} groups | {} links | {} monitors | {} restarts | {} exits",
                life["names"].as_u64().unwrap_or(0),
                life["groups"].as_u64().unwrap_or(0),
                life["links"].as_u64().unwrap_or(0),
                life["monitors"].as_u64().unwrap_or(0),
                life["restarts"].as_u64().unwrap_or(0),
                life["exits"].as_u64().unwrap_or(0)
            );
        }
        let io = &vm["io"];
        if io.is_object() {
            let _ = writeln!(
                out,
                "  Std I/O: {} inflight | {} sockets | request bytes: {}",
                io["inflight"].as_u64().unwrap_or(0),
                io["sockets"].as_u64().unwrap_or(0),
                opt_bytes(&io["request_bytes"])
            );
        }

        if let Some(actors) = vm["actors"].as_array() {
            let limit = if opts.show_all_actors {
                actors.len()
            } else {
                opts.top.min(actors.len())
            };
            let _ = writeln!(
                out,
                "\n[Actors (showing {limit} of {}{})]",
                actors.len(),
                if vm["actors_truncated"] == true {
                    ", truncated"
                } else {
                    ""
                }
            );
            if actors.is_empty() {
                let _ = writeln!(out, "  (none)");
            } else {
                let _ = writeln!(
                    out,
                    "  {:<8} {:<24} {:<10} {:>8} {:>12} {:>12}",
                    "ID", "NAME/TYPE", "STATUS", "PENDING", "MAILBOX", "PEAK_MEM"
                );
                for a in actors.iter().take(limit) {
                    let label = a["registered_name"]
                        .as_str()
                        .map(|n| format!("{n} ({})", opt_str(&a["type"])))
                        .unwrap_or_else(|| opt_str(&a["type"]).to_owned());
                    let _ = writeln!(
                        out,
                        "  {:<8} {:<24} {:<10} {:>8} {:>12} {:>12}",
                        opt_str(&a["id"]),
                        label,
                        opt_str(&a["status"]),
                        a["pending"].as_u64().unwrap_or(0),
                        opt_bytes(&a["mailbox_bytes"]),
                        opt_bytes(&a["peak_memory_bytes"])
                    );
                }
            }
        }

        if let Some(tables) = vm["tables"].as_array() {
            let limit = if opts.show_all_tables {
                tables.len()
            } else {
                opts.top.min(tables.len())
            };
            let _ = writeln!(
                out,
                "\n[Shared / ETS Tables (showing {limit} of {}{})]",
                tables.len(),
                if vm["tables_truncated"] == true {
                    ", truncated"
                } else {
                    ""
                }
            );
            if tables.is_empty() {
                let _ = writeln!(out, "  (none)");
            } else {
                let _ = writeln!(
                    out,
                    "  {:<18} {:<14} {:<8} {:>8} {:>12} {:<10}",
                    "NAME/ID", "KIND", "OWNER", "ROWS", "BYTES", "ACCESS"
                );
                for t in tables.iter().take(limit) {
                    let label = t["name"]
                        .as_str()
                        .unwrap_or_else(|| opt_str(&t["id"]));
                    let _ = writeln!(
                        out,
                        "  {:<18} {:<14} {:<8} {:>8} {:>12} {:<10}",
                        label,
                        opt_str(&t["kind"]),
                        opt_str(&t["owner"]),
                        t["rows"].as_u64().unwrap_or(0),
                        opt_bytes(&t["bytes"]),
                        opt_str(&t["access"])
                    );
                }
            }
        }
    } else if kind == KIND_PANIC_CRASH {
        let _ = writeln!(
            out,
            "\n[VM & Scheduler]\n  (omitted in panic_crash mode to avoid locking VM state on a crashing thread)"
        );
    }

    if (opts.show_backtrace || kind == KIND_PANIC_CRASH) && dump["backtrace"].is_string() {
        let bt = dump["backtrace"].as_str().unwrap_or("");
        if !bt.trim().is_empty() {
            let _ = writeln!(out, "\n[Backtrace]\n{bt}");
        }
    }

    out
}

/// Entry point for `cel crash-dump <FILE> [options]`.
pub fn run_cli(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{CLI_USAGE}");
        return if args.is_empty() { 1 } else { 0 };
    }

    let mut opts = ViewOptions::default();
    let mut file_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => opts.json = true,
            "--actors" => opts.show_all_actors = true,
            "--tables" => opts.show_all_tables = true,
            "--backtrace" => opts.show_backtrace = true,
            "--top" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("E_ARGUMENTS: --top requires a positive integer");
                    return 1;
                };
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => opts.top = n,
                    _ => {
                        eprintln!("E_ARGUMENTS: invalid --top value `{val}`");
                        return 1;
                    }
                }
            }
            arg if arg.starts_with('-') => {
                eprintln!("E_ARGUMENTS: unknown crash-dump option `{arg}`");
                return 1;
            }
            arg => {
                if file_path.is_some() {
                    eprintln!("E_ARGUMENTS: unexpected extra file argument `{arg}`");
                    return 1;
                }
                file_path = Some(arg.to_owned());
            }
        }
        i += 1;
    }

    let Some(path) = file_path else {
        eprintln!("E_ARGUMENTS: missing dump file path\n{CLI_USAGE}");
        return 1;
    };

    let content = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("E_INPUT: cannot read dump file `{path}`: {err}");
            return 1;
        }
    };

    let parsed = match parse_dump(&content) {
        Ok(val) => val,
        Err(err) => {
            eprintln!("E_DUMP_FORMAT: {err}");
            return 1;
        }
    };

    if opts.json {
        match serde_json::to_string_pretty(&parsed) {
            Ok(pretty) => println!("{pretty}"),
            Err(err) => {
                eprintln!("E_JSON: {err}");
                return 1;
            }
        }
    } else {
        print!("{}", format_dump_report(&parsed, &opts));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{Config, Session};

    #[test]
    fn healthy_snapshot_round_trip_and_cli_render() {
        let mut session = Session::new(Config::default()).expect("shell session");
        let def = session
            .submit(
                "actor Counter { state { n: u64 = 0 } on Inc() -> u64 { state.n += 1; return state.n; } }",
            )
            .expect("define actor");
        assert!(def.outcome.error.is_none());
        let spawned = session
            .submit("c = spawn(Counter).")
            .expect("spawn actor");
        assert!(spawned.outcome.error.is_none());
        let called = session
            .submit("call(c, Counter::Inc()).")
            .expect("call actor");
        assert!(called.outcome.error.is_none());

        let handle = session
            .observer_handle()
            .expect("shell actor runtime should expose observer handle");
        let tmp_dir = std::env::temp_dir().join(format!(
            "ucell_crash_dump_test_{}",
            std::process::id()
        ));
        let dump_path = tmp_dir.join("healthy.dump");
        let written =
            write_healthy_snapshot(&dump_path, Some(&handle), "unit-test snapshot")
                .expect("write healthy snapshot");
        assert_eq!(written["format_version"], FORMAT_VERSION);
        assert_eq!(written["kind"], KIND_HEALTHY_SNAPSHOT);
        assert!(written["vm"].is_object());
        assert!(written["vm"]["actors_count"].as_u64().unwrap_or(0) >= 1);

        let raw = std::fs::read_to_string(&dump_path).expect("read dump file");
        let parsed = parse_dump(&raw).expect("parse written dump");
        let report = format_dump_report(&parsed, &ViewOptions::default());
        assert!(report.contains("Healthy Runtime Snapshot"));
        assert!(report.contains("unit-test snapshot"));
        assert!(report.contains("[VM & Scheduler]"));
        assert!(report.contains("Counter"));

        assert_eq!(run_cli(&[dump_path.to_string_lossy().into_owned()]), 0);
        assert_eq!(
            run_cli(&[
                dump_path.to_string_lossy().into_owned(),
                "--json".into()
            ]),
            0
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn panic_dump_is_lock_free_and_parses_cleanly() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "ucell_panic_dump_test_{}",
            std::process::id()
        ));
        let dump_path = tmp_dir.join("panic.dump");
        write_panic_dump(
            &dump_path,
            "simulated panic in test",
            Some("src/demo.rs:42:9"),
            "0: demo::boom\n1: std::rt::lang_start",
        )
        .expect("write panic dump");

        let raw = std::fs::read_to_string(&dump_path).expect("read panic dump");
        let parsed = parse_dump(&raw).expect("parse panic dump");
        assert_eq!(parsed["kind"], KIND_PANIC_CRASH);
        assert!(parsed["vm"].is_null());
        assert!(parsed["atoms"].is_null());

        let report = format_dump_report(&parsed, &ViewOptions::default());
        assert!(report.contains("Unhandled Panic Crash Dump"));
        assert!(report.contains("simulated panic in test"));
        assert!(report.contains("src/demo.rs:42:9"));
        assert!(report.contains("demo::boom"));
        assert!(report.contains("omitted in panic_crash mode"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn parse_dump_rejects_invalid_payloads() {
        assert!(parse_dump("not json").is_err());
        assert!(parse_dump("{}").is_err());
        assert!(parse_dump(r#"{"format_version":99,"kind":"panic_crash"}"#).is_err());
        assert!(parse_dump(r#"{"format_version":1,"kind":"mystery"}"#).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fatal_signal_dump_is_valid_json_and_renders_in_viewer() {
        let mut buf = [0u8; 2048];
        let len = fatal_signal::format_dump(&mut buf, libc::SIGSEGV, 1, 0xdeadbeef, 4242, 1_700_000_000_000);
        let text = std::str::from_utf8(&buf[..len]).expect("utf8 signal dump");
        let parsed = parse_dump(text).expect("valid crash dump json");
        assert_eq!(parsed["format_version"], FORMAT_VERSION);
        assert_eq!(parsed["kind"], KIND_PANIC_CRASH);
        assert_eq!(parsed["pid"], 4242);
        let reason = parsed["reason"].as_str().expect("reason");
        assert!(reason.contains("SIGSEGV"));
        assert!(reason.contains("0xdeadbeef"));
        let summary = format_dump_report(&parsed, &ViewOptions::default());
        assert!(summary.contains("SIGSEGV"));
    }
}
