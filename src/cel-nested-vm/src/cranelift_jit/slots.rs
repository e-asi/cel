use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use celc_mir::nested::Reg;
use celc_mir::sum_layout::ValueShape;

use super::{Function, ShapeLayout};

fn max_scratch_width(kind: &ValueShape) -> Option<usize> {
    let mut w = ShapeLayout::of(kind)?.slots.len();
    match kind {
        ValueShape::Option(inner)
        | ValueShape::Vector(inner)
        | ValueShape::Slice(inner)
        | ValueShape::Array(inner, _) => {
            w = w.max(max_scratch_width(inner)?);
        }
        ValueShape::Result(ok, err) => {
            w = w.max(max_scratch_width(ok)?).max(max_scratch_width(err)?);
        }
        ValueShape::Map(_) => {
            let (k, v) = kind.map_parts().ok()?;
            w = w.max(max_scratch_width(k)?).max(max_scratch_width(v)?);
        }
        ValueShape::Struct { fields, .. } => {
            for (_, f) in fields {
                w = w.max(max_scratch_width(f)?);
            }
        }
        ValueShape::Enum { variants, .. } => {
            for (_, p) in variants {
                if let Some(ps) = p {
                    w = w.max(max_scratch_width(ps)?);
                }
            }
        }
        _ => {}
    }
    Some(w)
}

/// A C-layout view of one part of an invocation's scratch buffer. Generated
/// code reads the first field. The backing slice cannot move or be aliased
/// for the lifetime of the call.
#[repr(C)]
pub(super) struct Slots<'a> {
    base: NonNull<u64>,
    len: usize,
    borrow: PhantomData<&'a mut [u64]>,
}

impl<'a> From<&'a mut [u64]> for Slots<'a> {
    fn from(words: &'a mut [u64]) -> Self {
        Self {
            base: NonNull::from(&mut *words).cast(),
            len: words.len(),
            borrow: PhantomData,
        }
    }
}

impl Deref for Slots<'_> {
    type Target = [u64];
    fn deref(&self) -> &[u64] {
        // From retains the originating slice's lifetime and exact extent.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }
}

impl DerefMut for Slots<'_> {
    fn deref_mut(&mut self) -> &mut [u64] {
        // The view is created from a disjoint mutable slice and cannot be cloned.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

pub(super) const INLINE_WORDS: usize = 96;

pub(super) struct ScratchLayout {
    value: usize,
    arguments: usize,
}

impl ScratchLayout {
    pub(super) fn for_functions<'a>(
        functions: impl Iterator<Item = &'a Function>,
    ) -> Result<Self, String> {
        // Fixed-width heap, table pair, and codec helpers may write up to
        // 2 + FAST_MAX_WORDS (= 5) scratch words even when a call discards its
        // return value via Op::CallUnit.
        let mut value = 6;
        let mut arguments = 0;
        for function in functions {
            let widths = function
                .kinds
                .iter()
                .map(|kind| ShapeLayout::of(kind).map(|layout| layout.slots.len()))
                .collect::<Option<Vec<_>>>()
                .ok_or("invalid JIT value layout")?;
            value = value.max(widths.iter().copied().max().unwrap_or(0));
            for kind in &function.kinds {
                value = value.max(max_scratch_width(kind).ok_or("invalid JIT scratch layout")?);
            }
            let span = |args: &[Reg]| {
                args.iter()
                    .try_fold(0usize, |width, reg| width.checked_add(widths[reg.0]))
                    .ok_or("JIT call layout overflow")
            };
            arguments = arguments.max(span(&function.parameters)?);
            for block in &function.blocks {
                for op in &block.operations {
                    if let super::Op::Call { args, .. } | super::Op::CallUnit { args, .. } = op {
                        arguments = arguments.max(span(args)?);
                    }
                }
            }
        }
        // A byte offset embedded in a Cranelift load/store must fit in i32.
        let arguments = arguments.max(value);
        if arguments > i32::MAX as usize / size_of::<u64>() {
            return Err("JIT argument area exceeds the target's addressable offset".into());
        }
        Ok(Self { value, arguments })
    }

    // Map keys may be scalar, interned string, or pure-value composite tuple/struct.
    pub(super) fn words(&self) -> usize {
        self.arguments + 3 * self.value
    }

    pub(super) fn split<'a>(&self, storage: &'a mut [u64]) -> [Slots<'a>; 4] {
        let (args, rest) = storage.split_at_mut(self.arguments);
        let (ret, rest) = rest.split_at_mut(self.value);
        let (vec, key) = rest.split_at_mut(self.value);
        [args.into(), ret.into(), vec.into(), key.into()]
    }
}

pub(super) fn argument_width(function: &Function) -> Option<usize> {
    function
        .signature
        .parameters
        .iter()
        .try_fold(0usize, |n, shape| {
            n.checked_add(ShapeLayout::of(shape)?.slots.len())
        })
}
