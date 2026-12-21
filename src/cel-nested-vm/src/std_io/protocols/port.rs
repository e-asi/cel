//! Isolated external process `std::port` subsystem (S6 #34–#38).
//!
//! Features:
//! - Bounded stdin/stdout queues (`tokio::sync::mpsc`) for backpressure.
//! - Framing modes: `line`, `packet4`/`p4`, `packet2`/`p2`, `packet1`/`p1`, `raw`.
//! - Security policy: explicit allowlist (`--allow-port CMD`) & max concurrent ports (`--max-ports N`).
//! - Process-group isolation & guaranteed teardown on `close`, Actor exit, or VM drop.
use super::{Context, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

const PORT_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    Line,
    Packet4,
    Packet2,
    Packet1,
    Raw,
}

impl Framing {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "line" => Ok(Self::Line),
            "packet4" | "p4" => Ok(Self::Packet4),
            "packet2" | "p2" => Ok(Self::Packet2),
            "packet1" | "p1" => Ok(Self::Packet1),
            "raw" => Ok(Self::Raw),
            other => Err(format!(
                "invalid port framing `{other}` (expected line, packet4/p4, packet2/p2, packet1/p1, or raw)"
            )),
        }
    }
}

pub(crate) struct PortPolicy {
    pub allowed_ports: Vec<String>,
    pub max_ports: usize,
    pub active_ports: Arc<AtomicUsize>,
}

impl PortPolicy {
    fn check_command(&self, cmd: &str) -> Result<(), String> {
        if cmd.is_empty() || cmd.contains('\0') {
            return Err("invalid port command".into());
        }
        if self.allowed_ports.is_empty() {
            return Err(format!(
                "port command `{cmd}` denied: pass --allow-port {cmd} (or --allow-port *) to enable external ports"
            ));
        }
        let cmd_base = Path::new(cmd).file_name().and_then(|s| s.to_str());
        let ok = self.allowed_ports.iter().any(|allowed| {
            allowed == "*"
                || allowed == cmd
                || (cmd_base.is_some() && Some(allowed.as_str()) == cmd_base)
        });
        if !ok {
            return Err(format!("port command `{cmd}` is not in --allow-port allowlist"));
        }
        Ok(())
    }
}

struct PortHandle {
    os_pid: u32,
    framing: Framing,
    stdin_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    stdout_rx: AsyncMutex<mpsc::Receiver<Result<Vec<u8>, String>>>,
    child: Arc<Mutex<Option<Child>>>,
    exit_status: Arc<Mutex<Option<String>>>,
    active_counter: Arc<AtomicUsize>,
}

impl Drop for PortHandle {
    fn drop(&mut self) {
        self.active_counter.fetch_sub(1, Ordering::AcqRel);
        let child = self.child.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut child) = child {
            kill_child_tree(&mut child);
        } else {
            kill_pid_tree(self.os_pid);
        }
    }
}

