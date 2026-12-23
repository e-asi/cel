//! The guest calling convention shares Cranelift's pinned register across calls.
//! Save the incoming C ABI value at every trampoline, including stack re-entry.
use super::OFF_SLICE_FUEL;
use cranelift_codegen::ir::{types, FuncRef, Inst, InstBuilder, MemFlags, Value};
use cranelift_frontend::{FunctionBuilder, Variable};

pub(super) const ENABLED: bool = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));

fn load(b: &mut FunctionBuilder, ctx: Value) -> Value {
    b.ins()
        .load(types::I64, MemFlags::trusted(), ctx, OFF_SLICE_FUEL)
}

fn publish(b: &mut FunctionBuilder, ctx: Value) {
    let fuel = b.ins().get_pinned_reg(types::I64);
    b.ins()
        .store(MemFlags::trusted(), fuel, ctx, OFF_SLICE_FUEL);
}

fn reload(b: &mut FunctionBuilder, ctx: Value) {
    let fuel = load(b, ctx);
    b.ins().set_pinned_reg(fuel);
}

pub(super) fn enter(b: &mut FunctionBuilder, ctx: Value) -> Option<Value> {
    ENABLED.then(|| {
        let saved = b.ins().get_pinned_reg(types::I64);
        reload(b, ctx);
        saved
    })
}

pub(super) fn leave(b: &mut FunctionBuilder, ctx: Value, saved: Option<Value>) {
    if let Some(saved) = saved {
        publish(b, ctx);
        b.ins().set_pinned_reg(saved);
    }
}

// Keep the counter in SSA inside a frame. In particular, a hot back edge
// need not shuttle its value to/from the fixed ABI register every iteration.
fn local() -> Variable {
    Variable::from_u32(0)
}

fn read_abi(b: &mut FunctionBuilder, ctx: Value) {
    let fuel = if ENABLED {
        b.ins().get_pinned_reg(types::I64)
    } else {
        load(b, ctx)
    };
    b.def_var(local(), fuel);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Counter {
    Local,
    Pinned,
}

impl Counter {
    pub(super) fn begin_frame(self, b: &mut FunctionBuilder, ctx: Value) {
        if self == Self::Local {
            b.declare_var(local(), types::I64);
            read_abi(b, ctx);
        }
    }

    pub(super) fn reload_abi(self, b: &mut FunctionBuilder, ctx: Value) {
        if self == Self::Local {
            read_abi(b, ctx);
        }
    }

    pub(super) fn get(self, b: &mut FunctionBuilder) -> Value {
        match self {
            Self::Local => b.use_var(local()),
            Self::Pinned => b.ins().get_pinned_reg(types::I64),
        }
    }

    pub(super) fn set(self, b: &mut FunctionBuilder, fuel: Value) {
        match self {
            Self::Local => b.def_var(local(), fuel),
            Self::Pinned => {
                b.ins().set_pinned_reg(fuel);
            }
        }
    }

    pub(super) fn write_abi(self, b: &mut FunctionBuilder, ctx: Value) {
        if self == Self::Local {
            let fuel = b.use_var(local());
            if ENABLED {
                b.ins().set_pinned_reg(fuel);
            } else {
                b.ins()
                    .store(MemFlags::trusted(), fuel, ctx, OFF_SLICE_FUEL);
            }
        }
    }

    pub(super) fn guest_call(
        self,
        b: &mut FunctionBuilder,
        target: FuncRef,
        args: &[Value],
    ) -> Inst {
        self.write_abi(b, args[0]);
        let call = b.ins().call(target, args);
        if self == Self::Local {
            read_abi(b, args[0]);
        }
        call
    }

    pub(super) fn subtract(self, b: &mut FunctionBuilder, cost: u64) -> Value {
        let fuel = self.get(b);
        let left = b.ins().iadd_imm(fuel, -(cost as i64));
        self.set(b, left);
        left
    }

    pub(super) fn subtract_val(self, b: &mut FunctionBuilder, cost: Value) -> Value {
        let fuel = self.get(b);
        let left = b.ins().isub(fuel, cost);
        self.set(b, left);
        left
    }
}

/// Imports that settle fuel or re-enter guest code must synchronize even on
/// their error return, before the caller branches to the fault epilogue.
#[derive(Clone, Copy)]
pub(super) struct MeteredImport {
    target: FuncRef,
    pub counter: Counter,
}

impl MeteredImport {
    pub(super) fn new(target: FuncRef, counter: Counter) -> Self {
        Self { target, counter }
    }

    pub(super) fn call(self, b: &mut FunctionBuilder, args: &[Value]) -> Inst {
        let ctx = args[0];
        let fuel = self.counter.get(b);
        b.ins()
            .store(MemFlags::trusted(), fuel, ctx, OFF_SLICE_FUEL);
        let call = b.ins().call(self.target, args);
        let fuel = load(b, ctx);
        self.counter.set(b, fuel);
        call
    }
}
