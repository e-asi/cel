//! Compile-time monomorphized `GenServer` template (`init`, `handle_continue`, `handle_call`,
//! `handle_cast`, `handle_info`, `terminate`) executing directly inside the 320-byte `ProcessSlot`
//! (`inline_frame` when `State` fits, automatic spillover otherwise) with 1-byte `EnvelopeKind`
//! jump-table dispatch, OTP parent `'shutdown'` auto-intercept, and 4-state fast sync-reply.

use crate::envelope::{Envelope, EnvelopeKind};
use crate::pcb::StepOutcome;
use crate::pid::{ExitReason, MonitorRef, Pid, Timeout, TIMEOUT_INFINITY};
use crate::runtime::ProcContext;
use std::marker::PhantomData;

/// Statically typed reply token (`gen_server::From<R>`) carrying caller `Pid` and 62-bit `call_epoch` `seq`.
#[derive( Debug)]
pub struct From<R> {
    pub caller: Pid,
    pub reply_token: u64,
    _marker: PhantomData<fn(R)>,
}

impl<R> Copy for From<R> {}
impl<R> Clone for From<R> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> From<R> {
    #[inline(always)]
    pub const fn new(caller: Pid, reply_token: u64) -> Self {
        Self {
            caller,
            reply_token,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    pub const fn erase(self) -> FromAny {
        FromAny {
            caller: self.caller,
            reply_token: self.reply_token,
        }
    }
}

/// Type-erased `FromAny` passed into multi-variant `handle_call` and refined per arm via `bind_from::<R>()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FromAny {
    pub caller: Pid,
    pub reply_token: u64,
}

impl FromAny {
    #[inline(always)]
    pub const fn typed<R>(self) -> From<R> {
        From::new(self.caller, self.reply_token)
    }
}

/// Synchronous `gen_server:call` failure reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    Timeout,
    Noproc,
    ServerExited(ExitReason),
}

/// `init/1` return contract (`Ok`, `Continue` pre-mailbox priority hook, `Timeout`, `Hibernate`, or `Stop`).
pub enum Init<S, C = u32> {
    Ok(S),
    OkTimeout(S, Timeout),
    Continue(S, C),
    Hibernate(S),
    Stop(ExitReason),
}

/// Post-turn continuation directive for `gen_server` loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextAction<C = u32> {
    WaitInfinity,
    WaitTimeout(u64),
    Continue(C),
    Hibernate,
}

/// `handle_call` return contract (immediate reply happens via `ctx.reply_to(from.typed::<R>(), val)`
/// or helper constructors so heterogeneous variant reply types `R1, R2, ...` need zero heap boxing!).
pub enum CallResult<S, C = u32> {
    NoReply(S, NextAction<C>),
    Stop(ExitReason, S),
}

impl<S, C> CallResult<S, C> {
    #[inline(always)]
    pub fn noreply(state: S) -> Self {
        Self::NoReply(state, NextAction::WaitInfinity)
    }

    #[inline(always)]
    pub fn noreply_timeout(state: S, timeout_ms: u64) -> Self {
        if timeout_ms == TIMEOUT_INFINITY {
            Self::NoReply(state, NextAction::WaitInfinity)
        } else {
            Self::NoReply(state, NextAction::WaitTimeout(timeout_ms))
        }
    }

    #[inline(always)]
    pub fn noreply_hibernate(state: S) -> Self {
        Self::NoReply(state, NextAction::Hibernate)
    }

    #[inline(always)]
    pub fn reply<R: Send + 'static>(
        ctx: &mut ProcContext<'_>,
        from: FromAny,
        resp: R,
        state: S,
    ) -> Self {
        ctx.reply_to(from.typed::<R>(), resp);
        Self::NoReply(state, NextAction::WaitInfinity)
    }

    #[inline(always)]
    pub fn reply_timeout<R: Send + 'static>(
        ctx: &mut ProcContext<'_>,
        from: FromAny,
        resp: R,
        state: S,
        timeout_ms: u64,
    ) -> Self {
        ctx.reply_to(from.typed::<R>(), resp);
        Self::noreply_timeout(state, timeout_ms)
    }
}

pub type CastResult<S, C = u32> = CallResult<S, C>;

/// Unified system & unstructured info event delivered to `handle_info`.
pub enum Info<U = Envelope> {
    Exit(Pid, ExitReason),
    Down(MonitorRef, Pid, ExitReason),
    Timeout,
    User(U),
}

