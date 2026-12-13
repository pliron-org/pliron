// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Relative order of
//! - operations in their blocks
//! - (todo) blocks in their regions

use crate::{
    basic_block::BasicBlock,
    context::{Context, Ptr},
    linked_list::ContainsLinkedList,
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
/// - [Self::invalidate_block]: invalidates a specific block's cached information.
///
/// Transformations that [preserve](pliron::pass::PassResult::set_preserved) the
/// analysis must call [Self::invalidate_block] on every insertion into a block,
/// including [moves](pliron::irbuild::rewriter::Rewriter::move_operation).
#[derive(Default)]
pub struct OpOrderAnalysis {
    /// Position of each numbered operation, per block.
    blocks: HMap<Ptr<BasicBlock>, HMap<Ptr<Operation>, usize>>,
}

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

        let positions = self
            .blocks
            .entry(block)
            .or_insert_with(|| Self::number_block(ctx, block));
        if let (Some(pos_a), Some(pos_b)) = (positions.get(&a), positions.get(&b)) {
            return pos_a < pos_b;
        }
        // `a` or `b` was inserted after the block was numbered.
        *positions = Self::number_block(ctx, block);
        positions[&a] < positions[&b]
    }

    /// Forget `block`'s cached information.
    pub fn invalidate_block(&mut self, block: Ptr<BasicBlock>) {
        self.blocks.remove(&block);
    }

    /// Compute positions of operations in `block`.
    fn number_block(ctx: &Context, block: Ptr<BasicBlock>) -> HMap<Ptr<Operation>, usize> {
        block
            .deref(ctx)
            .iter(ctx)
            .enumerate()
            .map(|(pos, op)| (op, pos))
            .collect()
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

    use super::OpOrderAnalysis;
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
        Operation::new_op::<NopOp>(ctx, vec![], vec![], vec![], 0).get_operation()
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
        // erasing operations, even when `invalidate_block` isn't called.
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

        // Queries must give correct results after operations are moved within the block
        // and `invalidate_block` is called.
        op_a.unlink(ctx);
        op_a.insert_at_back(block, ctx);
        op_order.invalidate_block(block);
        assert_order(ctx, op_order, block);
        op_back.unlink(ctx);
        op_back.insert_before(ctx, op_front);
        op_order.invalidate_block(block);
        assert_order(ctx, op_order, block);

        // Operations in different blocks must not precede each other.
        let other_block = BasicBlock::new(ctx, None, vec![]);
        let op_other = new_op(ctx);
        op_other.insert_at_back(other_block, ctx);
        assert!(!op_order.strictly_precedes_in_block(ctx, op_a, op_other));
        assert!(!op_order.strictly_precedes_in_block(ctx, op_other, op_a));
    }
}
