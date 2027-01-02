//! Erlang-on-Cel C1M process syntax lowering:
//! - Unified mailbox `receive ... [after Timeout -> ...] end` (with 3-tier `'infinity'` / `0` / `ms`
//!   lowering, literal `'infinity'` compile-time DCE, and 2-slot `recv_marks` pin detection)
//! - `target ! msg` asynchronous process send operator
//! - `behaviour(gen_server).` compile-time monomorphization & `enum Call { Variant(...) -> ReplyTy }`
use super::*;

pub const PROC_PREFIX: &str = "__cel_proc_";
pub const GS_REPLY_META_PREFIX: &str = "__cel_gs_reply_meta__";

pub const PROC_PID_TYPE: &str = "__cel_proc_Pid";
pub const PROC_MONITOR_REF_TYPE: &str = "__cel_proc_MonitorRef";
pub const PROC_TIMER_REF_TYPE: &str = "__cel_proc_TimerRef";

pub const PROC_SEND_OP: &str = "__cel_proc_send_op";
pub const PROC_SPAWN_FN: &str = "__cel_proc_spawn_fn";
pub const PROC_SPAWN_LINK_FN: &str = "__cel_proc_spawn_link_fn";
pub const PROC_SPAWN_MONITOR_FN: &str = "__cel_proc_spawn_monitor_fn";

pub const PROC_TIMEOUT_MS: &str = "__cel_proc_timeout_ms";
pub const PROC_MARK_REF: &str = "__cel_proc_mark_ref";
pub const PROC_RECV_REWIND: &str = "__cel_proc_recv_rewind";
pub const PROC_RECV_WAIT: &str = "__cel_proc_recv_wait";
pub const PROC_RECV_TRY_PEEK: &str = "__cel_proc_recv_try_peek";
pub const PROC_RECV_TAKE: &str = "__cel_proc_recv_take";
pub const PROC_RECV_WAIT_TAKE: &str = "__cel_proc_recv_wait_take";
pub const PROC_RECV_WAIT_TAKE_OPT: &str = "__cel_proc_recv_wait_take_opt";
pub const PROC_RECV_DROP: &str = "__cel_proc_recv_drop";
pub const PROC_RECV_SKIP: &str = "__cel_proc_recv_skip";

pub const PROC_GS_CALL: &str = "__cel_proc_gs_call";
pub const PROC_GS_CAST: &str = "__cel_proc_gs_cast";
pub const PROC_GS_STAGE_REPLY: &str = "__cel_proc_gs_stage_reply";
pub const PROC_GS_BIND_FROM: &str = "__cel_proc_gs_bind_from";
pub const PROC_GS_REPLY_TO: &str = "__cel_proc_gs_reply_to";
pub const PROC_GS_START: &str = "__cel_proc_gs_start";
pub const PROC_GS_START_MONITOR: &str = "__cel_proc_gs_start_monitor";
pub const PROC_GS_INIT_ACK_OK: &str = "__cel_proc_gs_init_ack_ok";
pub const PROC_GS_INIT_ACK_ERR: &str = "__cel_proc_gs_init_ack_err";
pub const PROC_GS_WAIT_EVENT: &str = "__cel_proc_gs_wait_event";
pub const PROC_GS_TAKE_CALL: &str = "__cel_proc_gs_take_call";
pub const PROC_GS_TAKE_CAST: &str = "__cel_proc_gs_take_cast";
pub const PROC_GS_TAKE_EXIT: &str = "__cel_proc_gs_take_exit";
pub const PROC_GS_TAKE_DOWN: &str = "__cel_proc_gs_take_down";
pub const PROC_GS_TAKE_INFO_TERM: &str = "__cel_proc_gs_take_info_term";
pub const PROC_GS_TAKE_INFO_TYPED: &str = "__cel_proc_gs_take_info_typed";
pub const PROC_GS_DISCARD_FRONT: &str = "__cel_proc_gs_discard_front";
pub const PROC_GS_COMMIT_REPLY: &str = "__cel_proc_gs_commit_reply";
pub const PROC_GS_IS_PARENT: &str = "__cel_proc_gs_is_parent";

pub const PROC_SELF: &str = "__cel_proc_self";
pub const PROC_LINK: &str = "__cel_proc_link";
pub const PROC_UNLINK: &str = "__cel_proc_unlink";
pub const PROC_TRAP_EXIT: &str = "__cel_proc_trap_exit";
pub const PROC_EXIT_SIGNAL: &str = "__cel_proc_exit_signal";
pub const PROC_EXIT_SELF: &str = "__cel_proc_exit_self";
pub const PROC_MONITOR: &str = "__cel_proc_monitor";
pub const PROC_DEMONITOR: &str = "__cel_proc_demonitor";
pub const PROC_REGISTER: &str = "__cel_proc_register";
pub const PROC_UNREGISTER: &str = "__cel_proc_unregister";
pub const PROC_WHEREIS: &str = "__cel_proc_whereis";
pub const PROC_IS_ALIVE: &str = "__cel_proc_is_alive";
pub const PROC_HIBERNATE: &str = "__cel_proc_hibernate";
pub const PROC_INFO: &str = "__cel_proc_info";
pub const PROC_MAKE_REF: &str = "__cel_proc_make_ref";
pub const PROC_PID_TO_U64: &str = "__cel_proc_pid_to_u64";
pub const PROC_U64_TO_PID: &str = "__cel_proc_u64_to_pid";
pub const PROC_SEND_AFTER: &str = "__cel_proc_send_after";
pub const PROC_CANCEL_TIMER: &str = "__cel_proc_cancel_timer";
pub const PROC_READ_TIMER: &str = "__cel_proc_read_timer";
pub const PROC_TREF_TO_U64: &str = "__cel_proc_tref_to_u64";
pub const PROC_U64_TO_TREF: &str = "__cel_proc_u64_to_tref";

