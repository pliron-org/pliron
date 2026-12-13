// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Relative order of
//! - operations in their blocks
//! - (todo) blocks in their regions

use alloc::vec::Vec;

use crate::{
    basic_block::BasicBlock,
    context::{Context, Ptr},
    linked_list::{ContainsLinkedList, LinkedList},
    operation::Operation,
    pass::{Analysis, AnalysisManager},
    result::Result,
    utils::table::HMap,
};

/// Relative positions of operations in their blocks.
///
/// ## Cache management
///
/// The analysis holds a per-block cache of operation positions.
/// Its methods manage the cache as follows:
///
/// - [Self::strictly_precedes_in_block]:
///   - Cache hit: queries operation positions in a block.
///   - Cache miss: computes and updates the operation positions in a block.
/// - [Self::invalidate_op]: invalidates an operation's cached position.
/// - [Self::invalidate_block]: invalidates a specific block's cached information.
///
/// Transformations that [preserve](pliron::pass::PassResult::set_preserved) the
/// analysis must call [Self::invalidate_op] on every insertion into a block,
/// including [moves](pliron::irbuild::rewriter::Rewriter::move_operation).
#[derive(Default)]
pub struct OpOrderAnalysis {
    /// Position of each numbered operation, per block.
    blocks: HMap<Ptr<BasicBlock>, HMap<Ptr<Operation>, u64>>,
}

/// Initial gap between consecutive positions in a linked list.
const STRIDE: u64 = 1 << 16;

/// Initial position of the first item of a linked list.
const FIRST_POSITION: u64 = u64::MAX / 2;

impl OpOrderAnalysis {
    /// Does operation `a` strictly precede operation `b` in `a`'s block?
    pub fn strictly_precedes_in_block(
        &mut self,
        ctx: &Context,
        a: Ptr<Operation>,
        b: Ptr<Operation>,
    ) -> bool {
        let Some(block) = a.deref(ctx).get_parent_block() else {
            return false;
        };
        if a == b || b.deref(ctx).get_parent_block() != Some(block) {
            return false;
        }

        // Compute a position for `a`.
        self.ensure_position(ctx, block, a);
        // Compute a position for `b`. This may in turn renumber `a`.
        let positions = self.ensure_position(ctx, block, b);
        // We read both positions now, after both `a` and `b` are numbered.
        positions[&a] < positions[&b]
    }

    /// Forget `op`'s cached position in its block.
    pub fn invalidate_op(&mut self, ctx: &Context, op: Ptr<Operation>) {
        if let Some(block) = op.deref(ctx).get_parent_block()
            && let Some(positions) = self.blocks.get_mut(&block)
        {
            positions.remove(&op);
        }
    }

    /// Forget `block`'s cached information.
    pub fn invalidate_block(&mut self, block: Ptr<BasicBlock>) {
        self.blocks.remove(&block);
    }

    /// Ensure that `op`'s position in `block` is determined,
    /// and return `block`'s cached positions.
    ///
    /// To avoid renumbering `block` whenever an operation is inserted or moved,
    /// numbering leaves gaps of `STRIDE` between the positions of consecutive operations.
    /// A new operation is assigned a position between those of its neighbours,
    /// narrowing the gap there. When that gap runs out, the whole block is renumbered.
    ///
    /// Precisely:
    ///
    /// Let `unnumbered = x_1, ..., x_k` be the longest sequence of operations such that
    /// 1. `op` is one of `x_1, ..., x_k`,
    /// 2. for each `i` in `[1, k]`, `x_i` does not have a position determined, and
    /// 3. for each `i` in `[1, k)`, `x_{i+1}` is the operation immediately after `x_i`.
    ///
    /// Let `p` and `n` be the positions of the operations
    /// - immediately before `x_1` (if any)
    /// - immediately after `x_k` (if any)
    ///
    /// Then `x_i` is assigned the position `p + i * step`, where `step = (n - p) / (k + 1)`.
    ///
    /// If `x_1` is `block`'s head or `x_k` is `block`'s tail, `p` and `n` are determined
    /// as follows:
    /// ```text
    /// if x_1 is block's head {
    ///     p = n - (k + 1) * STRIDE
    /// }
    /// if x_k is block's tail {
    ///     n = p + (k + 1) * STRIDE
    /// }
    /// ```
    ///
    /// If `x_1` is `block`'s head and `x_k` is `block`'s tail, or if `step` is 0,
    /// the whole block is renumbered: the `j`-th operation (counting from 0)
    /// is assigned the position `FIRST_POSITION + j * STRIDE`.
    fn ensure_position(
        &mut self,
        ctx: &Context,
        block: Ptr<BasicBlock>,
        op: Ptr<Operation>,
    ) -> &HMap<Ptr<Operation>, u64> {
        let positions = self.blocks.entry(block).or_default();
        if positions.contains_key(&op) {
            return positions;
        }

        // `unnumbered = x_1, ..., x_k`: the longest sequence of consecutive operations
        // containing `op` and without a determined position.
        let mut unnumbered = Vec::new();
        // `p`: the position of the operation immediately before `x_1` (if any).
        let mut before = None;
        let mut cursor = op.deref(ctx).get_prev();
        while let Some(prev) = cursor {
            if let Some(&pos) = positions.get(&prev) {
                before = Some(pos);
                break;
            }
            unnumbered.push(prev);
            cursor = prev.deref(ctx).get_prev();
        }
        unnumbered.reverse();
        unnumbered.push(op);
        // `n`: the position of the operation immediately after `x_k` (if any).
        let mut after = None;
        let mut cursor = op.deref(ctx).get_next();
        while let Some(next) = cursor {
            if let Some(&pos) = positions.get(&next) {
                after = Some(pos);
                break;
            }
            unnumbered.push(next);
            cursor = next.deref(ctx).get_next();
        }

        let k = unnumbered.len() as u64;
        let room = (k + 1).saturating_mul(STRIDE);
        let bounds = match (before, after) {
            (Some(p), Some(n)) => Some((p, n)),
            (Some(p), None) => Some((p, p.saturating_add(room))),
            (None, Some(n)) => Some((n.saturating_sub(room), n)),
            // `unnumbered` is the whole block.
            (None, None) => None,
        };
        let spread = bounds
            .map(|(p, n)| (p, (n - p) / (k + 1)))
            .filter(|&(_, step)| step > 0);
        match spread {
            Some((p, step)) => {
                for (i, x) in (1..).zip(unnumbered) {
                    positions.insert(x, p + i * step);
                }
            }
            None => {
                *positions = block
                    .deref(ctx)
                    .iter(ctx)
                    .zip(0u64..)
                    .map(|(x, j)| {
                        let pos = j
                            .checked_mul(STRIDE)
                            .and_then(|offset| FIRST_POSITION.checked_add(offset))
                            .expect("too many operations in a block to number");
                        (x, pos)
                    })
                    .collect();
            }
        }
        positions
    }
}

