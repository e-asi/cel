//! File access, verification and dynamic calls run on one lazy worker per VM.
//! Already-loaded synchronous `std::code::apply` calls execute on a lock-free
//! read-only fast path without hopping to the code worker thread.
use super::{Effect, Service, WaitError};
use crate::{owned_async::Options, Fault};
use celc_mir::sum_layout::{Value, ValueShape};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
        mpsc::{self, SyncSender},
        Mutex, OnceLock,
    },
    thread,
    time::Duration,
};
type Handler = Box<
    dyn FnMut(&str, &[Value], Options, Option<&ValueShape>) -> Result<Value, String> + Send,
>;
#[allow(clippy::large_enum_variant)]
pub enum DynamicApplyPlan {
    Call {
        module: crate::call_stack::DynamicModule,
        target_id: usize,
        args: crate::call_stack::DynamicArgs,
        return_adapter: crate::call_stack::DynamicReturnAdapter,
    },
    Immediate(Result<Value, String>),
    LoadNeeded,
}
type FastHandler = Box<
    dyn Fn(&[&Value], Option<&ValueShape>) -> DynamicApplyPlan + Send + Sync,
>;
#[derive(Default)]
struct State {
    handler: Option<Handler>,
    sender: Option<SyncSender<Effect>>,
    worker: Option<thread::JoinHandle<()>>,
    closed: bool,
}
#[derive(Default)]
pub(super) struct Driver {
    state: Mutex<State>,
    fast: OnceLock<FastHandler>,
    closed: Arc<AtomicBool>,
}
impl Service {
    pub fn set_code_handler(
        &self,
        handler: impl FnMut(&str, &[Value], Options, Option<&ValueShape>) -> Result<Value, String>
            + Send
            + 'static,
    ) {
        let mut state = crate::lock(&self.owner.env.code.state);
        if !state.closed && state.sender.is_none() {
            state.handler = Some(Box::new(handler));
        }
    }
    pub fn set_code_fast_handler(
        &self,
        handler: impl Fn(&[&Value], Option<&ValueShape>) -> DynamicApplyPlan
            + Send
            + Sync
            + 'static,
    ) {
        if !self.owner.env.code.closed.load(Ordering::Acquire) {
            let _ = self.owner.env.code.fast.set(Box::new(handler));
        }
    }
}
impl Driver {
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let worker = {
            let mut state = crate::lock(&self.state);
            state.closed = true;
            state.handler.take();
            state.sender.take();
            state.worker.take()
        };
        if let Some(handle) = worker {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
    pub(super) fn prepare_dynamic_call(
        &self,
        args: &[&Value],
        result_shape: Option<&ValueShape>,
    ) -> DynamicApplyPlan {
        if self.closed.load(Ordering::Acquire) {
            return DynamicApplyPlan::LoadNeeded;
        }
        match self.fast.get() {
            Some(handler) => handler(args, result_shape),
            None => DynamicApplyPlan::LoadNeeded,
        }
    }
    pub(super) fn submit(&self, effect: Effect) -> Result<(), Fault> {
        let mut state = crate::lock(&self.state);
        if state.closed {
            return Err(Fault::Cancelled);
        }
        if state.sender.is_none() {
            let mut handler = state
                .handler
                .take()
                .ok_or_else(|| Fault::InvalidValue("module loader unavailable".into()))?;
            let (tx, rx) = mpsc::sync_channel::<Effect>(64);
            let closed = Arc::clone(&self.closed);
            let handle = thread::Builder::new()
                .name("cel-code".into())
                .spawn(move || {
                    for mut effect in rx {
                        if !effect.begin_submission() {
                            continue;
                        }
                        let mut options = effect.execution_options();
                        options.deadline = effect.deadline();
                        let req = effect.request();
                        let value = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            handler(
                                &req.callee,
                                &req.arguments,
                                options,
                                req.result_shape.as_deref(),
                            )
                        })) {
                            Ok(Ok(v)) => Value::Ok(Box::new(v)),
                            Ok(Err(message)) => Value::Err(Box::new(Value::Text(message))),
                            Err(_) => Value::Err(Box::new(Value::Text("module loader panicked".into()))),
                        };
                        let mut reply = match effect.encode_result(Some(value)) {
                            Ok(reply) => reply,
                            Err((fault, effect, _)) => {
                                effect.fail(fault);
                                continue;
                            }
                        };
                        while let Err((WaitError::BufferFull, pending)) = reply.try_deliver() {
                            if closed.load(Ordering::Acquire) {
                                break;
                            }
                            reply = pending;
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                })
                .map_err(|e| Fault::InvalidValue(e.to_string()))?;
            state.worker = Some(handle);
            state.sender = Some(tx);
        }
        state
            .sender
            .as_ref()
            .unwrap()
            .try_send(effect)
            .map_err(|_| Fault::InvalidValue("module loader queue unavailable".into()))
    }
}