pub const PROC_TCP_LISTEN: &str = "__cel_proc_tcp_listen";
pub const PROC_TCP_CONNECT: &str = "__cel_proc_tcp_connect";
pub const PROC_TCP_ACCEPT: &str = "__cel_proc_tcp_accept";
pub const PROC_TCP_READ: &str = "__cel_proc_tcp_read";
pub const PROC_TCP_READ_EXACT: &str = "__cel_proc_tcp_read_exact";
pub const PROC_TCP_READ_PACKET: &str = "__cel_proc_tcp_read_packet";
pub const PROC_TCP_WRITE: &str = "__cel_proc_tcp_write";
pub const PROC_TCP_WRITE_PACKET: &str = "__cel_proc_tcp_write_packet";
pub const PROC_TCP_CLOSE: &str = "__cel_proc_tcp_close";
pub const PROC_TCP_LOCAL_ADDR: &str = "__cel_proc_tcp_local_addr";
pub const PROC_TCP_PEER_ADDR: &str = "__cel_proc_tcp_peer_addr";
pub const PROC_TCP_NODELAY: &str = "__cel_proc_tcp_nodelay";
pub const PROC_TCP_SET_NODELAY: &str = "__cel_proc_tcp_set_nodelay";
pub const PROC_TCP_SET_ACTIVE: &str = "__cel_proc_tcp_set_active";
pub const PROC_TCP_CONTROLLING_PROCESS: &str = "__cel_proc_tcp_controlling_process";
pub const PROC_TCP_WRITE_VECTORED: &str = "__cel_proc_tcp_write_vectored";
pub const PROC_TCP_LINGER_CLOSE: &str = "__cel_proc_tcp_linger_close";
pub const PROC_TLS_LISTEN: &str = "__cel_proc_tls_listen";
pub const PROC_TLS_CONNECT: &str = "__cel_proc_tls_connect";
pub const PROC_TLS_UPGRADE_CLIENT: &str = "__cel_proc_tls_upgrade_client";
pub const PROC_TLS_HANDSHAKE: &str = "__cel_proc_tls_handshake";
pub const PROC_TLS_ALPN_PROTOCOL: &str = "__cel_proc_tls_alpn_protocol";
pub const PROC_DNS_RESOLVE: &str = "__cel_proc_dns_resolve";
pub const PROC_H3_LISTEN: &str = "__cel_proc_h3_listen";
pub const PROC_H3_LOCAL_ADDR: &str = "__cel_proc_h3_local_addr";
pub const PROC_H3_PEER_ADDR: &str = "__cel_proc_h3_peer_addr";
pub const PROC_H3_CONTROLLING_PROCESS: &str = "__cel_proc_h3_controlling_process";
pub const PROC_H3_CLOSE: &str = "__cel_proc_h3_close";
pub const PROC_H3_CONNECT: &str = "__cel_proc_h3_connect";
pub const PROC_H3_ACCEPT: &str = "__cel_proc_h3_accept";
pub const PROC_H3_ACCEPT_REQUEST: &str = "__cel_proc_h3_accept_request";
pub const PROC_H3_READ_REQUEST: &str = "__cel_proc_h3_read_request";
pub const PROC_H3_RESPOND: &str = "__cel_proc_h3_respond";
pub const PROC_H3_REQUEST: &str = "__cel_proc_h3_request";
pub const PROC_UDP_OPEN: &str = "__cel_proc_udp_open";
pub const PROC_UDP_LOCAL_ADDR: &str = "__cel_proc_udp_local_addr";
pub const PROC_UDP_SEND: &str = "__cel_proc_udp_send";
pub const PROC_UDP_RECV: &str = "__cel_proc_udp_recv";
pub const PROC_UDP_CLOSE: &str = "__cel_proc_udp_close";
pub const PROC_FS_WATCH_OPEN: &str = "__cel_proc_fs_watch_open";
pub const PROC_FS_WATCH_SET_FILTER: &str = "__cel_proc_fs_watch_set_filter";
pub const PROC_FS_WATCH_WATCH: &str = "__cel_proc_fs_watch_watch";
pub const PROC_FS_WATCH_UNWATCH: &str = "__cel_proc_fs_watch_unwatch";
pub const PROC_FS_WATCH_RECV: &str = "__cel_proc_fs_watch_recv";
pub const PROC_FS_WATCH_BACKEND: &str = "__cel_proc_fs_watch_backend";
pub const PROC_FS_WATCH_PLATFORM_INFO: &str = "__cel_proc_fs_watch_platform_info";
pub const PROC_FS_WATCH_WATCHED_COUNT: &str = "__cel_proc_fs_watch_watched_count";
pub const PROC_FS_WATCH_INJECT_OVERFLOW: &str = "__cel_proc_fs_watch_inject_overflow";
pub const PROC_FS_WATCH_CLOSE: &str = "__cel_proc_fs_watch_close";

pub fn is_proc_intrinsic(name: &str) -> bool {
    name.starts_with(PROC_PREFIX)
}

pub fn is_gs_reply_meta(name: &str) -> bool {
    name.starts_with(GS_REPLY_META_PREFIX) || name.contains(GS_REPLY_META_PREFIX)
}

pub fn is_gs_internal_fn(name: &str) -> bool {
    matches!(name, "__cel_gs_loop" | "__cel_gs_entry") || is_gs_reply_meta(name)
}

/// Disambiguate legacy `receive <ref> [, <selector>] of ... end` from unified
/// Erlang process mailbox `receive Pattern [when Guard] -> Body; ... [after ...] end`.
///
/// `tokens` begins immediately after the `receive` token.
pub fn is_legacy_ref_receive(tokens: &[Token]) -> bool {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match &tok.kind {
            Kind::Symbol("(" | "[" | "{" | "#{" | "<<") => depth += 1,
            Kind::Keyword("case" | "if" | "begin" | "fn") => depth += 1,
            Kind::Ident(name) if name == "receive" => {
                if !matches!(tokens.get(idx + 1).map(|t| &t.kind), Some(Kind::Symbol("("))) {
                    depth += 1;
                }
            }
            Kind::Ident(name) if name == "try" => {
                if !matches!(tokens.get(idx + 1).map(|t| &t.kind), Some(Kind::Symbol("(" | ":" | "::"))) {
                    depth += 1;
                }
            }
            Kind::Symbol(")" | "]" | "}" | ">>") | Kind::Keyword("end") => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Kind::Keyword("of") if depth == 0 => return true,
            Kind::Ident(name) if depth == 0 && name == "of" => return true,
            Kind::Symbol("->" | ";") if depth == 0 => return false,
            Kind::Ident(name) if depth == 0 && name == "after" => return false,
            Kind::Eof => return false,
            _ => {}
        }
    }
    false
}

fn is_literal_infinity(expr: &Expr) -> bool {
    match expr {
        Expr::Atom(s) => s == "infinity",
        Expr::Group(inner) => is_literal_infinity(inner),
        _ => false,
    }
}

fn mk_call(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr::Call {
        callee: Box::new(Expr::Variable(name.into())),
        arguments,
    }
}

fn mk_ty(name: &str) -> Type {
    Type {
        name: name.into(),
        arguments: Vec::new(),
    }
}

struct MailboxArm {
    pattern: list_patterns::CasePattern,
    alias: Option<String>,
    explicit_ty: Option<Type>,
    guard: Option<Expr>,
    body: Vec<Statement>,
}

fn expr_mentions_ident(expr: &Expr, target: &str) -> bool {
    match expr {
        Expr::Variable(v) => v == target,
        Expr::Group(inner)
        | Expr::Unary { operand: inner, .. }
        | Expr::Field { base: inner, .. }
        | Expr::Typed { expression: inner, .. } => expr_mentions_ident(inner, target),
        Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
            expr_mentions_ident(left, target) || expr_mentions_ident(right, target)
        }
        Expr::Slice { base, start, end } => {
            expr_mentions_ident(base, target)
                || start.as_deref().is_some_and(|e| expr_mentions_ident(e, target))
                || end.as_deref().is_some_and(|e| expr_mentions_ident(e, target))
        }
        Expr::Call { callee, arguments } => {
            expr_mentions_ident(callee, target)
                || arguments.iter().any(|a| expr_mentions_ident(a, target))
        }
        Expr::Record { fields, .. } => fields.iter().any(|(_, v)| expr_mentions_ident(v, target)),
        Expr::Array(items) => items.iter().any(|e| expr_mentions_ident(e, target)),
        Expr::MapLiteral(entries) => entries
            .iter()
            .any(|(k, v)| expr_mentions_ident(k, target) || expr_mentions_ident(v, target)),
        Expr::Case { scrutinee, arms } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| stmts_mention_ident(&a.body, target))
        }
        Expr::Try(t) => {
            stmts_mention_ident(&t.body, target)
                || t.of_matcher
                    .as_ref()
                    .is_some_and(|(s, e)| s != target && expr_mentions_ident(e, target))
                || t.catch_matcher
                    .as_ref()
                    .is_some_and(|(s, _, e)| s != target && expr_mentions_ident(e, target))
                || stmts_mention_ident(&t.after_body, target)
        }
        Expr::BinaryLiteral(items) => items.iter().any(|e| expr_mentions_ident(e, target)),
        Expr::Comprehension { .. } => crate::comprehension::children(expr)
            .into_iter()
            .any(|c| expr_mentions_ident(c, target)),
        _ => false,
    }
}