fn kill_pid_tree(os_pid: u32) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let pid = os_pid as i32;
        if pid > 1 {
            unsafe {
                kill(-pid, 9);
                kill(pid, 9);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = os_pid;
}

fn kill_child_tree(child: &mut Child) {
    kill_pid_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn write_framed(w: &mut impl Write, framing: Framing, payload: &[u8]) -> Result<(), String> {
    match framing {
        Framing::Line => {
            w.write_all(payload).map_err(|e| e.to_string())?;
            if !payload.ends_with(b"\n") {
                w.write_all(b"\n").map_err(|e| e.to_string())?;
            }
        }
        Framing::Packet4 => {
            let len = u32::try_from(payload.len()).map_err(|_| "packet4 payload too large")?;
            w.write_all(&len.to_be_bytes()).map_err(|e| e.to_string())?;
            w.write_all(payload).map_err(|e| e.to_string())?;
        }
        Framing::Packet2 => {
            let len = u16::try_from(payload.len()).map_err(|_| "packet2 payload exceeds 65535 bytes")?;
            w.write_all(&len.to_be_bytes()).map_err(|e| e.to_string())?;
            w.write_all(payload).map_err(|e| e.to_string())?;
        }
        Framing::Packet1 => {
            let len = u8::try_from(payload.len()).map_err(|_| "packet1 payload exceeds 255 bytes")?;
            w.write_all(&[len]).map_err(|e| e.to_string())?;
            w.write_all(payload).map_err(|e| e.to_string())?;
        }
        Framing::Raw => {
            w.write_all(payload).map_err(|e| e.to_string())?;
        }
    }
    w.flush().map_err(|e| e.to_string())
}

fn read_framed(
    reader: &mut BufReader<impl Read>,
    framing: Framing,
    max_bytes: usize,
) -> Option<Result<Vec<u8>, String>> {
    match framing {
        Framing::Line => {
            let mut buf = Vec::new();
            let limit = (max_bytes as u64).saturating_add(1);
            match reader.by_ref().take(limit).read_until(b'\n', &mut buf) {
                Ok(0) => None,
                Ok(_) => {
                    if buf.len() > max_bytes {
                        return Some(Err("port line exceeds max_bytes budget".into()));
                    }
                    if buf.ends_with(b"\n") {
                        buf.pop();
                        if buf.ends_with(b"\r") {
                            buf.pop();
                        }
                    }
                    Some(Ok(buf))
                }
                Err(e) => Some(Err(e.to_string())),
            }
        }
        Framing::Packet4 | Framing::Packet2 | Framing::Packet1 => {
            let hdr_len = match framing {
                Framing::Packet4 => 4,
                Framing::Packet2 => 2,
                Framing::Packet1 => 1,
                _ => unreachable!(),
            };
            let mut hdr = [0u8; 4];
            let slice = &mut hdr[..hdr_len];
            let mut got = 0usize;
            while got < hdr_len {
                match reader.read(&mut slice[got..]) {
                    Ok(0) if got == 0 => return None,
                    Ok(0) => return Some(Err("truncated port frame header".into())),
                    Ok(n) => got += n,
                    Err(e) => return Some(Err(e.to_string())),
                }
            }
            let len = match framing {
                Framing::Packet4 => u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize,
                Framing::Packet2 => u16::from_be_bytes([hdr[0], hdr[1]]) as usize,
                Framing::Packet1 => hdr[0] as usize,
                _ => unreachable!(),
            };
            if len > max_bytes {
                return Some(Err("port frame exceeds max_bytes budget".into()));
            }
            let mut payload = vec![0u8; len];
            match reader.read_exact(&mut payload) {
                Ok(()) => Some(Ok(payload)),
                Err(e) => Some(Err(format!("port frame read failed: {e}"))),
            }
        }
        Framing::Raw => {
            let mut buf = vec![0u8; max_bytes.clamp(1, 65536)];
            match reader.read(&mut buf) {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some(Ok(buf))
                }
                Err(e) => Some(Err(e.to_string())),
            }
        }
    }
}

pub(super) async fn run(
    cx: &mut Context,
    policy: &PortPolicy,
    op: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    match (op, args.as_slice()) {
        ("open", [Value::Text(cmd), Value::Vector { elements, .. }, Value::Text(framing_str)]) => {
            policy.check_command(cmd)?;
            let framing = Framing::parse(framing_str)?;
            let prev = policy.active_ports.fetch_add(1, Ordering::AcqRel);
            if prev >= policy.max_ports {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                return Err(format!("max_ports limit ({}) exceeded", policy.max_ports));
            }
            let mut cmd_args = Vec::with_capacity(elements.len());
            for el in elements {
                let Value::Text(s) = el else {
                    policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                    return Err("port args must be Vec<String>".into());
                };
                cmd_args.push(s.clone());
            }

            let mut command = Command::new(cmd);
            command
                .args(&cmd_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                    return Err(format!("failed to spawn port `{cmd}`: {e}"));
                }
            };
            let os_pid = child.id();
            let Some(mut child_stdin) = child.stdin.take() else {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                let _ = child.kill();
                return Err("port child missing stdin pipe".into());
            };
            let Some(child_stdout) = child.stdout.take() else {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                let _ = child.kill();
                return Err("port child missing stdout pipe".into());
            };

            let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(PORT_QUEUE_CAPACITY);
            let (stdout_tx, stdout_rx) = mpsc::channel::<Result<Vec<u8>, String>>(PORT_QUEUE_CAPACITY);
            let child_arc = Arc::new(Mutex::new(Some(child)));
            let exit_status = Arc::new(Mutex::new(None::<String>));
            let max_bytes = cx.limit().max(4096);

            if let Err(e) = std::thread::Builder::new()
                .name(format!("cel-port-in-{os_pid}"))
                .spawn(move || {
                    while let Some(payload) = stdin_rx.blocking_recv() {
                        if write_framed(&mut child_stdin, framing, &payload).is_err() {
                            break;
                        }
                    }
                })
            {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                if let Ok(mut guard) = child_arc.lock() {
                    if let Some(mut c) = guard.take() {
                        kill_child_tree(&mut c);
                    }
                }
                return Err(format!("port stdin thread spawn failed: {e}"));
            }

            let child_for_reader = child_arc.clone();
            let status_for_reader = exit_status.clone();
            if let Err(e) = std::thread::Builder::new()
                .name(format!("cel-port-out-{os_pid}"))
                .spawn(move || {
                    let mut reader = BufReader::new(child_stdout);
                    while let Some(item) = read_framed(&mut reader, framing, max_bytes) {
                        if stdout_tx.blocking_send(item).is_err() {
                            break;
                        }
                    }
                    let child = child_for_reader.lock().ok().and_then(|mut g| g.take());
                    if let Some(mut c) = child {
                        if let Ok(st) = c.wait() {
                            let label = match st.code() {
                                Some(code) => format!("exit:{code}"),
                                None => "signal".into(),
                            };
                            if let Ok(mut s) = status_for_reader.lock() {
                                *s = Some(label);
                            }
                        }
                    }
                })
            {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                if let Ok(mut guard) = child_arc.lock() {
                    if let Some(mut c) = guard.take() {
                        kill_child_tree(&mut c);
                    }
                }
                return Err(format!("port stdout thread spawn failed: {e}"));
            }

            let handle = PortHandle {
                os_pid,
                framing,
                stdin_tx: Mutex::new(Some(stdin_tx)),
                stdout_rx: AsyncMutex::new(stdout_rx),
                child: child_arc,
                exit_status,
                active_counter: policy.active_ports.clone(),
            };
            cx.insert(handle)
        }
        ("send", [Value::U64(id), Value::Bytes(data)]) => {
            let handle = cx.get::<PortHandle>(*id)?;
            if handle.framing == Framing::Packet1 && data.len() > u8::MAX as usize {
                return Err("packet1 payload exceeds 255 bytes".into());
            }
            if handle.framing == Framing::Packet2 && data.len() > u16::MAX as usize {
                return Err("packet2 payload exceeds 65535 bytes".into());
            }
            let tx = handle
                .stdin_tx
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| "port stdin closed".to_string())?;
            tx.send(data.to_vec())
                .await
                .map_err(|_| "port stdin closed".to_string())?;
            Ok(Value::Bool(true))
        }
        ("close_stdin", [Value::U64(id)]) => {
            let handle = cx.get::<PortHandle>(*id)?;
            if let Ok(mut g) = handle.stdin_tx.lock() {
                g.take();
            }
            Ok(Value::Bool(true))
        }
        ("run", [Value::Text(cmd), Value::Vector { elements, .. }, Value::Text(stdin_text)]) => {
            policy.check_command(cmd)?;
            let prev = policy.active_ports.fetch_add(1, Ordering::AcqRel);
            if prev >= policy.max_ports {
                policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                return Err(format!("max_ports limit ({}) exceeded", policy.max_ports));
            }
            let mut cmd_args = Vec::with_capacity(elements.len());
            for el in elements {
                let Value::Text(s) = el else {
                    policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                    return Err("port args must be Vec<String>".into());
                };
                cmd_args.push(s.clone());
            }

            let mut command = Command::new(cmd);
            command
                .args(&cmd_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    policy.active_ports.fetch_sub(1, Ordering::AcqRel);
                    return Err(format!("failed to spawn port `{cmd}`: {e}"));
                }
            };
            let os_pid = child.id();
            let child_stdin = child.stdin.take();
            let child_stdout = child.stdout.take();
            let child_stderr = child.stderr.take();
            let stdin_bytes = stdin_text.as_bytes().to_vec();
            let active_counter = policy.active_ports.clone();
            let child_arc = Arc::new(Mutex::new(Some(child)));

            // Drop guard guarantees the child process tree is killed if the outer future
            // is cancelled (e.g. by `run_timeout`).
            struct RunGuard {
                os_pid: u32,
                child: Arc<Mutex<Option<Child>>>,
                active_counter: Arc<AtomicUsize>,
            }
            impl Drop for RunGuard {
                fn drop(&mut self) {
                    self.active_counter.fetch_sub(1, Ordering::AcqRel);
                    let child = self.child.lock().ok().and_then(|mut g| g.take());
                    if let Some(mut c) = child {
                        kill_child_tree(&mut c);
                    } else {
                        kill_pid_tree(self.os_pid);
                    }
                }
            }
            let _guard = RunGuard {
                os_pid,
                child: child_arc.clone(),
                active_counter,
            };

            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .name(format!("cel-port-run-{os_pid}"))
                .spawn(move || {
                    if let Some(mut stdin) = child_stdin {
                        if !stdin_bytes.is_empty() {
                            let _ = stdin.write_all(&stdin_bytes);
                        }
                        // Dropping stdin sends EOF so interactive tools exit cleanly.
                    }
                    let err_thread = child_stderr.map(|mut err_pipe| {
                        std::thread::spawn(move || {
                            let mut buf = Vec::new();
                            let _ = err_pipe.read_to_end(&mut buf);
                            String::from_utf8_lossy(&buf).into_owned()
                        })
                    });
                    let stdout_str = if let Some(mut out_pipe) = child_stdout {
                        let mut buf = Vec::new();
                        let _ = out_pipe.read_to_end(&mut buf);
                        String::from_utf8_lossy(&buf).into_owned()
                    } else {
                        String::new()
                    };
                    let stderr_str = err_thread
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();
                    let exit_code = match child_arc.lock().ok().and_then(|mut g| g.take()) {
                        Some(mut c) => c
                            .wait()
                            .ok()
                            .and_then(|st| st.code())
                            .map(i64::from)
                            .unwrap_or(-1),
                        None => -1,
                    };
                    let _ = tx.send((exit_code, stdout_str, stderr_str));
                })
                .map_err(|e| format!("port run thread spawn failed: {e}"))?;

            let (exit_code, stdout_str, stderr_str) = rx
                .await
                .map_err(|_| "port run worker terminated unexpectedly".to_string())?;
            Ok(Value::Vector {
                elements: vec![
                    Value::Text(exit_code.to_string()),
                    Value::Text(stdout_str),
                    Value::Text(stderr_str),
                ]
                .into(),
                capacity: 3,
            })
        }
        ("recv", [Value::U64(id)]) => {
            let handle = cx.get::<PortHandle>(*id)?;
            let mut rx = handle.stdout_rx.lock().await;
            match rx.recv().await {
                Some(Ok(bytes)) => Ok(Value::bytes(bytes)),
                Some(Err(err)) => Err(err),
                None => {
                    let st = handle
                        .exit_status
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_else(|| "eof".into());
                    Err(format!("port_closed:{st}"))
                }
            }
        }
        ("exit_status", [Value::U64(id)]) => {
            let handle = cx.get::<PortHandle>(*id)?;
            if let Ok(g) = handle.exit_status.lock() {
                if let Some(ref st) = *g {
                    return Ok(Value::Text(st.clone()));
                }
            }
            if let Ok(mut guard) = handle.child.lock() {
                if let Some(ref mut c) = *guard {
                    if let Ok(Some(st)) = c.try_wait() {
                        let label = match st.code() {
                            Some(code) => format!("exit:{code}"),
                            None => "signal".into(),
                        };
                        if let Ok(mut s) = handle.exit_status.lock() {
                            *s = Some(label.clone());
                        }
                        return Ok(Value::Text(label));
                    }
                }
            }
            Ok(Value::Text("running".into()))
        }
        ("os_pid", [Value::U64(id)]) => {
            let handle = cx.get::<PortHandle>(*id)?;
            Ok(Value::U64(handle.os_pid as u64))
        }
        _ => Err("invalid port operation".into()),
    }
}
