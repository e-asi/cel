//! Fuse successful iterations of a read-only descending word search. The
//! ordinary loop handles its final comparison, refills and out-of-range input.
use super::{OFF_VEC_HEADERS_PTR, fuel_register::Counter, ops::sequence_header};
use cranelift_codegen::ir::{InstBuilder, MemFlags, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use celc_mir::{
    nested::{Binary, Block, Exit, Function, Op, Reg},
    sum_layout::{Value as Literal, ValueShape},
};

pub(super) struct Scan {
    pos: Reg,
    vector: Reg,
    needle: Reg,
    comparison: IntCC,
}

impl Scan {
    pub(super) fn recognize(
        f: &Function,
        head: usize,
        costs: &[u64],
        preds: &[usize],
    ) -> Option<Self> {
        if costs[head] != 1 {
            return None;
        }
        let block = &f.blocks[head];
        let (phis, guard) = block.operations.split_at(
            block
                .operations
                .iter()
                .take_while(|op| matches!(op, Op::Phi { .. }))
                .count(),
        );
        let [
            Op::Const {
                dest: zero,
                value: Literal::U64(0),
            },
            Op::Binary {
                dest: test,
                op: Binary::Greater,
                left: pos,
                right,
            },
        ] = guard
        else {
            return None;
        };
        let Exit::Branch {
            condition,
            yes: read,
            no: empty,
        } = *block.exit.as_ref()?
        else {
            return None;
        };
        if condition != *test || zero != right {
            return None;
        }
        let Exit::Jump(join) = *f.blocks[read.0].exit.as_ref()? else {
            return None;
        };
        let [
            Op::Const {
                dest: one,
                value: Literal::U64(1),
            },
            Op::Binary {
                dest: index,
                op: Binary::Subtract,
                left,
                right,
            },
            Op::Index {
                dest: word,
                source: vector,
                index: subscript,
            },
            Op::Binary {
                dest: pass,
                op,
                left: element,
                right: needle,
            },
        ] = f.blocks[read.0].operations.as_slice()
        else {
            return None;
        };
        let [
            Op::Const {
                dest: never,
                value: Literal::Bool(false),
            },
        ] = f.blocks[empty.0].operations.as_slice()
        else {
            return None;
        };
        if left != pos
            || right != one
            || subscript != index
            || word != element
            || f.blocks[empty.0].exit != Some(Exit::Jump(join))
        {
            return None;
        }
        let [
            Op::Phi {
                dest: result,
                sources,
            },
        ] = f.blocks[join.0].operations.as_slice()
        else {
            return None;
        };
        let Exit::Branch {
            condition,
            yes: back,
            no: out,
        } = *f.blocks[join.0].exit.as_ref()?
        else {
            return None;
        };
        if condition != *result
            || sources.len() != 2
            || !sources.contains(&(read, *pass))
            || !sources.contains(&(empty, *never))
            || out == back
        {
            return None;
        }
        let [
            Op::Const {
                dest: one,
                value: Literal::U64(1),
            },
            Op::Binary {
                dest: next,
                op: Binary::Subtract,
                left,
                right,
            },
        ] = f.blocks[back.0].operations.as_slice()
        else {
            return None;
        };
        if left != pos || right != one || f.blocks[back.0].exit != Some(Exit::Jump(Block(head))) {
            return None;
        }
        for (b, expected) in [(read, 1), (empty, 1), (join, 2), (back, 1)] {
            if preds[b.0] != expected || costs[b.0] != 0 || b == out {
                return None;
            }
        }
        if out == Block(head) {
            return None;
        }
        // All other loop-carried registers must remain identical, including
        // collection handles. This also rules out ownership copies on the latch.
        let mut has_pos = false;
        let mut has_vector = false;
        let mut has_needle = false;
        for op in phis {
            let Op::Phi { dest, sources } = op else {
                return None;
            };
            let expected = if dest == pos { next } else { dest };
            if !sources.contains(&(back, *expected)) {
                return None;
            }
            has_pos |= dest == pos;
            has_vector |= dest == vector;
            has_needle |= dest == needle;
        }
        if !has_pos || !has_vector || !has_needle || needle == pos {
            return None;
        }
        let ValueShape::Vector(elem) = &f.kinds[vector.0] else {
            return None;
        };
        let comparison = match (elem.as_ref(), op) {
            (ValueShape::U64, Binary::Greater) => IntCC::UnsignedGreaterThan,
            (ValueShape::U64, Binary::GreaterEqual) => IntCC::UnsignedGreaterThanOrEqual,
            (ValueShape::I64, Binary::Greater) => IntCC::SignedGreaterThan,
            (ValueShape::I64, Binary::GreaterEqual) => IntCC::SignedGreaterThanOrEqual,
            _ => return None,
        };
        Some(Self {
            pos: *pos,
            vector: *vector,
            needle: *needle,
            comparison,
        })
    }

    pub(super) fn emit(
        &self,
        b: &mut FunctionBuilder,
        ctx: Value,
        regs: &mut [Vec<Value>],
        fuel: Counter,
    ) {
        let start = regs[self.pos.0][0];
        let credit = fuel.get(b);
        let ready = b.create_block();
        b.append_block_param(ready, types::I64);
        let check = b.create_block();
        let zero = b.ins().iconst(types::I64, 0);
        let pos_credit = b.ins().smax(credit, zero);
        let count = b.ins().umin(start, pos_credit);
        b.ins().brif(count, check, &[], ready, &[start]);
        b.switch_to_block(check);
        let header = sequence_header(b, ctx, regs[self.vector.0][0], OFF_VEC_HEADERS_PTR);
        let len = b.ins().load(types::I64, MemFlags::trusted(), header, 8);
        let valid = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, start, len);
        let begin = b.create_block();
        b.ins().brif(valid, begin, &[], ready, &[start]);
        b.switch_to_block(begin);
        let ptr = b.func.dfg.value_type(ctx);
        let data = b.ins().load(ptr, MemFlags::trusted(), header, 0);
        let stop = b.ins().isub(start, count);
        let scan = b.create_block();
        let finish = b.create_block();
        b.append_block_param(scan, types::I64);
        b.append_block_param(finish, types::I64);
        b.ins().jump(scan, &[start]);
        b.switch_to_block(scan);
        let pos = b.block_params(scan)[0];
        let offset = b.ins().ishl_imm(pos, 3);
        let address = b.ins().iadd(data, offset);
        let word = b.ins().load(types::I64, MemFlags::trusted(), address, -8);
        let pass = b.ins().icmp(self.comparison, word, regs[self.needle.0][0]);
        let advanced = b.create_block();
        b.ins().brif(pass, advanced, &[], finish, &[pos]);
        b.switch_to_block(advanced);
        let next = b.ins().iadd_imm(pos, -1);
        let more = b.ins().icmp(IntCC::NotEqual, next, stop);
        b.ins().brif(more, scan, &[next], finish, &[next]);
        b.switch_to_block(finish);
        let end = b.block_params(finish)[0];
        let used = b.ins().isub(start, end);
        let left = b.ins().isub(credit, used);
        fuel.set(b, left);
        b.ins().jump(ready, &[end]);
        b.switch_to_block(ready);
        regs[self.pos.0][0] = b.block_params(ready)[0];
    }
}