fn stmts_mention_ident(stmts: &[Statement], target: &str) -> bool {
    for st in stmts {
        let hit = match st {
            Statement::Let { name, value, .. } => {
                if expr_mentions_ident(value, target) {
                    return true;
                }
                if name == target {
                    return false;
                }
                false
            }
            Statement::Expr(e) | Statement::Return(Some(e)) => expr_mentions_ident(e, target),
            Statement::Block(inner) => stmts_mention_ident(inner, target),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                expr_mentions_ident(condition, target)
                    || stmts_mention_ident(then_body, target)
                    || stmts_mention_ident(else_body, target)
            }
            Statement::While { condition, body }
            | Statement::For {
                iterable: condition,
                body,
                ..
            } => expr_mentions_ident(condition, target) || stmts_mention_ident(body, target),
            Statement::Match { scrutinee, arms } => {
                expr_mentions_ident(scrutinee, target)
                    || arms.iter().any(|a| stmts_mention_ident(&a.body, target))
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => false,
        };
        if hit {
            return true;
        }
    }
    false
}

impl MailboxArm {
    fn is_wildcard_discard(&self) -> bool {
        if self.explicit_ty.is_some()
            || !matches!(
                self.pattern,
                list_patterns::CasePattern::Ordinary(Pattern::Wildcard)
            )
        {
            return false;
        }
        match &self.alias {
            None => true,
            Some(name) => {
                name.starts_with('_')
                    && !self
                        .guard
                        .as_ref()
                        .is_some_and(|g| expr_mentions_ident(g, name))
                    && !stmts_mention_ident(&self.body, name)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CallReplyVariantMeta {
    pub enum_name: String,
    pub variant_index: usize,
    pub variant_name: String,
    pub reply_ty: Type,
}

impl Parser<'_> {
    pub(super) fn starts_behaviour_directive(&self) -> bool {
        matches!(
            (&self.current().kind, self.tokens.get(self.pos + 1).map(|t| &t.kind)),
            (Kind::Ident(kw), Some(Kind::Symbol("("))) if kw == "behaviour" || kw == "behavior"
        )
    }

    pub(super) fn parse_behaviour_directive(&mut self) -> Result<String, Diagnostic> {
        let span = self.current().span.clone();
        self.advance(); // consume `behaviour` / `behavior`
        self.expect("(")?;
        let name = match &self.current().kind {
            Kind::Ident(s) | Kind::Atom(s) => {
                let s = s.clone();
                self.advance();
                s
            }
            _ => return self.fail("expected behaviour name inside behaviour(...)"),
        };
        self.expect(")")?;
        self.expect_decl_period("behaviour(...) declaration")?;
        if name != "gen_server" {
            return Err(Diagnostic {
                span,
                message: format!("unsupported behaviour `{name}`; supported behaviours: gen_server"),
            });
        }
        Ok(name)
    }

    pub(super) fn mailbox_receive_expression(&mut self) -> Result<Expr, Diagnostic> {
        let id = self.binding_id();
        self.expect("receive")?;

        let mut arms: Vec<MailboxArm> = Vec::new();
        if !self.at("after") && !self.at("end") {
            loop {
                let (pattern, alias) = self.mailbox_receive_pattern()?;
                let explicit_ty = if self.eat(":") {
                    Some(self.ty()?)
                } else {
                    None
                };
                let guard = if self.eat("when") {
                    Some(self.expression(0)?)
                } else {
                    None
                };
                self.expect("->")?;
                let body = self.branch_body(false)?;
                arms.push(MailboxArm {
                    pattern,
                    alias,
                    explicit_ty,
                    guard,
                    body,
                });
                self.eat_migrated_trailing_semi_before("after");
                self.eat_migrated_trailing_semi_before("end");
                if self.at("after") || self.at("end") {
                    break;
                }
                if !self.eat(";") {
                    return self.fail("expected ';', 'after', or 'end' following receive branch");
                }
                if self.at("after") {
                    return self.fail("unexpected trailing ';' before 'after'");
                }
                if self.at("end") {
                    return self.fail("unexpected trailing ';' before 'end'");
                }
            }
        }

        let raw_after = if self.eat("after") {
            let timeout_expr = self.expression(0)?;
            self.expect("->")?;
            let timeout_body = self.branch_body(false)?;
            self.eat_migrated_trailing_semi_before("end");
            if self.at(";") {
                return self.fail("unexpected trailing ';' before 'end'");
            }
            Some((timeout_expr, timeout_body))
        } else {
            None
        };
        self.expect("end")?;

        if arms.is_empty() && raw_after.is_none() {
            return self.fail("receive requires at least one pattern branch or an after clause");
        }

        // §2.1 3-tier contract:
        // - No `after` OR literal `after 'infinity' -> ...`: fold timeout to `u64::MAX` and
        //   perform compile-time dead-code elimination (DCE) of `TimeoutBody`.
        let (timeout_expr, active_timeout_body) = match raw_after {
            None => (Expr::UnsignedInteger(u64::MAX), None),
            Some((t_expr, _dead_body)) if is_literal_infinity(&t_expr) => {
                if arms.is_empty() {
                    return self.fail(
                        "receive with only `after 'infinity'` and no message arms would hang forever",
                    );
                }
                (Expr::UnsignedInteger(u64::MAX), None)
            }
            Some((t_expr, tbody)) => (mk_call(PROC_TIMEOUT_MS, vec![t_expr]), Some(tbody)),
        };

        // §4.4 2-slot `recv_marks` bookmark detection: if all arms pin a common variable
        // (e.g. `receive {^req_ref, reply} -> ...`), pass `PROC_MARK_REF(req_ref)` so `Ref`
        // lookups jump in O(1) directly to the post-`make_ref()` node in the mailbox.
        let mark_expr = if !arms.is_empty() {
            let first_pins = arms[0].pattern.collect_pinned_names();
            let common_pin = first_pins.into_iter().find(|cand| {
                arms.iter()
                    .skip(1)
                    .all(|a| a.pattern.collect_pinned_names().contains(cand))
            });
            match common_pin {
                Some(var_name) => mk_call(PROC_MARK_REF, vec![Expr::Variable(var_name)]),
                None => Expr::UnsignedInteger(0),
            }
        } else {
            Expr::UnsignedInteger(0)
        };

        let timeout_var = format!("{PROC_PREFIX}recv_t_{id}");
        let chosen_var = format!("{PROC_PREFIX}recv_c_{id}");
        let tag_var = format!("{PROC_PREFIX}recv_tag_{id}");
        let sentinel = u64::MAX;

        let mut stmts: Vec<Statement> = Vec::new();
        stmts.push(Statement::Let {
            name: timeout_var.clone(),
            ty: Some(mk_ty("u64")),
            value: timeout_expr,
        });
        stmts.push(Statement::Expr(mk_call(PROC_RECV_REWIND, vec![mark_expr])));
        stmts.push(Statement::Let {
            name: chosen_var.clone(),
            ty: Some(mk_ty("u64")),
            value: Expr::UnsignedInteger(sentinel),
        });

        let mut loop_body: Vec<Statement> = Vec::new();
        loop_body.push(Statement::Let {
            name: tag_var.clone(),
            ty: Some(mk_ty("u64")),
            value: mk_call(PROC_RECV_WAIT, vec![Expr::Variable(timeout_var)]),
        });

        if active_timeout_body.is_some() {
            loop_body.push(Statement::If {
                condition: Expr::Binary {
                    operator: "==".into(),
                    left: Box::new(Expr::Variable(tag_var.clone())),
                    right: Box::new(Expr::UnsignedInteger(0)),
                },
                then_body: vec![Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(chosen_var.clone())),
                    right: Box::new(Expr::UnsignedInteger(0)),
                })],
                else_body: Vec::new(),
            });
        }

        // Build per-arm candidate inspection inside the scanner loop AND post-loop body arms.
        // Keeping user `Body_i` outside the `while` loop guarantees:
        // 1. Arbitrary return types `R` (including `void` and non-Copy types) work directly.
        // 2. `return`, `break`, `continue`, and `?` inside `Body_i` target the user's enclosing scope.
        // 3. `celc-ownership` never flags tail-state moves inside `Body_i` as multi-iteration loop moves.
        let mut post_arms: Vec<MatchArm> = Vec::with_capacity(arms.len() + 1);
        let total_post_options = arms.len() + usize::from(active_timeout_body.is_some());

        for (idx, arm) in arms.into_iter().enumerate() {
            let arm_code = (idx + 1) as u64;
            let arm_uid = format!("{id}_{idx}");
            let still_unmatched = Expr::Binary {
                operator: "==".into(),
                left: Box::new(Expr::Variable(chosen_var.clone())),
                right: Box::new(Expr::UnsignedInteger(sentinel)),
            };
            let set_chosen = Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(chosen_var.clone())),
                right: Box::new(Expr::UnsignedInteger(arm_code)),
            });

            let is_last_post = active_timeout_body.is_none() && idx + 1 == total_post_options;
            let post_pat = if is_last_post {
                Pattern::Wildcard
            } else {
                Pattern::UnsignedInteger(arm_code)
            };

            if arm.is_wildcard_discard() {
                let choose_stmts = match arm.guard {
                    None => vec![set_chosen],
                    Some(g) => vec![Statement::If {
                        condition: g,
                        then_body: vec![set_chosen],
                        else_body: Vec::new(),
                    }],
                };
                loop_body.push(Statement::If {
                    condition: still_unmatched,
                    then_body: choose_stmts,
                    else_body: Vec::new(),
                });
                let mut exec_body = vec![Statement::Expr(mk_call(PROC_RECV_DROP, Vec::new()))];
                exec_body.extend(arm.body);
                post_arms.push(MatchArm {
                    pattern: post_pat,
                    body: exec_body,
                });
                continue;
            }

            let cand_var = format!("{PROC_PREFIX}recv_cand_{arm_uid}");
            let msg_var = format!("{PROC_PREFIX}recv_msg_{arm_uid}");
            let arm_key_expr = Expr::String(arm_uid.clone());

            // Scanner test arm: evaluates pattern + guard on `cand_var` -> `bool`.
            let mut test_case_arm = list_patterns::CaseArm {
                pattern: arm.pattern.clone(),
                guard: arm.guard,
                body: vec![Statement::Expr(Expr::Boolean(true))],
            };
            if let Some(alias_name) = &arm.alias {
                if let Some(g) = test_case_arm.guard.take() {
                    test_case_arm.guard = Some(Self::wrap_expr_block(vec![
                        Statement::Let {
                            name: alias_name.clone(),
                            ty: None,
                            value: mk_call("clone", vec![Expr::Variable(cand_var.clone())]),
                        },
                        Statement::Expr(g),
                    ]));
                }
            }
            let test_arms = if test_case_arm.is_exhaustive_single() {
                vec![test_case_arm]
            } else {
                vec![
                    test_case_arm,
                    list_patterns::CaseArm {
                        pattern: list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
                        guard: None,
                        body: vec![Statement::Expr(Expr::Boolean(false))],
                    },
                ]
            };
            let test_id = format!("{arm_uid}_t");
            let test_expr =
                self.lower_list_case(Expr::Variable(cand_var.clone()), test_arms, &test_id)?;

            let peek_call = mk_call(
                PROC_RECV_TRY_PEEK,
                vec![Expr::Variable(tag_var.clone()), arm_key_expr.clone()],
            );
            let peek_match = Statement::Match {
                scrutinee: peek_call,
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: "Some".into(),
                            binding: Some(cand_var),
                        },
                        body: vec![Statement::If {
                            condition: test_expr,
                            then_body: vec![set_chosen],
                            else_body: Vec::new(),
                        }],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: "None".into(),
                            binding: None,
                        },
                        body: Vec::new(),
                    },
                ],
            };
            loop_body.push(Statement::If {
                condition: still_unmatched,
                then_body: vec![peek_match],
                else_body: Vec::new(),
            });

            // Post-loop execution arm: takes matched envelope in O(1), binds pattern variables, runs `arm.body`.
            let mut exec_stmts: Vec<Statement> = Vec::new();
            exec_stmts.push(Statement::Let {
                name: msg_var.clone(),
                ty: arm.explicit_ty,
                value: mk_call(PROC_RECV_TAKE, vec![arm_key_expr]),
            });

            if matches!(
                arm.pattern,
                list_patterns::CasePattern::Ordinary(Pattern::Wildcard)
            ) {
                if let Some(alias_name) = arm.alias {
                    exec_stmts.push(Statement::Let {
                        name: alias_name,
                        ty: None,
                        value: Expr::Variable(msg_var),
                    });
                }
                exec_stmts.extend(arm.body);
            } else {
                if let Some(alias_name) = arm.alias {
                    exec_stmts.push(Statement::Let {
                        name: alias_name,
                        ty: None,
                        value: mk_call("clone", vec![Expr::Variable(msg_var.clone())]),
                    });
                }
                let exec_case_arm = list_patterns::CaseArm {
                    pattern: arm.pattern,
                    guard: None,
                    body: arm.body,
                };
                // Include a synthetic unreachable fallback arm when `arm.pattern` is refutable so
                // `lower_list_case` never rejects a refutable single-arm extraction (the `while`
                // scanner already proved `arm.pattern` matched this exact envelope).
                let exec_arms = vec![exec_case_arm];
                let bind_expr = self.lower_single_verified_arm(
                    Expr::Variable(msg_var),
                    exec_arms,
                    &format!("{arm_uid}_x"),
                )?;
                exec_stmts.push(Statement::Expr(bind_expr));
            }

            post_arms.push(MatchArm {
                pattern: post_pat,
                body: exec_stmts,
            });
        }

        loop_body.push(Statement::If {
            condition: Expr::Binary {
                operator: "==".into(),
                left: Box::new(Expr::Variable(chosen_var.clone())),
                right: Box::new(Expr::UnsignedInteger(sentinel)),
            },
            then_body: vec![Statement::Expr(mk_call(PROC_RECV_SKIP, Vec::new()))],
            else_body: Vec::new(),
        });

        stmts.push(Statement::While {
            condition: Expr::Binary {
                operator: "==".into(),
                left: Box::new(Expr::Variable(chosen_var.clone())),
                right: Box::new(Expr::UnsignedInteger(sentinel)),
            },
            body: loop_body,
        });

        if let Some(tbody) = active_timeout_body {
            post_arms.push(MatchArm {
                pattern: Pattern::Wildcard,
                body: tbody,
            });
        }

        stmts.push(Statement::Expr(Expr::Case {
            scrutinee: Box::new(Expr::Variable(chosen_var)),
            arms: post_arms,
        }));

        Ok(Self::wrap_expr_block(stmts))
    }

    pub(super) fn mailbox_receive_pattern(
        &mut self,
    ) -> Result<(list_patterns::CasePattern, Option<String>), Diagnostic> {
        if matches!(
            (&self.current().kind, self.tokens.get(self.pos + 1).map(|t| &t.kind)),
            (Kind::Ident(_), Some(Kind::Symbol("@")))
        ) {
            let alias = self.binding_name()?;
            self.expect("@")?;
            return Ok((self.case_pattern()?, Some(alias)));
        }
        if matches!(&self.current().kind, Kind::Ident(name)
            if name != "_" && name != "true" && name != "false" && !self.constants.contains_key(name))
            && !self.starts_variant_pattern()
            && !self.starts_member_pattern()
        {
            return Ok((
                list_patterns::CasePattern::Ordinary(Pattern::Wildcard),
                Some(self.binding_name()?),
            ));
        }
        Ok((self.case_pattern()?, None))
    }

    /// Lower a single already-matched `receive` extraction arm into direct pattern bindings + body,
    /// without requiring a user fallback arm for arbitrary return types `R` (including `void`).
    fn lower_single_verified_arm(
        &self,
        scrutinee: Expr,
        mut arms: Vec<list_patterns::CaseArm>,
        id: &str,
    ) -> Result<Expr, Diagnostic> {
        let arm = arms.pop().expect("verified arm");
        let bindings_stmts = self.extract_verified_pattern_bindings(scrutinee, arm.pattern, id)?;
        let mut combined = bindings_stmts;
        combined.extend(arm.body);
        Ok(Self::wrap_expr_block(combined))
    }

    /// Synthesize metadata witnesses for `enum Call { Variant(...) -> ReplyTy }` and
    /// compile-time monomorphized entry/loop/starters for `behaviour(gen_server).`.
    pub(super) fn synthesize_proc_declarations(
        &mut self,
        module: Option<&str>,
        imports: &mut Vec<String>,
        items: &mut Vec<Item>,
        types: &[TypeDecl],
        behaviours: &[String],
    ) -> Result<(), Diagnostic> {
        // 1. Emit `GS_REPLY_META_PREFIX` witness functions for any enum variants with `-> ReplyTy`.
        let metas = std::mem::take(&mut self.call_reply_variants);
        for meta in metas {
            let fn_name = format!(
                "{GS_REPLY_META_PREFIX}{}__v{}__{}",
                meta.enum_name, meta.variant_index, meta.variant_name
            );
            items.push(Item::Function(Function {
                name: fn_name,
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: false,
                public: true,
                message_id: None,
                params: vec![
                    Parameter {
                        name: "_enum_witness".into(),
                        ty: mk_ty(&meta.enum_name),
                    },
                    Parameter {
                        name: meta.variant_name,
                        ty: meta.reply_ty.clone(),
                    },
                ],
                output: Some(meta.reply_ty),
                body: vec![Statement::Return(Some(Expr::Variable(
                    "_enum_witness".into(),
                )))],
            }));
            // Keep witness body returning parameter 1 so HIR validates `ReplyTy` cleanly:
            if let Some(Item::Function(last)) = items.last_mut() {
                let p1 = last.params[1].name.clone();
                last.body = vec![Statement::Return(Some(Expr::Variable(p1)))];
            }
        }

        if !behaviours.iter().any(|b| b == "gen_server") {
            return Ok(());
        }

        // 2. Auto-import `process` and `gen_server` if not already imported.
        let is_std_self = matches!(module, Some("process" | "gen_server"));
        if !is_std_self {
            if !imports.iter().any(|m| m == "process" || m == "std.process") {
                imports.push("process".into());
            }
            if !imports
                .iter()
                .any(|m| m == "gen_server" || m == "std.gen_server")
            {
                imports.push("gen_server".into());
            }
        }

        let Some(init_fn) = items
            .iter()
            .find_map(|item| match item {
                Item::Function(f) if f.name == "init" => Some(f.clone()),
                _ => None,
            })
        else {
            return self.fail("behaviour(gen_server) requires an `init(...)` callback function");
        };

        let state_ty = init_fn
            .output
            .as_ref()
            .and_then(|out| out.arguments.first().cloned())
            .or_else(|| {
                types.iter().find_map(|td| match td {
                    TypeDecl::Struct(s) if s.name == "State" => Some(mk_ty("State")),
                    TypeDecl::Enum(e) if e.name == "State" => Some(mk_ty("State")),
                    _ => None,
                })
            })
            .ok_or_else(|| Diagnostic {
                span: 0..0,
                message: "behaviour(gen_server) `init` must return `gen_server::Init<State>`"
                    .into(),
            })?;

        let find_fn = |target: &str| {
            items.iter().find_map(|item| match item {
                Item::Function(f) if f.name == target => Some(f.clone()),
                _ => None,
            })
        };

        let continue_fn = find_fn("handle_continue");
        let call_fn = find_fn("handle_call");
        let cast_fn = find_fn("handle_cast");
        let info_fn = find_fn("handle_info");
        let terminate_fn = find_fn("terminate");

        let gs_mod = if imports.iter().any(|m| m == "std.gen_server") {
            "std_gen_server"
        } else {
            "gen_server"
        };
        let gs_type = |short: &str, args: Vec<Type>| Type {
            name: format!("{gs_mod}::{short}"),
            arguments: args,
        };
        let gs_var = |short: &str| format!("{gs_mod}::{short}");

        // Helper to apply a `CastResult<State>` (`state`, `action`) inside `__cel_gs_loop`.
        let build_apply_action = |res_var: &str,
                                  state_var: &str,
                                  timeout_var: &str,
                                  cont_pending_var: &str,
                                  cont_tag_var: &str,
                                  running_var: &str|
         -> Vec<Statement> {
            let mut out = Vec::new();
            out.push(Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(state_var.into())),
                right: Box::new(Expr::Field {
                    base: Box::new(Expr::Variable(res_var.into())),
                    name: "state".into(),
                }),
            }));
            let act_expr = Expr::Field {
                base: Box::new(Expr::Variable(res_var.into())),
                name: "action".into(),
            };
            let stop_reason_var = format!("{res_var}_stop_r");
            let mut stop_body = Vec::new();
            if terminate_fn.is_some() {
                stop_body.push(Statement::Expr(mk_call(
                    "terminate",
                    vec![
                        Expr::Variable(stop_reason_var.clone()),
                        Expr::Variable(state_var.into()),
                    ],
                )));
            }
            stop_body.push(Statement::Expr(mk_call(
                PROC_EXIT_SELF,
                vec![Expr::Variable(stop_reason_var.clone())],
            )));
            stop_body.push(Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(running_var.into())),
                right: Box::new(Expr::Boolean(false)),
            }));

            let t_bind = format!("{res_var}_t");
            let c_bind = format!("{res_var}_c");
            out.push(Statement::Match {
                scrutinee: act_expr,
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::KeepInfinite", gs_var("NextAction")),
                            binding: None,
                        },
                        body: vec![Statement::Expr(Expr::Binary {
                            operator: "=".into(),
                            left: Box::new(Expr::Variable(timeout_var.into())),
                            right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                        })],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Timeout", gs_var("NextAction")),
                            binding: Some(t_bind.clone()),
                        },
                        body: vec![Statement::Expr(Expr::Binary {
                            operator: "=".into(),
                            left: Box::new(Expr::Variable(timeout_var.into())),
                            right: Box::new(Expr::Variable(t_bind)),
                        })],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Continue", gs_var("NextAction")),
                            binding: Some(c_bind.clone()),
                        },
                        body: vec![
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(cont_tag_var.into())),
                                right: Box::new(Expr::Variable(c_bind)),
                            }),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(cont_pending_var.into())),
                                right: Box::new(Expr::Boolean(true)),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Hibernate", gs_var("NextAction")),
                            binding: None,
                        },
                        body: vec![
                            Statement::Expr(mk_call(PROC_HIBERNATE, Vec::new())),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(timeout_var.into())),
                                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Stop", gs_var("NextAction")),
                            binding: Some(stop_reason_var),
                        },
                        body: stop_body,
                    },
                ],
            });
            out
        };

        // 3. Build `__cel_gs_loop(init_state: State, init_timeout: u64, init_has_cont: bool, init_cont: atom)`.
        let s_var = "__cel_gs_s";
        let t_var = "__cel_gs_t";
        let has_c_var = "__cel_gs_has_c";
        let c_tag_var = "__cel_gs_c_tag";
        let run_var = "__cel_gs_run";

        let mut loop_inner: Vec<Statement> = Vec::new();

        // Priority 1: `handle_continue` runs BEFORE popping any mailbox envelope!
        let mut cont_branch: Vec<Statement> = vec![Statement::Expr(Expr::Binary {
            operator: "=".into(),
            left: Box::new(Expr::Variable(has_c_var.into())),
            right: Box::new(Expr::Boolean(false)),
        })];
        if continue_fn.is_some() {
            cont_branch.push(Statement::Let {
                name: "__cel_gs_cres".into(),
                ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                value: mk_call(
                    "handle_continue",
                    vec![
                        Expr::Variable(c_tag_var.into()),
                        Expr::Variable(s_var.into()),
                    ],
                ),
            });
            cont_branch.extend(build_apply_action(
                "__cel_gs_cres",
                s_var,
                t_var,
                has_c_var,
                c_tag_var,
                run_var,
            ));
        }

        // Priority 2: Wait for next envelope / timeout event.
        let mut ev_arms: Vec<MatchArm> = Vec::new();

        // Event 0: GenCall
        if let Some(cf) = &call_fn {
            let call_req_ty = cf
                .params
                .first()
                .map(|p| p.ty.clone())
                .unwrap_or_else(|| mk_ty("u64"));
            let from_any_ty = gs_type("FromAny", Vec::new());
            let pair_ty = Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![call_req_ty.clone(), from_any_ty.clone()],
            };
            let mut call_body = vec![
                Statement::Let {
                    name: "__cel_gs_call_pair".into(),
                    ty: Some(pair_ty),
                    value: mk_call(PROC_GS_TAKE_CALL, Vec::new()),
                },
                Statement::Let {
                    name: "__cel_gs_req".into(),
                    ty: Some(call_req_ty),
                    value: Expr::Field {
                        base: Box::new(Expr::Variable("__cel_gs_call_pair".into())),
                        name: tuple_field(2, 0),
                    },
                },
                Statement::Let {
                    name: "__cel_gs_from".into(),
                    ty: Some(from_any_ty),
                    value: Expr::Field {
                        base: Box::new(Expr::Variable("__cel_gs_call_pair".into())),
                        name: tuple_field(2, 1),
                    },
                },
                Statement::Let {
                    name: "__cel_gs_kres".into(),
                    ty: Some(gs_type("CallResult", vec![state_ty.clone()])),
                    value: mk_call(
                        "handle_call",
                        vec![
                            Expr::Variable("__cel_gs_req".into()),
                            Expr::Variable("__cel_gs_from".into()),
                            Expr::Variable(s_var.into()),
                        ],
                    ),
                },
                Statement::Expr(Expr::Binary {
                    operator: "=".into(),
                    left: Box::new(Expr::Variable(s_var.into())),
                    right: Box::new(Expr::Field {
                        base: Box::new(Expr::Variable("__cel_gs_kres".into())),
                        name: "state".into(),
                    }),
                }),
            ];
            // On StopReply, run `terminate` FIRST, then commit reply, then exit!
            let call_stop_r = "__cel_gs_kstop_r";
            let mut call_stop_body = Vec::new();
            if terminate_fn.is_some() {
                call_stop_body.push(Statement::Expr(mk_call(
                    "terminate",
                    vec![
                        Expr::Variable(call_stop_r.into()),
                        Expr::Variable(s_var.into()),
                    ],
                )));
            }
            call_stop_body.push(Statement::If {
                condition: Expr::Field {
                    base: Box::new(Expr::Variable("__cel_gs_kres".into())),
                    name: "replied".into(),
                },
                then_body: vec![Statement::Expr(mk_call(PROC_GS_COMMIT_REPLY, Vec::new()))],
                else_body: Vec::new(),
            });
            call_stop_body.push(Statement::Expr(mk_call(
                PROC_EXIT_SELF,
                vec![Expr::Variable(call_stop_r.into())],
            )));
            call_stop_body.push(Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(run_var.into())),
                right: Box::new(Expr::Boolean(false)),
            }));

            let flush_if_replied = Statement::If {
                condition: Expr::Field {
                    base: Box::new(Expr::Variable("__cel_gs_kres".into())),
                    name: "replied".into(),
                },
                then_body: vec![Statement::Expr(mk_call(PROC_GS_COMMIT_REPLY, Vec::new()))],
                else_body: Vec::new(),
            };
            call_body.push(Statement::Match {
                scrutinee: Expr::Field {
                    base: Box::new(Expr::Variable("__cel_gs_kres".into())),
                    name: "action".into(),
                },
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::KeepInfinite", gs_var("NextAction")),
                            binding: None,
                        },
                        body: vec![
                            flush_if_replied.clone(),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(t_var.into())),
                                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Timeout", gs_var("NextAction")),
                            binding: Some("__cel_gs_kt".into()),
                        },
                        body: vec![
                            flush_if_replied.clone(),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(t_var.into())),
                                right: Box::new(Expr::Variable("__cel_gs_kt".into())),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Continue", gs_var("NextAction")),
                            binding: Some("__cel_gs_kc".into()),
                        },
                        body: vec![
                            flush_if_replied.clone(),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(c_tag_var.into())),
                                right: Box::new(Expr::Variable("__cel_gs_kc".into())),
                            }),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(has_c_var.into())),
                                right: Box::new(Expr::Boolean(true)),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Hibernate", gs_var("NextAction")),
                            binding: None,
                        },
                        body: vec![
                            flush_if_replied,
                            Statement::Expr(mk_call(PROC_HIBERNATE, Vec::new())),
                            Statement::Expr(Expr::Binary {
                                operator: "=".into(),
                                left: Box::new(Expr::Variable(t_var.into())),
                                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
                            }),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Stop", gs_var("NextAction")),
                            binding: Some(call_stop_r.into()),
                        },
                        body: call_stop_body,
                    },
                ],
            });
            ev_arms.push(MatchArm {
                pattern: Pattern::UnsignedInteger(0),
                body: call_body,
            });
        }

        // Event 1: GenCast
        if let Some(castf) = &cast_fn {
            let cast_ty = castf
                .params
                .first()
                .map(|p| p.ty.clone())
                .unwrap_or_else(|| mk_ty("u64"));
            let mut cast_body = vec![
                Statement::Let {
                    name: "__cel_gs_cmsg".into(),
                    ty: Some(cast_ty),
                    value: mk_call(PROC_GS_TAKE_CAST, Vec::new()),
                },
                Statement::Let {
                    name: "__cel_gs_cast_res".into(),
                    ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                    value: mk_call(
                        "handle_cast",
                        vec![
                            Expr::Variable("__cel_gs_cmsg".into()),
                            Expr::Variable(s_var.into()),
                        ],
                    ),
                },
            ];
            cast_body.extend(build_apply_action(
                "__cel_gs_cast_res",
                s_var,
                t_var,
                has_c_var,
                c_tag_var,
                run_var,
            ));
            ev_arms.push(MatchArm {
                pattern: Pattern::UnsignedInteger(1),
                body: cast_body,
            });
        }

        // Check whether `handle_info`'s first parameter is `gen_server::Info` vs a custom user type.
        let info_is_std = info_fn.as_ref().is_some_and(|inf| {
            inf.params
                .first()
                .is_some_and(|p| p.ty.name == "Info" || p.ty.name.ends_with("::Info"))
        });

        // Event 2: Timeout
        {
            let mut to_body = vec![Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(t_var.into())),
                right: Box::new(Expr::UnsignedInteger(u64::MAX)),
            })];
            if info_fn.is_some() && info_is_std {
                to_body.push(Statement::Let {
                    name: "__cel_gs_to_res".into(),
                    ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                    value: mk_call(
                        "handle_info",
                        vec![
                            Expr::Variable(format!("{}::Timeout", gs_var("Info"))),
                            Expr::Variable(s_var.into()),
                        ],
                    ),
                });
                to_body.extend(build_apply_action(
                    "__cel_gs_to_res",
                    s_var,
                    t_var,
                    has_c_var,
                    c_tag_var,
                    run_var,
                ));
            }
            ev_arms.push(MatchArm {
                pattern: Pattern::UnsignedInteger(2),
                body: to_body,
            });
        }

        // Event 3: SysExit (including OTP parent `'shutdown'` automatic intercept!)
        {
            let exit_pair_ty = Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![mk_ty("Pid"), mk_ty("ExitReason")],
            };
            let mut parent_shutdown_body = Vec::new();
            if terminate_fn.is_some() {
                parent_shutdown_body.push(Statement::Expr(mk_call(
                    "terminate",
                    vec![
                        Expr::Variable("ExitReason::Shutdown".into()),
                        Expr::Variable(s_var.into()),
                    ],
                )));
            }
            parent_shutdown_body.push(Statement::Expr(mk_call(
                PROC_EXIT_SELF,
                vec![Expr::Variable("ExitReason::Shutdown".into())],
            )));
            parent_shutdown_body.push(Statement::Expr(Expr::Binary {
                operator: "=".into(),
                left: Box::new(Expr::Variable(run_var.into())),
                right: Box::new(Expr::Boolean(false)),
            }));

            let mut non_parent_body = Vec::new();
            if info_fn.is_some() && info_is_std {
                let info_exit_arg = Expr::Record {
                    name: TUPLE_TYPE.into(),
                    fields: vec![
                        (
                            tuple_field(2, 0),
                            Expr::Variable("__cel_gs_ex_pid".into()),
                        ),
                        (tuple_field(2, 1), Expr::Variable("__cel_gs_ex_r".into())),
                    ],
                };
                non_parent_body.push(Statement::Let {
                    name: "__cel_gs_ex_res".into(),
                    ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                    value: mk_call(
                        "handle_info",
                        vec![
                            mk_call(&format!("{}::Exit", gs_var("Info")), vec![info_exit_arg]),
                            Expr::Variable(s_var.into()),
                        ],
                    ),
                });
                non_parent_body.extend(build_apply_action(
                    "__cel_gs_ex_res",
                    s_var,
                    t_var,
                    has_c_var,
                    c_tag_var,
                    run_var,
                ));
            }

            let is_shutdown_expr = Expr::Case {
                scrutinee: Box::new(Expr::Variable("__cel_gs_ex_r".into())),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: "ExitReason::Shutdown".into(),
                            binding: None,
                        },
                        body: vec![Statement::Expr(Expr::Boolean(true))],
                    },
                    MatchArm {
                        pattern: Pattern::Wildcard,
                        body: vec![Statement::Expr(Expr::Boolean(false))],
                    },
                ],
            };

            let exit_body = vec![
                Statement::Let {
                    name: "__cel_gs_ex_pair".into(),
                    ty: Some(exit_pair_ty),
                    value: mk_call(PROC_GS_TAKE_EXIT, Vec::new()),
                },
                Statement::Let {
                    name: "__cel_gs_ex_pid".into(),
                    ty: Some(mk_ty("Pid")),
                    value: Expr::Field {
                        base: Box::new(Expr::Variable("__cel_gs_ex_pair".into())),
                        name: tuple_field(2, 0),
                    },
                },
                Statement::Let {
                    name: "__cel_gs_ex_r".into(),
                    ty: Some(mk_ty("ExitReason")),
                    value: Expr::Field {
                        base: Box::new(Expr::Variable("__cel_gs_ex_pair".into())),
                        name: tuple_field(2, 1),
                    },
                },
                Statement::If {
                    condition: Expr::Binary {
                        operator: "&&".into(),
                        left: Box::new(mk_call(
                            PROC_GS_IS_PARENT,
                            vec![Expr::Variable("__cel_gs_ex_pid".into())],
                        )),
                        right: Box::new(is_shutdown_expr),
                    },
                    then_body: parent_shutdown_body,
                    else_body: non_parent_body,
                },
            ];
            ev_arms.push(MatchArm {
                pattern: Pattern::UnsignedInteger(3),
                body: exit_body,
            });
        }

        // Event 4: SysDown
        {
            let down_triple_ty = Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![mk_ty("MonitorRef"), mk_ty("Pid"), mk_ty("ExitReason")],
            };
            let mut down_body = vec![Statement::Let {
                name: "__cel_gs_dn".into(),
                ty: Some(down_triple_ty),
                value: mk_call(PROC_GS_TAKE_DOWN, Vec::new()),
            }];
            if info_fn.is_some() && info_is_std {
                down_body.push(Statement::Let {
                    name: "__cel_gs_dn_res".into(),
                    ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                    value: mk_call(
                        "handle_info",
                        vec![
                            mk_call(
                                &format!("{}::Down", gs_var("Info")),
                                vec![Expr::Variable("__cel_gs_dn".into())],
                            ),
                            Expr::Variable(s_var.into()),
                        ],
                    ),
                });
                down_body.extend(build_apply_action(
                    "__cel_gs_dn_res",
                    s_var,
                    t_var,
                    has_c_var,
                    c_tag_var,
                    run_var,
                ));
            }
            ev_arms.push(MatchArm {
                pattern: Pattern::UnsignedInteger(4),
                body: down_body,
            });
        }

        // Event 5 / Fallback: UserInfo (`srv ! msg` or `timer:send_after`)
        {
            let mut user_body = Vec::new();
            if let Some(inf) = &info_fn {
                if info_is_std {
                    user_body.push(Statement::Let {
                        name: "__cel_gs_uterm".into(),
                        ty: Some(mk_ty(&format!("{gs_mod}::InfoPayload"))),
                        value: mk_call(PROC_GS_TAKE_INFO_TERM, Vec::new()),
                    });
                    user_body.push(Statement::Let {
                        name: "__cel_gs_ures".into(),
                        ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                        value: mk_call(
                            "handle_info",
                            vec![
                                mk_call(
                                    &format!("{}::User", gs_var("Info")),
                                    vec![Expr::Variable("__cel_gs_uterm".into())],
                                ),
                                Expr::Variable(s_var.into()),
                            ],
                        ),
                    });
                } else {
                    let custom_ty = inf
                        .params
                        .first()
                        .map(|p| p.ty.clone())
                        .unwrap_or_else(|| mk_ty("u64"));
                    user_body.push(Statement::Let {
                        name: "__cel_gs_umsg".into(),
                        ty: Some(custom_ty),
                        value: mk_call(PROC_GS_TAKE_INFO_TYPED, Vec::new()),
                    });
                    user_body.push(Statement::Let {
                        name: "__cel_gs_ures".into(),
                        ty: Some(gs_type("CastResult", vec![state_ty.clone()])),
                        value: mk_call(
                            "handle_info",
                            vec![
                                Expr::Variable("__cel_gs_umsg".into()),
                                Expr::Variable(s_var.into()),
                            ],
                        ),
                    });
                }
                user_body.extend(build_apply_action(
                    "__cel_gs_ures",
                    s_var,
                    t_var,
                    has_c_var,
                    c_tag_var,
                    run_var,
                ));
            } else {
                user_body.push(Statement::Expr(mk_call(PROC_GS_DISCARD_FRONT, Vec::new())));
            }
            ev_arms.push(MatchArm {
                pattern: Pattern::Wildcard,
                body: user_body,
            });
        }

        let wait_and_dispatch = vec![
            Statement::Let {
                name: "__cel_gs_ev".into(),
                ty: Some(mk_ty("u64")),
                value: mk_call(PROC_GS_WAIT_EVENT, vec![Expr::Variable(t_var.into())]),
            },
            Statement::Match {
                scrutinee: Expr::Variable("__cel_gs_ev".into()),
                arms: ev_arms,
            },
        ];

        loop_inner.push(Statement::If {
            condition: Expr::Variable(has_c_var.into()),
            then_body: cont_branch,
            else_body: wait_and_dispatch,
        });

        let gs_loop_fn = Function {
            name: "__cel_gs_loop".into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: true,
            public: false,
            message_id: None,
            params: vec![
                Parameter {
                    name: s_var.into(),
                    ty: state_ty.clone(),
                },
                Parameter {
                    name: t_var.into(),
                    ty: mk_ty("u64"),
                },
                Parameter {
                    name: has_c_var.into(),
                    ty: mk_ty("bool"),
                },
                Parameter {
                    name: c_tag_var.into(),
                    ty: mk_ty("atom"),
                },
            ],
            output: None,
            body: vec![
                Statement::Let {
                    name: run_var.into(),
                    ty: Some(mk_ty("bool")),
                    value: Expr::Boolean(true),
                },
                Statement::While {
                    condition: Expr::Variable(run_var.into()),
                    body: loop_inner,
                },
            ],
        };
        items.push(Item::Function(gs_loop_fn));

        // 4. Build `__cel_gs_entry(init_params...)`
        let init_call_args: Vec<Expr> = init_fn
            .params
            .iter()
            .map(|p| Expr::Variable(p.name.clone()))
            .collect();
        let entry_body = vec![
            Statement::Let {
                name: "__cel_gs_init_out".into(),
                ty: Some(gs_type("Init", vec![state_ty.clone()])),
                value: mk_call("init", init_call_args),
            },
            Statement::Match {
                scrutinee: Expr::Variable("__cel_gs_init_out".into()),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Ok", gs_var("Init")),
                            binding: Some("__cel_gs_is0".into()),
                        },
                        body: vec![
                            Statement::Expr(mk_call(PROC_GS_INIT_ACK_OK, Vec::new())),
                            Statement::Expr(mk_call(
                                "__cel_gs_loop",
                                vec![
                                    Expr::Variable("__cel_gs_is0".into()),
                                    Expr::UnsignedInteger(u64::MAX),
                                    Expr::Boolean(false),
                                    Expr::Atom("none".into()),
                                ],
                            )),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::OkTimeout", gs_var("Init")),
                            binding: Some("__cel_gs_ist".into()),
                        },
                        body: vec![
                            Statement::Expr(mk_call(PROC_GS_INIT_ACK_OK, Vec::new())),
                            Statement::Expr(mk_call(
                                "__cel_gs_loop",
                                vec![
                                    Expr::Field {
                                        base: Box::new(Expr::Variable("__cel_gs_ist".into())),
                                        name: tuple_field(2, 0),
                                    },
                                    Expr::Field {
                                        base: Box::new(Expr::Variable("__cel_gs_ist".into())),
                                        name: tuple_field(2, 1),
                                    },
                                    Expr::Boolean(false),
                                    Expr::Atom("none".into()),
                                ],
                            )),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Continue", gs_var("Init")),
                            binding: Some("__cel_gs_isc".into()),
                        },
                        body: vec![
                            Statement::Expr(mk_call(PROC_GS_INIT_ACK_OK, Vec::new())),
                            Statement::Expr(mk_call(
                                "__cel_gs_loop",
                                vec![
                                    Expr::Field {
                                        base: Box::new(Expr::Variable("__cel_gs_isc".into())),
                                        name: tuple_field(2, 0),
                                    },
                                    Expr::UnsignedInteger(u64::MAX),
                                    Expr::Boolean(true),
                                    Expr::Field {
                                        base: Box::new(Expr::Variable("__cel_gs_isc".into())),
                                        name: tuple_field(2, 1),
                                    },
                                ],
                            )),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Hibernate", gs_var("Init")),
                            binding: Some("__cel_gs_ish".into()),
                        },
                        body: vec![
                            Statement::Expr(mk_call(PROC_GS_INIT_ACK_OK, Vec::new())),
                            Statement::Expr(mk_call(PROC_HIBERNATE, Vec::new())),
                            Statement::Expr(mk_call(
                                "__cel_gs_loop",
                                vec![
                                    Expr::Variable("__cel_gs_ish".into()),
                                    Expr::UnsignedInteger(u64::MAX),
                                    Expr::Boolean(false),
                                    Expr::Atom("none".into()),
                                ],
                            )),
                        ],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Ignore", gs_var("Init")),
                            binding: None,
                        },
                        body: vec![Statement::Expr(mk_call(
                            PROC_GS_INIT_ACK_ERR,
                            vec![Expr::Variable("ExitReason::Normal".into())],
                        ))],
                    },
                    MatchArm {
                        pattern: Pattern::Variant {
                            name: format!("{}::Stop", gs_var("Init")),
                            binding: Some("__cel_gs_isr".into()),
                        },
                        body: vec![
                            Statement::Expr(mk_call(
                                PROC_GS_INIT_ACK_ERR,
                                vec![Expr::Variable("__cel_gs_isr".into())],
                            )),
                            Statement::Expr(mk_call(
                                PROC_EXIT_SELF,
                                vec![Expr::Variable("__cel_gs_isr".into())],
                            )),
                        ],
                    },
                ],
            },
        ];

        items.push(Item::Function(Function {
            name: "__cel_gs_entry".into(),
            type_params: Vec::new(),
            type_bounds: Vec::new(),
            where_clause: Vec::new(),
            is_async: true,
            public: false,
            message_id: None,
            params: init_fn.params.clone(),
            output: None,
            body: entry_body,
        }));

        // 5. Synthesize public `start`, `start_link`, and `start_monitor` if not already declared.
        let has_fn = |list: &[Item], fname: &str| {
            list.iter()
                .any(|item| matches!(item, Item::Function(f) if f.name == fname))
        };
        let fn_ref_args = || -> Vec<Expr> {
            let mut args = vec![Expr::Variable("__cel_gs_entry".into())];
            for p in &init_fn.params {
                args.push(Expr::Variable(p.name.clone()));
            }
            args
        };
        let pid_res_ty = Type {
            name: "Result".into(),
            arguments: vec![mk_ty("Pid"), mk_ty("ExitReason")],
        };
        if !has_fn(items, "start") {
            items.push(Item::Function(Function {
                name: "start".into(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: true,
                public: true,
                message_id: None,
                params: init_fn.params.clone(),
                output: Some(pid_res_ty.clone()),
                body: vec![Statement::Return(Some(mk_call(
                    PROC_GS_START,
                    vec![
                        Expr::UnsignedInteger(0),
                        mk_call("fn_ref", fn_ref_args()),
                    ],
                )))],
            }));
        }
        if !has_fn(items, "start_link") {
            items.push(Item::Function(Function {
                name: "start_link".into(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: true,
                public: true,
                message_id: None,
                params: init_fn.params.clone(),
                output: Some(pid_res_ty),
                body: vec![Statement::Return(Some(mk_call(
                    PROC_GS_START,
                    vec![
                        Expr::UnsignedInteger(1),
                        mk_call("fn_ref", fn_ref_args()),
                    ],
                )))],
            }));
        }
        if !has_fn(items, "start_monitor") {
            let mon_pair = Type {
                name: TUPLE_TYPE.into(),
                arguments: vec![mk_ty("Pid"), mk_ty("MonitorRef")],
            };
            items.push(Item::Function(Function {
                name: "start_monitor".into(),
                type_params: Vec::new(),
                type_bounds: Vec::new(),
                where_clause: Vec::new(),
                is_async: true,
                public: true,
                message_id: None,
                params: init_fn.params.clone(),
                output: Some(Type {
                    name: "Result".into(),
                    arguments: vec![mon_pair, mk_ty("ExitReason")],
                }),
                body: vec![Statement::Return(Some(mk_call(
                    PROC_GS_START_MONITOR,
                    vec![mk_call("fn_ref", fn_ref_args())],
                )))],
            }));
        }

        Ok(())
    }
}
