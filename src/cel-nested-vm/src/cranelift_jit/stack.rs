//! Bound each physical stack segment independently of the guest depth limit.

use super::{EntryTrampoline, JitContext, FAULT_DEPTH, FAULT_MEMORY};
use std::collections::HashMap;

const RED_ZONE: usize = 128 * 1024;

pub(super) struct StackPlan {
    largest_frame: usize,
    acyclic_bytes: Option<usize>,
}

impl StackPlan {
    pub(super) fn for_entries<'a>(
        edges: &HashMap<&'a str, Vec<String>>,
        frames: &HashMap<&'a str, usize>,
    ) -> HashMap<&'a str, Self> {
        // Drain leaves iteratively. A leaf or acyclic subtree has a finite
        // stack bound even if it was compiled alongside a recursive caller.
        let mut parents = HashMap::<&str, Vec<&str>>::new();
        let mut pending = HashMap::new();
        let mut chain = HashMap::<&str, usize>::new();
        let mut leaves = Vec::new();
        for (&caller, callees) in edges {
            pending.insert(caller, callees.len());
            for callee in callees {
                parents.entry(callee).or_default().push(caller);
            }
            if callees.is_empty() {
                leaves.push(caller);
            }
        }
        // Propagate in descending order. The first visit gives each caller
        // its largest reachable frame, independent of which entry compiled first.
        let mut ranked: Vec<_> = frames.iter().map(|(&name, &bytes)| (name, bytes)).collect();
        ranked.sort_unstable_by_key(|&(_, bytes)| std::cmp::Reverse(bytes));
        let mut largest = HashMap::new();
        for (name, bytes) in ranked {
            let mut visit = vec![name];
            while let Some(node) = visit.pop() {
                if let std::collections::hash_map::Entry::Vacant(entry) = largest.entry(node) {
                    entry.insert(bytes);
                    visit.extend(parents.get(node).into_iter().flatten().copied());
                }
            }
        }
        let mut plans = HashMap::new();
        while let Some(leaf) = leaves.pop() {
            let bytes = frames[leaf].saturating_add(chain.get(leaf).copied().unwrap_or(0));
            plans.insert(
                leaf,
                Self {
                    largest_frame: largest[leaf],
                    acyclic_bytes: Some(bytes),
                },
            );
            for &parent in parents.get(leaf).into_iter().flatten() {
                chain
                    .entry(parent)
                    .and_modify(|peak| *peak = (*peak).max(bytes))
                    .or_insert(bytes);
                let left = pending.get_mut(parent).unwrap();
                *left -= 1;
                if *left == 0 {
                    leaves.push(parent);
                }
            }
        }
        for &root in frames.keys() {
            plans.entry(root).or_insert(Self {
                largest_frame: largest[root],
                acyclic_bytes: None,
            });
        }
        plans
    }

    // Returns the remaining guest depth at which a callee must change stacks.
    // Zero is also the real guest depth fault. Keep room for its prologue.
    #[inline]
    pub(super) fn has_small_acyclic_bound(&self) -> bool {
        self.acyclic_bytes.is_some_and(|bytes| bytes <= 128 * 1024)
    }

    fn floor(&self, depth: u64, available: usize) -> Option<u64> {
        let available = available.checked_sub(RED_ZONE)?;
        if self.acyclic_bytes.is_some_and(|bytes| bytes <= available) {
            return Some(0);
        }
        if usize::try_from(depth)
            .ok()
            .and_then(|n| n.checked_add(2))
            .and_then(|n| n.checked_mul(self.largest_frame))
            .is_some_and(|n| n <= available)
        {
            return Some(0);
        }
        let frames = (available / self.largest_frame).checked_sub(2)?;
        (frames != 0).then(|| depth.saturating_sub(frames as u64))
    }

    pub(super) fn run(
        &self,
        ctx: &mut JitContext<'_>,
        entry: EntryTrampoline,
        available: usize,
    ) -> i32 {
        let depth = ctx.max_depth;
        if let Some(floor) = self.floor(depth, available) {
            ctx.stack_floor = floor;
            unsafe { entry(ctx, depth) }
        } else {
            grow(ctx, depth, entry)
        }
    }
}

// Re-enter the same function before its first guest instruction. Arguments
// and returns cross in the existing scratch ABI; all accounting, arena
// handles and side effects stay in the original invocation.
pub(super) extern "C" fn grow(ctx: &mut JitContext<'_>, depth: u64, entry: EntryTrampoline) -> i32 {
    if ctx.in_fiber || depth == 0 {
        return FAULT_DEPTH as i32;
    }
    let saved = ctx.stack_floor;
    let Some(bytes) = ctx
        .stack_plan
        .largest_frame
        .checked_mul(4)
        .and_then(|frames| frames.checked_add(2 * RED_ZONE))
    else {
        return FAULT_MEMORY as i32;
    };
    let bytes = bytes.max(1024 * 1024);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        stacker::grow(bytes, || {
            let Some(floor) =
                stacker::remaining_stack().and_then(|n| ctx.stack_plan.floor(depth, n))
            else {
                return FAULT_MEMORY as i32;
            };
            ctx.stack_floor = floor;
            unsafe { entry(ctx, depth) }
        })
    }))
    .unwrap_or(FAULT_MEMORY as i32);
    ctx.stack_floor = saved;
    result
}