/// Zero-overhead compile-time monomorphized `behaviour(gen_server)` contract.
pub trait GenServer: Send + 'static {
    type InitArg: Send + 'static;
    type State: Send + 'static;
    type Call: Send + 'static;
    type Cast: Send + 'static;
    type ContinueTag: Send + 'static;

    fn init(ctx: &mut ProcContext<'_>, arg: Self::InitArg) -> Init<Self::State, Self::ContinueTag>;

    fn handle_continue(
        _ctx: &mut ProcContext<'_>,
        _tag: Self::ContinueTag,
        state: Self::State,
    ) -> CastResult<Self::State, Self::ContinueTag> {
        CastResult::noreply(state)
    }

    fn handle_call(
        ctx: &mut ProcContext<'_>,
        req: Self::Call,
        from: FromAny,
        state: Self::State,
    ) -> CallResult<Self::State, Self::ContinueTag>;

    fn handle_cast(
        ctx: &mut ProcContext<'_>,
        msg: Self::Cast,
        state: Self::State,
    ) -> CastResult<Self::State, Self::ContinueTag>;

    fn handle_info(
        _ctx: &mut ProcContext<'_>,
        _info: Info<Envelope>,
        state: Self::State,
    ) -> CastResult<Self::State, Self::ContinueTag> {
        CastResult::noreply(state)
    }

    fn terminate(_ctx: &mut ProcContext<'_>, _reason: ExitReason, _state: Self::State) {}
}

/// Internal monomorphized state machine driving `G: GenServer` inside `ProcessSlot`.
pub(crate) enum GenServerMachine<G: GenServer> {
    Uninit(Option<G::InitArg>),
    Running {
        state: Option<G::State>,
        action: NextAction<G::ContinueTag>,
    },
    Terminated,
}

impl<G: GenServer> GenServerMachine<G> {
    pub(crate) fn new(arg: G::InitArg) -> Self {
        Self::Uninit(Some(arg))
    }

    pub(crate) fn step(&mut self, ctx: &mut ProcContext<'_>) -> StepOutcome {
        loop {
            if ctx.is_force_exiting() {
                // External `'kill'` or untrapped exit: drop state without running user `terminate`.
                *self = Self::Terminated;
                return StepOutcome::Exited {
                    reason: ctx.take_forced_exit_reason(),
                    reds_used: ctx.reds_used(),
                };
            }
            if !ctx.charge_reds(1) {
                return StepOutcome::Yielded {
                    reds_used: ctx.reds_used(),
                };
            }

            match self {
                Self::Terminated => {
                    return StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    };
                }
                Self::Uninit(arg_slot) => {
                    let arg = arg_slot.take().expect("GenServer init arg consumed once");
                    match G::init(ctx, arg) {
                        Init::Ok(s) => {
                            *self = Self::Running {
                                state: Some(s),
                                action: NextAction::WaitInfinity,
                            };
                        }
                        Init::OkTimeout(s, t) => {
                            let act = match t {
                                Timeout::Infinity => NextAction::WaitInfinity,
                                Timeout::Ms(ms) => NextAction::WaitTimeout(ms),
                            };
                            *self = Self::Running {
                                state: Some(s),
                                action: act,
                            };
                        }
                        Init::Continue(s, tag) => {
                            *self = Self::Running {
                                state: Some(s),
                                action: NextAction::Continue(tag),
                            };
                        }
                        Init::Hibernate(s) => {
                            *self = Self::Running {
                                state: Some(s),
                                action: NextAction::Hibernate,
                            };
                        }
                        Init::Stop(reason) => {
                            *self = Self::Terminated;
                            return StepOutcome::Exited {
                                reason,
                                reds_used: ctx.reds_used(),
                            };
                        }
                    }
                }
                Self::Running { state, action } => {
                    // 1. `handle_continue` strictly executes BEFORE popping any external mailbox message!
                    if matches!(action, NextAction::Continue(_)) {
                        let prev = std::mem::replace(action, NextAction::WaitInfinity);
                        let NextAction::Continue(tag) = prev else {
                            unreachable!()
                        };
                        let s = state.take().expect("GenServer live state");
                        match G::handle_continue(ctx, tag, s) {
                            CastResult::NoReply(next_s, next_act) => {
                                *state = Some(next_s);
                                *action = next_act;
                                continue;
                            }
                            CastResult::Stop(reason, final_s) => {
                                G::terminate(ctx, reason.clone(), final_s);
                                *self = Self::Terminated;
                                return StepOutcome::Exited {
                                    reason,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                        }
                    }

                    // 2. Pop next envelope from front of mailbox (`O(1)` sequential consumption, 0 Save Queue).
                    if let Some(env) = ctx.pop_front_envelope() {
                        // Clear any pending timeout fire flag since a real message was consumed.
                        let _ = ctx.take_timeout_fired();
                        let s = state.take().expect("GenServer live state");

                        // 1-byte hardware `EnvelopeKind` jump-table dispatch!
                        let turn_res = match env.envelope_kind() {
                            Some(EnvelopeKind::GenCall) => {
                                let from = FromAny {
                                    caller: Pid::from_raw(env.sender_or_mref),
                                    reply_token: env.reply_token,
                                };
                                match env.try_take::<G::Call>() {
                                    Ok(req) => G::handle_call(ctx, req, from, s),
                                    Err(raw) => G::handle_info(ctx, Info::User(raw), s),
                                }
                            }
                            Some(EnvelopeKind::GenCast) => match env.try_take::<G::Cast>() {
                                Ok(msg) => G::handle_cast(ctx, msg, s),
                                Err(raw) => G::handle_info(ctx, Info::User(raw), s),
                            },
                            Some(EnvelopeKind::SysControl) if env.variant_tag == 1 => {
                                // OTP standard parent `'shutdown'` intercept!
                                let reason = env
                                    .try_take::<ExitReason>()
                                    .unwrap_or(ExitReason::Shutdown);
                                G::terminate(ctx, reason.clone(), s);
                                *self = Self::Terminated;
                                return StepOutcome::Exited {
                                    reason,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                            Some(EnvelopeKind::SysExit) => {
                                let from_pid = Pid::from_raw(env.sender_or_mref);
                                let reason = env
                                    .try_take::<ExitReason>()
                                    .unwrap_or(ExitReason::Normal);
                                // Check parent `'shutdown'` even if delivered via `SysExit` when `trap_exit == true`.
                                if ctx.parent_pid() == Some(from_pid)
                                    && reason.is_supervisor_shutdown()
                                {
                                    G::terminate(ctx, reason.clone(), s);
                                    *self = Self::Terminated;
                                    return StepOutcome::Exited {
                                        reason,
                                        reds_used: ctx.reds_used(),
                                    };
                                }
                                G::handle_info(ctx, Info::Exit(from_pid, reason), s)
                            }
                            Some(EnvelopeKind::SysDown) => {
                                let mref = MonitorRef::from_raw(env.sender_or_mref)
                                    .expect("valid MonitorRef");
                                let dead_pid = Pid::from_raw(env.reply_token);
                                let reason = env
                                    .try_take::<ExitReason>()
                                    .unwrap_or(ExitReason::Noproc);
                                G::handle_info(ctx, Info::Down(mref, dead_pid, reason), s)
                            }
                            _ => G::handle_info(ctx, Info::User(env), s),
                        };

                        match turn_res {
                            CallResult::NoReply(next_s, next_act) => {
                                *state = Some(next_s);
                                *action = next_act;
                                continue;
                            }
                            CallResult::Stop(reason, final_s) => {
                                G::terminate(ctx, reason.clone(), final_s);
                                *self = Self::Terminated;
                                return StepOutcome::Exited {
                                    reason,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                        }
                    }

                    // 3. Mailbox is empty: check if woken by `recv_wheel` timeout or `timeout == 0`!
                    match *action {
                        NextAction::WaitTimeout(0) => {
                            *action = NextAction::WaitInfinity;
                            let s = state.take().expect("GenServer live state");
                            match G::handle_info(ctx, Info::Timeout, s) {
                                CastResult::NoReply(next_s, next_act) => {
                                    *state = Some(next_s);
                                    *action = next_act;
                                    continue;
                                }
                                CastResult::Stop(reason, final_s) => {
                                    G::terminate(ctx, reason.clone(), final_s);
                                    *self = Self::Terminated;
                                    return StepOutcome::Exited {
                                        reason,
                                        reds_used: ctx.reds_used(),
                                    };
                                }
                            }
                        }
                        NextAction::WaitTimeout(ms) => {
                            if ctx.take_timeout_fired() {
                                *action = NextAction::WaitInfinity;
                                let s = state.take().expect("GenServer live state");
                                match G::handle_info(ctx, Info::Timeout, s) {
                                    CastResult::NoReply(next_s, next_act) => {
                                        *state = Some(next_s);
                                        *action = next_act;
                                        continue;
                                    }
                                    CastResult::Stop(reason, final_s) => {
                                        G::terminate(ctx, reason.clone(), final_s);
                                        *self = Self::Terminated;
                                        return StepOutcome::Exited {
                                            reason,
                                            reds_used: ctx.reds_used(),
                                        };
                                    }
                                }
                            }
                            return StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        NextAction::Hibernate => {
                            *action = NextAction::WaitInfinity;
                            return StepOutcome::Hibernate {
                                reds_used: ctx.reds_used(),
                            };
                        }
                        NextAction::WaitInfinity => {
                            let _ = ctx.take_timeout_fired();
                            return StepOutcome::WaitReceive {
                                timeout_ms: TIMEOUT_INFINITY,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        NextAction::Continue(_) => unreachable!(),
                    }
                }
            }
        }
    }
}
