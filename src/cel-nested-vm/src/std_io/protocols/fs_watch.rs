//! `std::fs_watch` protocol adapter for `ProtocolHub` (`ScheduledActor` / `CodeServer`).
//!
//! Wraps `crate::fs_watch_core::FsWatchInstance` inside `ProtocolTable` so Actor teardown
//! (`SocketOwner` drop) or explicit `fs_watch:close` immediately closes the OS watcher.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use super::{Context, Value};
use crate::fs_watch_core::{platform_info_string, FsWatchInstance};

struct WatchHandle {
    instance: Arc<FsWatchInstance>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.instance.close_now();
    }
}

fn extract_string_vec(val: &Value) -> Result<Vec<String>, String> {
    let Value::Vector { elements, .. } = val else {
        return Err("expected Vec<String> for fs_watch filter rules".into());
    };
    let mut out = Vec::with_capacity(elements.len());
    for item in elements {
        let Value::Text(s) = item else {
            return Err("expected String element inside fs_watch filter rules".into());
        };
        out.push(s.to_string());
    }
    Ok(out)
}

pub(super) fn try_run_sync(
    cx: &mut Context,
    io_root: &Path,
    env_map: &HashMap<String, String>,
    op: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    match (op, args) {
        ("platform_info", []) => Some(Ok(Value::Text(platform_info_string()))),
        ("open", [Value::Text(mode), Value::U64(debounce_ms), Value::U64(poll_interval_ms)]) => {
            let res = FsWatchInstance::open(
                io_root,
                Some(env_map),
                mode,
                *debounce_ms,
                *poll_interval_ms,
            )
            .and_then(|instance| cx.insert(WatchHandle { instance }));
            Some(res)
        }
        ("set_filter", [Value::U64(id), Value::U64(flags), rules_val]) => {
            let res = extract_string_vec(rules_val).and_then(|rules| {
                cx.get::<WatchHandle>(*id)
                    .and_then(|h| h.instance.set_filter(*flags, &rules))
                    .map(Value::Bool)
            });
            Some(res)
        }
        ("watch", [Value::U64(id), Value::Text(path), Value::Bool(recursive)]) => {
            let res = cx
                .get::<WatchHandle>(*id)
                .and_then(|h| h.instance.watch(path, *recursive))
                .map(Value::Bool);
            Some(res)
        }
        ("unwatch", [Value::U64(id), Value::Text(path)]) => {
            let res = cx
                .get::<WatchHandle>(*id)
                .and_then(|h| h.instance.unwatch(path))
                .map(Value::Bool);
            Some(res)
        }
        ("backend", [Value::U64(id)]) => {
            let res = cx
                .get::<WatchHandle>(*id)
                .map(|h| Value::Text(h.instance.backend()));
            Some(res)
        }
        ("watched_count", [Value::U64(id)]) => {
            let res = cx
                .get::<WatchHandle>(*id)
                .map(|h| Value::U64(h.instance.watched_count()));
            Some(res)
        }
        ("inject_overflow", [Value::U64(id)]) => {
            let res = cx.get::<WatchHandle>(*id).map(|h| {
                h.instance.inbox.inject_overflow_signal();
                Value::Bool(true)
            });
            Some(res)
        }
        ("recv", [Value::U64(id)]) => {
            let handle = match cx.get::<WatchHandle>(*id) {
                Ok(h) => h,
                Err(e) => return Some(Err(e)),
            };
            handle.instance.inbox.try_pop_ready_sync().map(|res| {
                res.map(|items| {
                    let cap = items.len();
                    let elements: Vec<Value> = items.into_iter().map(Value::Bytes).collect();
                    Value::Vector {
                        elements: elements.into(),
                        capacity: cap,
                    }
                })
            })
        }
        _ => None,
    }
}

pub(super) async fn run(
    cx: &mut Context,
    io_root: &Path,
    env_map: &HashMap<String, String>,
    op: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    if let Some(res) = try_run_sync(cx, io_root, env_map, op, &args) {
        return res;
    }
    match (op, args.as_slice()) {
        ("recv", [Value::U64(id)]) => {
            let handle = cx.get::<WatchHandle>(*id)?;
            let items = handle.instance.inbox.recv_async().await?;
            let cap = items.len();
            let elements: Vec<Value> = items.into_iter().map(Value::Bytes).collect();
            Ok(Value::Vector {
                elements: elements.into(),
                capacity: cap,
            })
        }
        _ => Err(format!("invalid fs_watch operation `{op}`")),
    }
}
