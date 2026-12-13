//! One WebSocket request samples exactly one visible view. IDs travel as strings.
use super::{cursor, hex, host, json, list_page, utf8_preview, Handle, Json, Modules, Names, SocketAddr, PAGE};
use cel_nested_vm::scheduled_actor::observer::{ActorDetailSection, ObserverResource, TraceSession};
type Response = Result<Option<Json>, &'static str>;
fn group(title: &str, fields: Json) -> Json {
    json!({"title":title,"fields":fields})
}
fn budget_field(label: &str, bytes: usize) -> Json {
    if bytes == usize::MAX {
        json!([label, "无上限"])
    } else {
        json!([label, bytes, "B"])
    }
}
fn page(mut records: Vec<(u64, Json)>) -> Json {
    let more = records.len() > PAGE;
    records.truncate(PAGE);
    let next = records.last().filter(|_| more).map(|r| r.0.to_string());
    json!({"rows":records.into_iter().map(|r|r.1).collect::<Vec<_>>(),"next":next})
}
macro_rules! available {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return Ok(None),
        }
    };
}
fn ident(q: &Json, key: &str) -> Result<u64, &'static str> {
    q[key]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or("无效的 ID")
}
pub(super) async fn sample(
    h: &Handle,
    q: &Json,
    names: &Names,
    modules: &Modules,
    local: SocketAddr,
    peer: SocketAddr,
    trace: &mut Option<TraceSession>,
) -> Response {
    if let Some(action) = q["action"].as_str() {
        return match action {
            "stop_actor" => {
                let id = ident(q, "actor")?;
                let stopped = h.stop_actor(id)?;
                Ok(Some(json!({
                    "action": "stop_actor",
                    "actor": id.to_string(),
                    "stopped": stopped
                })))
            }
            "export_dump" => {
                let reason = q["reason"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("observer web export");
                let dump = crate::crash_dump::build_healthy_snapshot(Some(h), reason);
                Ok(Some(json!({
                    "action": "export_dump",
                    "dump": dump
                })))
            }
            _ => Err("Unknown action"),
        };
    }
    let io_group = |s: &cel_nested_vm::std_io::Stats, workers: usize| {
        group(
            "标准 I/O 驱动",
            json!([
                ["文件线程", workers],
                ["在途操作", s.inflight],
                ["请求内存", s.request_bytes, "B"],
                ["已提交", s.submitted],
                ["已交付", s.delivered],
                ["已丢弃", s.discarded],
                ["套接字 / 协议句柄", s.sockets]
            ]),
        )
    };
    let transport = || {
        group(
            "Observer 连接",
            json!([
                ["监听地址", local.to_string()],
                ["客户端", peer.to_string()],
                ["传输", "WebSocket"],
                ["路径", "/stream"]
            ]),
        )
    };
    let mut data = json!({"rows":[],"next":null});
    match q["view"].as_str() {
        Some("system") => {
            let s = available!(h.summary());
            let (domain, up, max) = available!(h.identity());
            let (injector, workers) = available!(h.scheduler());
            let life = available!(h.lifecycle_summary());
            let host = host::sample();
            let io = available!(h.io());
            let cpus = std::thread::available_parallelism().ok().map(|n| n.get());
            let total = workers
                .iter()
                .map(|w| w.0)
                .fold(injector, usize::saturating_add);
            let pct = |used: usize, lim: usize| -> String {
                match used.saturating_mul(100).checked_div(lim) {
                    None => format!("{used} / {lim}"),
                    Some(ratio) => format!("{used} / {lim} ({ratio} % used)"),
                }
            };
            let atom_cnt = celc_mir::atom::atom_count();
            let atom_lim = celc_mir::atom::configured_limit();
            data["statusBar"] = json!({
                "processes": s.actors,
                "tables": s.tables,
                "domain": domain.to_string()
            });
            data["groups"] = json!([
                group(
                    "System and Architecture · 系统与架构",
                    json!([
                        ["cel 版本", celc_project::RUNTIME_VERSION],
                        ["VM 域", domain.to_string()],
                        ["进程 PID", std::process::id()],
                        ["操作系统", std::env::consts::OS],
                        ["编译目标", celc_project::BUILD_TARGET],
                        ["目标架构", std::env::consts::ARCH],
                        ["字长", usize::BITS / 8, "B"],
                        [
                            "字节序",
                            if cfg!(target_endian = "little") {
                                "little-endian"
                            } else {
                                "big-endian"
                            }
                        ]
                    ])
                ),
                group(
                    "Memory Usage · 内存使用",
                    json!([
                        ["进程常驻内存", host.rss, "B"],
                        ["常驻峰值", host.peak, "B"],
                        ["私有提交", host.commit, "B"],
                        ["Atom 名称载荷", celc_mir::atom::atom_name_bytes(), "B"],
                        ["待收回复载荷", s.waits.reply_bytes, "B"],
                        ["I/O 请求预留", io.as_ref().map(|x| x.0.request_bytes), "B"]
                    ])
                ),
                group(
                    "CPUs and Threads · CPU 与线程",
                    json!([
                        ["可用逻辑 CPU", cpus],
                        ["调度线程", s.workers],
                        ["已停放调度线程", workers.iter().filter(|w| w.1).count()],
                        ["文件工作线程", io.as_ref().map(|x| x.1)],
                        ["并行调度", s.workers > 1]
                    ])
                ),
                group(
                    "Statistics · 运行统计",
                    json!([
                        ["VM 运行时间", up, "dur"],
                        ["就绪队列", total],
                        ["等待项 / 就绪等待", format!("{} / {}", s.waits.pending, s.waits.ready)],
                        ["定时与截止项", s.waits.deadline_entries],
                        ["Links / Monitors", format!("{} / {}", life.links, life.monitors)],
                        ["累计重启 / 退出", format!("{} / {}", life.restarts, life.exits)],
                        ["进程 I/O 输入", host.read, "B"],
                        ["进程 I/O 输出", host.write, "B"]
                    ])
                ),
                group(
                    "System statistics / limit · 资源与上限",
                    json!([
                        ["Actors", pct(s.actors, max)],
                        ["注册名 / 监督组", format!("{} / {}", life.names, life.groups)],
                        ["Atoms", pct(atom_cnt, atom_lim)],
                        ["共享表", s.tables],
                        [
                            "I/O 句柄",
                            io.as_ref().map(|x| x.0.sockets)
                        ],
                        budget_field("回复内存预算", s.waits.reply_budget)
                    ])
                )
            ]);
        }
        Some("load") => {
            let after = cursor(q)?;
            let summary = available!(h.summary());
            let host = host::sample();
            let (injector, workers) = available!(h.scheduler());
            let queue = workers
                .iter()
                .map(|w| w.0)
                .fold(injector, usize::saturating_add);
            let io = available!(h.io());
            data["memorySeries"] = json!({
                "rss": host.rss,
                "peak": host.peak,
                "commit": host.commit,
                "atoms": celc_mir::atom::atom_name_bytes(),
                "waits": summary.waits.reply_bytes,
                "io": io.as_ref().map(|x| x.0.request_bytes)
            });
            data["ioSeries"] = json!({
                "read": host.read,
                "write": host.write
            });
            data["charts"] = json!([
                ["cpu", "进程 CPU", "%", host.cpu_us, "cpu"],
                ["queue", "调度队列", "项", queue],
                ["rss", "进程常驻内存", "B", host.rss],
                ["actors", "活跃 Actor", "个", summary.actors],
                ["read", "进程 I/O 输入", "B/s", host.read, "rate"],
                ["write", "进程 I/O 输出", "B/s", host.write, "rate"],
                ["waits", "待唤醒等待项", "项", summary.waits.pending]
            ]);
            let start = after.unwrap_or(0).min(usize::MAX as u64) as usize;
            let (sampled_at_ms, cpu) = available!(h.scheduler_cpu());
            data["schedulerCpu"] = json!({"atMs": sampled_at_ms, "threads": cpu});
            data["rows"] = json!(workers
                .iter()
                .enumerate()
                .skip(start)
                .take(PAGE)
                .map(|(i, (n, idle))| json!({
                    "cells": [i, if *idle { "parked" } else { "awake" }, n],
                    "status": if *idle { "parked" } else { "awake" },
                    "cpu": cpu.get(i).copied().flatten()
                }))
                .collect::<Vec<_>>());
            let end = after.unwrap_or(0).saturating_add(PAGE as u64);
            if end < workers.len() as u64 {
                data["next"] = json!(end.to_string());
            }
        }
        Some("memory") => {
            let waits = available!(h.waits());
            let host = host::sample();
            let io = available!(h.io());
            let table_query = json!({
                "v": 2,
                "view": "tables",
                "cursor": q["cursor"],
                "sort": q["sort"],
                "dir": q["dir"],
                "q": q["q"]
            });
            data = available!(list_page(h, &table_query, names)?);
            let page_table_bytes: u64 = data["rows"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(|r| r["cells"][4].as_u64())
                        .sum()
                })
                .unwrap_or(0);
            let atom_bytes = celc_mir::atom::atom_name_bytes() as u64;
            let reply_bytes = waits.reply_bytes as u64;
            let io_bytes = io.as_ref().map_or(0, |x| x.0.request_bytes as u64);
            let known = atom_bytes
                .saturating_add(reply_bytes)
                .saturating_add(io_bytes)
                .saturating_add(page_table_bytes);
            let other_rss = host.rss.unwrap_or(known).saturating_sub(known);
            data["allocators"] = json!([
                ["process", host.rss, host.commit, host.peak],
                ["tables_page", page_table_bytes, Json::Null, Json::Null],
                ["atoms", atom_bytes, Json::Null, Json::Null],
                [
                    "replies",
                    reply_bytes,
                    (waits.reply_budget != usize::MAX).then_some(waits.reply_budget),
                    Json::Null
                ],
                ["io", io.as_ref().map(|x| x.0.request_bytes), Json::Null, Json::Null]
            ]);
            data["breakdown"] = json!([
                ["共享表载荷(本页)", page_table_bytes, "#167491"],
                ["Atom 名称", atom_bytes, "#2a9d8f"],
                ["待收回复", reply_bytes, "#e9a03b"],
                ["I/O 预留", io_bytes, "#8e6bbf"],
                ["其他常驻堆/代码", other_rss, "#9fb2bc"]
            ]);
            #[cfg(feature = "fast-alloc")]
            let policy = format!(
                "mimalloc ≤ {} KiB / System",
                cel_allocator::SMALL_LIMIT / 1024
            );
            #[cfg(not(feature = "fast-alloc"))]
            let policy = "宿主分配器".to_string();
            data["groups"] = json!([
                group(
                    "进程与分配器",
                    json!([
                        ["分配策略", policy],
                        ["常驻", host.rss, "B"],
                        ["常驻峰值", host.peak, "B"],
                        ["私有提交", host.commit, "B"]
                    ])
                ),
                group(
                    "VM 内存归属",
                    json!([
                        ["等待回复", waits.reply_bytes, "B"],
                        budget_field("回复预算", waits.reply_budget),
                        ["I/O 预留", io.as_ref().map(|x| x.0.request_bytes), "B"],
                        ["Atom 名称载荷", celc_mir::atom::atom_name_bytes(), "B"],
                        ["共享表数量", data["total"]]
                    ])
                )
            ]);
            #[cfg(not(feature = "fast-alloc"))]
            if q["allocator"] == true {
                data["report"] = json!("当前构建使用系统分配器，分配器未提供内部统计。");
            }
            #[cfg(feature = "fast-alloc")]
            if q["allocator"] == true {
                data["report"] = json!(cel_allocator::observer_report());
            }
        }
        Some("applications" | "tree") => {
            let after = cursor(q)?;
            let ((groups, children, names_count, restarts, exits), edges) =
                available!(h.supervision(after, PAGE + 1));
            let linked = (modules.linked)();
            let tree_nodes: Vec<Json> = edges
                .iter()
                .take(PAGE)
                .map(|e| {
                    json!({
                        "spec": e.id.to_string(),
                        "parent": e.parent.to_string(),
                        "current": e.current.map(|id| id.to_string()),
                        "type": names.get(&e.kind).cloned().unwrap_or_else(|| format!("{:032x}", e.kind)),
                        "phase": e.phase,
                        "policy": format!("{:?}", e.policy),
                        "strategy": e.strategy,
                        "failures": e.failures,
                        "lastError": e.last_error
                    })
                })
                .collect();
            data = page(
                edges
                    .into_iter()
                    .map(|e| {
                        (
                            e.id,
                            json!({
                                "actor": e.current.map(|id| id.to_string()),
                                "parent": e.parent.to_string(),
                                "status": e.phase,
                                "cells": [
                                    e.parent.to_string(),
                                    e.id.to_string(),
                                    e.current.map(|id| id.to_string()),
                                    names.get(&e.kind).cloned().unwrap_or_else(|| format!("{:032x}", e.kind)),
                                    e.phase,
                                    format!("{:?}", e.policy),
                                    e.strategy,
                                    e.failures,
                                    if e.last_error.is_empty() { Json::Null } else { json!(e.last_error) }
                                ]
                            }),
                        )
                    })
                    .collect(),
            );
            data["tree"] = json!(tree_nodes);
            data["groups"] = json!([group(
                "应用与监督树",
                json!([
                    ["应用", modules.app.as_ref().map(|a| &a.0)],
                    ["版本", modules.app.as_ref().map(|a| &a.1)],
                    ["入口模块", linked.last()],
                    ["静态链接模块", linked.len()],
                    ["监督组", groups],
                    ["子规格", children],
                    ["注册名", names_count],
                    ["累计重启", restarts],
                    ["累计退出", exits]
                ])
            )]);
        }
        Some("names") => {
            let after_str = q["cursor"].as_str();
            let filter = q["q"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let mut entries = available!(h.registered_names(after_str, PAGE + 1));
            if let Some(needle) = filter {
                let low = needle.to_ascii_lowercase();
                entries.retain(|(name, id, kind)| {
                    let tname = names.get(kind).map(String::as_str).unwrap_or("");
                    name.to_ascii_lowercase().contains(&low)
                        || id.to_string().contains(&low)
                        || tname.to_ascii_lowercase().contains(&low)
                });
            }
            let more = entries.len() > PAGE;
            entries.truncate(PAGE);
            let next = entries.last().filter(|_| more).map(|e| e.0.clone());
            data["rows"] = json!(entries
                .into_iter()
                .map(|(reg, id, kind)| {
                    let tname = names
                        .get(&kind)
                        .cloned()
                        .unwrap_or_else(|| format!("{kind:032x}"));
                    json!({
                        "actor": id.to_string(),
                        "cells": [reg, id.to_string(), tname]
                    })
                })
                .collect::<Vec<_>>());
            data["next"] = json!(next);
        }
        Some("modules") => {
            let after = cursor(q)?;
            let filter = q["q"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let linked = (modules.linked)();
            let dynamic = modules.dynamic.try_read().ok().map(|v| v.clone());
            let dynamic = available!(dynamic);
            let low = filter.map(|s| s.to_ascii_lowercase());
            let all: Vec<(&String, &str)> = linked
                .iter()
                .map(|n| (n, "静态链接"))
                .chain(dynamic.iter().map(|n| (n, "动态代码映像")))
                .filter(|(n, _)| {
                    low.as_ref()
                        .is_none_or(|q| n.to_ascii_lowercase().contains(q.as_str()))
                })
                .collect();
            let start = after.unwrap_or(0).min(usize::MAX as u64) as usize;
            let total = all.len();
            data["rows"] = json!(all
                .into_iter()
                .skip(start)
                .take(PAGE)
                .map(|(n, kind)| json!({"cells": [n, kind]}))
                .collect::<Vec<_>>());
            let end = start.saturating_add(PAGE);
            if end < total {
                data["next"] = json!(end.to_string());
            }
        }
        Some("actors" | "tables" | "rows") => return list_page(h, q, names),
        Some("detail") => {
            use ActorDetailSection::*;
            let id = ident(q, "actor")?;
            let section = match q["section"].as_str() {
                Some("overview") => Some(Overview),
                Some("messages") => Some(Messages),
                Some("dictionary") => Some(Dictionary),
                Some("stack") => Some(Stack),
                Some("state") => Some(State),
                Some(_) => return Err("Unknown Actor detail section"),
                None => None,
            };
            let includes = |item| section.is_none_or(|section| section == item);
            let full = available!(h.detail_section(id, section)?);
            let a = &full.diagnostic;
            if includes(Overview) {
                let rel = &full.relations;
                let stats = (!full.stats.jit_unaccounted).then_some(full.stats);
                let reg_label = if rel.registered_names.is_empty() {
                    Json::Null
                } else {
                    json!(rel.registered_names.join(", "))
                };
                let mailbox_cap = if full.mailbox.0 == 0 {
                    format!("{} B / 无上限", full.mailbox.1)
                } else {
                    format!("{} B / {} 条上限", full.mailbox.1, full.mailbox.0)
                };
                data["groups"] = json!([
                    group(
                        "进程信息",
                        json!([
                            ["Actor ID", id.to_string()],
                            ["注册名", reg_label],
                            ["类型", full.name.as_ref()],
                            ["状态", a.status],
                            ["待处理消息", a.pending],
                            ["邮箱缓冲", mailbox_cap],
                            ["进程字典", format!("{} 项 / {} B", full.pdict_entries, full.pdict_bytes)],
                            ["当前处理函数", a.handler],
                            ["调用序号", a.turn_id.map(|n| n.to_string())],
                            ["当前 / 最近燃料", stats.map(|s| s.fuel_used)],
                            ["该调用内存峰值", stats.map(|s| s.peak_memory_bytes), "B"],
                            ["代码版本", a.code_version],
                            ["状态模式版本", a.schema_version],
                            ["距截止", a.deadline_ms, "ms"]
                        ])
                    ),
                    group(
                        "生命周期与监督关系",
                        json!([
                            ["Trap Exit", rel.trap_exit],
                            ["待处理退出信号", rel.exit_signals],
                            ["监督者 ID", rel.supervisor.map(|s| s.to_string())],
                            ["受监管子项", rel.children.len()],
                            ["Links 数量", rel.links.len()],
                            ["Monitors（监控他人）", rel.monitors_out.len()],
                            ["Monitored By（被监控）", rel.monitored_by.len()]
                        ])
                    )
                ]);
                data["relations"] = json!({
                    "supervisor": rel.supervisor.map(|s| s.to_string()),
                    "links": rel.links.iter().map(|x| x.to_string()).collect::<Vec<_>>(),
                    "monitorsOut": rel.monitors_out.iter().map(|(r, t)| json!([r.to_string(), t.to_string()])).collect::<Vec<_>>(),
                    "monitoredBy": rel.monitored_by.iter().map(|(r, o)| json!([r.to_string(), o.to_string()])).collect::<Vec<_>>(),
                    "children": rel.children.iter().map(|(spec, cur, phase)| json!([spec.to_string(), cur.map(|c| c.to_string()), phase])).collect::<Vec<_>>()
                });
            }
            if includes(State) {
                data["state"] = json!(full
                    .state_preview
                    .into_iter()
                    .map(|(k, v)| json!([k, v]))
                    .collect::<Vec<_>>());
            }
            if includes(Dictionary) {
                data["pdict"] = json!(full
                    .pdict
                    .into_iter()
                    .map(|(k, kl, v, vl)| {
                        let mut kh = hex(&k);
                        if k.len() < kl { kh.push('…'); }
                        let mut vh = hex(&v);
                        if v.len() < vl { vh.push('…'); }
                        json!({
                            "keyHex": kh,
                            "keyText": utf8_preview(&k, kl),
                            "keyLen": kl,
                            "valHex": vh,
                            "valText": utf8_preview(&v, vl),
                            "valLen": vl
                        })
                    })
                    .collect::<Vec<_>>());
            }
            if includes(Messages) {
                data["queue"] = json!(full
                    .queue
                    .into_iter()
                    .map(|(hid, hname, bytes)| json!([hid, hname, bytes]))
                    .collect::<Vec<_>>());
            }
            if includes(Stack) {
                let handler_function = a.handler.as_ref().map(|handler|
                    celc_actor::async_actor::handler_function_name(&full.name, handler));
                data["stackStatus"] = json!({
                    "state": a.status, "handler": a.handler,
                    "actorType": full.name.as_ref(), "depth": a.stack.len()
                });
                // The VM already bounds this snapshot to the innermost 64 frames.
                // A directory page limit would hide the currently waiting call.
                data["rows"] = json!(a
                    .stack
                    .iter()
                    .map(|f| json!({
                        "cells":[f.function,f.file,f.line,f.column,f.waiting_for],
                        "handlerFrame": handler_function.as_deref() == Some(f.function.as_str())
                    }))
                    .collect::<Vec<_>>());
            }
        }
        Some(view @ ("ports" | "sockets")) => {
            let after = cursor(q)?;
            let filter = q["q"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let low = filter.map(|s| s.to_ascii_lowercase());
            let io = available!(h.io());
            let mut groups = vec![transport()];
            if let Some((s, w)) = io {
                groups.push(io_group(&s, w));
            }
            let rows = available!(h.resources(view == "ports", after, PAGE + 1).await);
            let mapped: Vec<(u64, Json)> = rows
                .into_iter()
                .filter_map(|r| match r {
                    ObserverResource::Port {
                        id,
                        owner,
                        protocol,
                        parent,
                    } => {
                        if let Some(q) = &low {
                            let hit = id.to_string().contains(q.as_str())
                                || protocol.to_ascii_lowercase().contains(q.as_str())
                                || owner.is_some_and(|o| o.to_string().contains(q.as_str()));
                            if !hit {
                                return None;
                            }
                        }
                        Some((
                            id,
                            json!({
                                "owner": owner.map(|id| id.to_string()),
                                "cells": [
                                    id.to_string(),
                                    protocol,
                                    owner.map(|id| id.to_string()),
                                    parent.map(|id| id.to_string())
                                ]
                            }),
                        ))
                    }
                    ObserverResource::Socket {
                        id,
                        owner,
                        socket: s,
                    } => {
                        let local_s = s.local.map(|a| a.to_string());
                        let peer_s = s.peer.map(|a| a.to_string());
                        if let Some(q) = &low {
                            let hit = id.to_string().contains(q.as_str())
                                || owner.to_string().contains(q.as_str())
                                || s.protocol.to_ascii_lowercase().contains(q.as_str())
                                || s.kind.to_ascii_lowercase().contains(q.as_str())
                                || local_s
                                    .as_deref()
                                    .is_some_and(|x| x.to_ascii_lowercase().contains(q.as_str()))
                                || peer_s
                                    .as_deref()
                                    .is_some_and(|x| x.to_ascii_lowercase().contains(q.as_str()));
                            if !hit {
                                return None;
                            }
                        }
                        Some((
                            id,
                            json!({
                                "owner": owner.to_string(),
                                "cells": [
                                    id.to_string(),
                                    owner.to_string(),
                                    s.protocol,
                                    s.kind,
                                    local_s,
                                    peer_s,
                                    s.reads,
                                    s.writing,
                                    s.buffered,
                                    s.handshake,
                                    s.local.map(|s| if s.is_ipv4() { "IPv4" } else { "IPv6" }),
                                    s.descriptor.to_string()
                                ]
                            }),
                        ))
                    }
                })
                .collect();
            data = page(mapped);
            data["groups"] = json!(groups);
        }
        Some("trace") => {
            let after = cursor(q)?;
            if q["watch"] == true {
                let actor = if q["actor"].is_null() {
                    None
                } else {
                    Some(ident(q, "actor")?)
                };
                let event_filter = q["event"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let sub = match trace {
                    Some(s) => s,
                    None => trace.insert(available!(h.trace())),
                };
                let (events, lost) =
                    available!(sub.page_filtered(after, actor, event_filter, PAGE + 1));
                data = page(
                    events
                        .into_iter()
                        .map(|e| {
                            (
                                e.seq,
                                json!({
                                    "actor": e.actor.to_string(),
                                    "micros": e.micros,
                                    "cells": [
                                        e.seq.to_string(),
                                        e.micros,
                                        e.actor.to_string(),
                                        e.event,
                                        e.handler
                                    ]
                                }),
                            )
                        })
                        .collect(),
                );
                data["groups"] = json!([group(
                    "追踪会话",
                    json!([
                        ["状态", "采集中"],
                        ["事件筛选", event_filter.unwrap_or("全部")],
                        ["环形缓冲区", 512],
                        ["覆盖或锁竞争丢弃", lost]
                    ])
                )]);
            } else {
                data["groups"] = json!([group(
                    "追踪会话",
                    json!([
                        ["状态", "已停止"],
                        ["事件", "创建、投递、接收、执行完成、失败、调度、退出"]
                    ])
                )]);
            }
        }
        Some("crashdump") => {
            let s = available!(h.summary());
            let (domain, _, _) = available!(h.identity());
            data["statusBar"] = json!({
                "processes": s.actors,
                "tables": s.tables,
                "domain": domain.to_string()
            });
            data["groups"] = json!([group(
                "快照与崩溃转储 · Crash Dump",
                json!([
                    ["当前 VM 域", domain.to_string()],
                    ["进程 PID", std::process::id()],
                    ["活跃 Actor", s.actors],
                    ["共享表", s.tables],
                    ["默认崩溃转储文件", crate::crash_dump::DEFAULT_CRASH_DUMP_PATH],
                    ["CLI 查看命令", "cel crash-dump <FILE>"]
                ])
            )]);
        }
        _ => return Err("Unknown view"),
    }
    Ok(Some(data))
}