impl Analysis for OpOrderAnalysis {
    fn name(&self) -> &str {
        "op_order"
    }

    fn compute(_op: Ptr<Operation>, _ctx: &Context, _analyses: &mut AnalysisManager) -> Result<Self>
    where
        Self: Sized,
    {
        Ok(Self::default())
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::{OpOrderAnalysis, STRIDE};
    use crate::{
        basic_block::BasicBlock,
        context::{Context, Ptr},
        derive::pliron_op,
        linked_list::ContainsLinkedList,
        op::Op,
        operation::Operation,
    };

    /// An op for convenient testing.
    #[pliron_op(name = "test.nop", format, verifier = "succ")]
    struct NopOp;

    fn new_op(ctx: &mut Context) -> Ptr<Operation> {
        Operation::new(
            ctx,
            NopOp::get_concrete_op_info(),
            vec![],
            vec![],
            vec![],
            0,
        )
    }

    /// Validate `op_order` for every pair of operations in `block`.
    fn assert_order(ctx: &Context, op_order: &mut OpOrderAnalysis, block: Ptr<BasicBlock>) {
        let ops: Vec<_> = block.deref(ctx).iter(ctx).collect();
        for (i, &x) in ops.iter().enumerate() {
            for (j, &y) in ops.iter().enumerate() {
                assert_eq!(
                    op_order.strictly_precedes_in_block(ctx, x, y),
                    i < j,
                    "operations {i} and {j}"
                );
            }
        }
    }

    #[test]
    fn op_order_in_block() {
        let ctx = &mut Context::new();
        let block = BasicBlock::new(ctx, None, vec![]);
        let op_a = new_op(ctx);
        op_a.insert_at_back(block, ctx);
        let op_b = new_op(ctx);
        op_b.insert_at_back(block, ctx);
        let op_order = &mut OpOrderAnalysis::default();
        assert_order(ctx, op_order, block);

        // Queries must give correct results after inserting new operations or
        // erasing operations, even when not explicitly invalidated.
        let op_front = new_op(ctx);
        op_front.insert_at_front(block, ctx);
        assert_order(ctx, op_order, block);
        let op_mid = new_op(ctx);
        op_mid.insert_after(ctx, op_a);
        assert_order(ctx, op_order, block);
        let op_back = new_op(ctx);
        op_back.insert_at_back(block, ctx);
        assert_order(ctx, op_order, block);
        Operation::erase(op_mid, ctx);
        assert_order(ctx, op_order, block);
        for _ in 0..2 {
            new_op(ctx).insert_at_back(block, ctx);
        }
        assert_order(ctx, op_order, block);
        // More insertions than the room available between `op_a` and its successor.
        let mut op_after_a = op_b;
        for _ in 0..2 * (STRIDE.ilog2() + 1) {
            let op_new = new_op(ctx);
            op_new.insert_after(ctx, op_a);
            assert!(op_order.strictly_precedes_in_block(ctx, op_a, op_new));
            assert!(op_order.strictly_precedes_in_block(ctx, op_new, op_after_a));
            op_after_a = op_new;
        }
        assert_order(ctx, op_order, block);

        // When operations are moved within the block,
        // `invalidate_block` must ensure correct query results.
        op_a.unlink(ctx);
        op_a.insert_at_back(block, ctx);
        op_order.invalidate_block(block);
        assert_order(ctx, op_order, block);
        op_back.unlink(ctx);
        op_back.insert_before(ctx, op_front);
        op_order.invalidate_block(block);
        assert_order(ctx, op_order, block);

        // When operations are moved within the block, or to another block and back,
        // `invalidate_op` must ensure correct query results.
        op_front.unlink(ctx);
        op_front.insert_at_back(block, ctx);
        op_order.invalidate_op(ctx, op_front);
        assert_order(ctx, op_order, block);
        let other_block = BasicBlock::new(ctx, None, vec![]);
        op_b.unlink(ctx);
        op_b.insert_at_back(other_block, ctx);
        op_order.invalidate_op(ctx, op_b);
        assert_order(ctx, op_order, block);
        op_b.unlink(ctx);
        op_b.insert_at_front(block, ctx);
        op_order.invalidate_op(ctx, op_b);
        assert_order(ctx, op_order, block);

        // Operations in different blocks must not precede each other.
        let op_other = new_op(ctx);
        op_other.insert_at_back(other_block, ctx);
        assert!(!op_order.strictly_precedes_in_block(ctx, op_a, op_other));
        assert!(!op_order.strictly_precedes_in_block(ctx, op_other, op_a));
    }
}
