// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Liveness queries on SSA control-flow-graphs.
//!
//! The primary interface for liveness queries is through the [Liveness] struct.
//! It can be instantiated with:
//! - [LivenessTq]: An implementation of the Tq-sets based liveness checking algorithm
//!   from "Fast Liveness Checking for SSA-Form Programs".

use alloc::{vec, vec::Vec};

use crate::{
    analyses::relative_order::OpOrderAnalysis,
    basic_block::BasicBlock,
    builtin::op_interfaces::RegionBranchOpInterface,
    context::{Context, Ptr},
    graph::{
        dominance::{DomInfo, DomTree},
        find_ancestor_block_of_block_in_region, find_ancestor_op_of_op_in_block,
        find_ancestor_op_of_op_in_region,
        traversals::region::{DFSEdgeKind, DFSTraversal},
        walkers::{Direction, interruptible::walk_advance},
    },
    irbuild::inserter::OpInsertionPoint,
    linked_list::{ContainsLinkedList, LinkedList},
    op::op_cast,
    operation::Operation,
    pass::{Analysis, AnalysisManager},
    region::Region,
    result::Result,
    utils::table::{HMap, HSet},
    value::{DefiningEntity, Value},
};

type BitSet = hi_sparse_bitset::BitSet<hi_sparse_bitset::config::_128bit>;

/// Union of all `sets`. Returns an empty set if `sets` is empty.
fn union_all<'a>(sets: impl Iterator<Item = &'a BitSet> + Clone) -> BitSet {
    // We use `DynamicCache` because the default fixed-size cache panics on too many sets.
    hi_sparse_bitset::reduce_w_cache(
        hi_sparse_bitset::ops::Or,
        sets,
        hi_sparse_bitset::cache::DynamicCache,
    )
    .map(Into::into)
    .unwrap_or_default()
}

/// This mirrors the approach from "Fast Liveness Checking for SSA-Form Programs":
/// reduced reachability (`R`) and back-edge target closure (`Tq`) are precomputed
/// per region and reused across value queries.
pub struct LivenessTq {
    /// The region this info is associated with.
    region: Ptr<Region>,
    /// Is this region's CFG reducible?
    is_reducible: bool,
    /// Strict dominator subtree for each block in the region
    sdom_tree: Vec<BitSet>,
    /// Maps a block to its index in `blocks` for quick lookup.
    block_to_index: HMap<Ptr<BasicBlock>, usize>,
    /// For each block, the set of blocks reachable from it in the reduced CFG
    /// (i.e. excluding back edges).
    reduced_reachability: Vec<BitSet>,
    /// For each block, the set of back-edge targets reachable from it.
    tq_sets: Vec<BitSet>,
    /// The set of blocks that are targets of back edges, for quick lookup.
    back_edge_targets: BitSet,
}

impl LivenessTq {
    fn new(ctx: &Context, region: Ptr<Region>, dom_tree: &DomTree<Ptr<Region>, Context>) -> Self {
        let dfs = DFSTraversal::new(ctx, &region);
        // RPO ordered blocks reachable from entry and a
        // map from `Ptr<BasicBlock>` to its index in `blocks` for quick lookup.
        let (blocks, block_to_index) = dfs
            .reverse_post_order()
            .enumerate()
            .map(|(i, block)| (block, (block, i)))
            .unzip::<_, _, Vec<_>, HMap<_, _>>();

        let sdom_tree = Self::dom_tree_to_sdom_tree(&block_to_index, dom_tree);

        // Successors in the reduced CFG (i.e. excluding back edges)
        // are collected to compute reduced reachability.
        let mut reduced_successors = vec![BitSet::default(); blocks.len()];
        let mut back_edge_targets = BitSet::default();
        let mut back_edges_by_source = vec![Vec::<usize>::new(); blocks.len()];

        let mut is_reducible = true;
        for (src_idx, src_block) in blocks.iter().enumerate() {
            for succ in src_block.deref(ctx).succs(ctx) {
                let dst_idx = *block_to_index
                    .get(&succ)
                    .expect("Successor blocks must be in the same region and reachable from entry");

                let edge_kind = dfs.edge_kind(src_block, &succ);
                if edge_kind == DFSEdgeKind::Back {
                    back_edges_by_source[src_idx].push(dst_idx);
                    back_edge_targets.insert(dst_idx);
                    if dst_idx != src_idx && !sdom_tree[dst_idx].contains(src_idx) {
                        // If the back edge goes to a non-dominator, then the CFG is irreducible.
                        // Note: self-loops (dst_idx == src_idx) are always reducible since the
                        // target trivially dominates the source (reflexive dominance).
                        is_reducible = false;
                    }
                } else {
                    reduced_successors[src_idx].insert(dst_idx);
                }
            }
        }

        // Compute reduced reachability for all nodes.
        let reduced_reachability = Self::compute_reduced_reachability(&reduced_successors);
        // Compute T_up sets for all nodes.
        let t_up_sets = Self::compute_t_up_sets(&reduced_reachability, &back_edges_by_source);

        let dfs_preorder: Vec<_> = dfs
            .pre_order()
            .map(|block| block_to_index[&block])
            .collect();
        let dfs_postorder: Vec<_> = blocks
            .iter()
            .rev()
            .map(|block| block_to_index[block])
            .collect();
        // Compute Tq sets for all nodes.
        let tq_sets = Self::compute_tq_sets(
            &t_up_sets,
            &reduced_successors,
            &back_edges_by_source,
            &back_edge_targets,
            &dfs_preorder,
            &dfs_postorder,
        );

        Self {
            region,
            sdom_tree,
            block_to_index,
            reduced_reachability,
            tq_sets,
            back_edge_targets,
            is_reducible,
        }
    }

    // Compute the strict dominator sub-tree for each node.
    fn dom_tree_to_sdom_tree(
        block_to_index: &HMap<Ptr<BasicBlock>, usize>,
        dom_tree: &DomTree<Ptr<Region>, Context>,
    ) -> Vec<BitSet> {
        let mut sdom_tree = vec![BitSet::default(); block_to_index.len()];
        let _ = dom_tree.walk(
            &mut sdom_tree,
            Direction::Forward,
            |_, _| walk_advance::<()>(),
            |sdom_tree, block| {
                let block_idx = block_to_index[&block];
                // A post-order walk computes the sdom_tree of all children before their parent.
                let child_indices: Vec<usize> = dom_tree
                    .children(&block)
                    .map(|child| block_to_index[&child])
                    .collect();

                // Union the sdom_tree of all children.
                let children_sdom_tree =
                    child_indices.iter().map(|&child_idx| &sdom_tree[child_idx]);
                // Add the children themselves
                let children_nodes: BitSet = child_indices.iter().copied().collect();
                // Union of children's sdom_tree plus the children themselves is the sdom_tree for this node.
                let subtree = union_all(children_sdom_tree);
                sdom_tree[block_idx] = (&subtree | &children_nodes).into();
                walk_advance()
            },
        );
        sdom_tree
    }

    fn compute_reduced_reachability(reduced_successors: &[BitSet]) -> Vec<BitSet> {
        let n = reduced_successors.len();
        let mut res = vec![BitSet::default(); n];

        // `reduced_successors` is in RPO and excludes back edges,
        // so visiting from the back lets us reuse already-computed successor sets.
        for node in (0..n).rev() {
            let mut reach = union_all(reduced_successors[node].iter().map(|succ| &res[succ]));
            // Definition 4 in the paper does not include the node itself.
            // But for Definition 5 (T_up) and subsequent computations to work
            // (for example when a back edge starts at `t` itself),
            // it's necessary to consider the node as reduced-reachable from itself.
            reach.insert(node);
            res[node] = reach;
        }

        res
    }

    fn compute_t_up_sets(
        reduced_reachability: &[BitSet],
        back_edges_by_source: &[Vec<usize>],
    ) -> Vec<BitSet> {
        // For every node `t`:
        reduced_reachability
            .iter()
            .map(|r_t| {
                let mut t_up = BitSet::default();
                // For every node `r` that is reduced reachable from `t`:
                for r in r_t.iter() {
                    // For back-edges beginning in `r`, add their targets to `t_up`.
                    for back_edge_target in &back_edges_by_source[r] {
                        t_up.insert(*back_edge_target);
                    }
                }
                // Remove nodes from `t_up` that are directly reduced-reachable from `t`.
                (&t_up - r_t).into()
            })
            .collect()
    }

    fn compute_tq_sets(
        t_up_sets: &[BitSet],
        reduced_successors: &[BitSet],
        back_edges_by_source: &[Vec<usize>],
        back_edge_targets: &BitSet,
        dfs_preorder: &[usize],
        dfs_postorder: &[usize],
    ) -> Vec<BitSet> {
        let n = t_up_sets.len();
        let mut tq_sets = vec![BitSet::default(); n];
        let computed = &mut vec![false; n];

        // Phase 1 (paper Sec 5.2): compute Tv for back-edge targets in DFS preorder.
        // This is Equation 1 over GT restricted to back-edge targets.
        for &t in dfs_preorder
            .iter()
            .filter(|t| back_edge_targets.contains(**t))
        {
            // In DFS preorder, dependencies for targets are already available.
            let mut t_q = union_all(t_up_sets[t].iter().map(|t_up| &tq_sets[t_up]));
            // Equation 1: T_v = {v} U ...
            t_q.insert(t);
            tq_sets[t] = t_q;
            computed[t] = true;
        }

        // Phase 2 (paper Sec 5.2): compute Ts\{s} for each back-edge source s by
        // unioning Tv of direct back-edge targets of s.
        for &s in dfs_preorder
            .iter()
            .filter(|s| !back_edges_by_source[**s].is_empty())
        {
            let ts = union_all(
                core::iter::once(&tq_sets[s])
                    .chain(back_edges_by_source[s].iter().map(|t| &tq_sets[*t])),
            );
            tq_sets[s] = ts;
            computed[s] = true;
        }

        // Phase 3 (paper Sec 5.2): propagate the phase-2 result through the reduced
        // graph in DFS postorder (same shape as reduced reachability precomputation).
        for &q in dfs_postorder.iter().filter(|q| !computed[**q]) {
            let tq = union_all(reduced_successors[q].iter().map(|succ| &tq_sets[succ]));
            tq_sets[q] = tq;
        }

        // Finalize: For each v, add v to Tv.
        for (v, tv) in tq_sets.iter_mut().enumerate() {
            tv.insert(v);
        }

        tq_sets
    }

    fn block_index(&self, block: Ptr<BasicBlock>) -> Option<usize> {
        self.block_to_index.get(&block).copied()
    }

    /// If all uses are "analysable", returns the blocks in self.region containing uses.
    /// Otherwise, returns `None`.
    fn use_blocks_in_region(&self, ctx: &Context, value: Value) -> Option<BitSet> {
        let mut use_blocks = BitSet::default();
        for r#use in value.uses(ctx) {
            let Some(user_block) = r#use.user_op().deref(ctx).get_parent_block() else {
                // We don't know where the user op is, hence unanalysable
                return None;
            };
            let Some(ancestor) =
                find_ancestor_block_of_block_in_region(ctx, user_block, self.region)
            else {
                // Use in a different region, hence unanalysable
                return None;
            };
            let Some(use_idx) = self.block_index(ancestor) else {
                // Use in a block not reachable from entry, we can ignore the use
                continue;
            };
            use_blocks.insert(use_idx);
        }
        Some(use_blocks)
    }
}

impl RegionLiveness for LivenessTq {
    fn precompute(
        ctx: &Context,
        region: Ptr<Region>,
        dom_tree: &DomTree<Ptr<Region>, Context>,
    ) -> Self {
        Self::new(ctx, region, dom_tree)
    }

    fn is_live_in_at_block(
        &self,
        ctx: &Context,
        value: Value,
        query_block: Ptr<BasicBlock>,
    ) -> bool {
        let def_block = value
            .get_parent_block(ctx)
            .expect("Value definition must be in a block for liveness queries");

        assert!(
            query_block.deref(ctx).get_parent_region() == Some(self.region)
                && def_block.deref(ctx).get_parent_region() == Some(self.region),
            "Query and definition blocks must be in the same region for liveness queries"
        );

        let (Some(def_idx), Some(query_idx)) =
            (self.block_index(def_block), self.block_index(query_block))
        else {
            // Definition / Query block not found in the region's DFS traversal: not reachable.
            return false;
        };

        let Some(use_blocks) = self.use_blocks_in_region(ctx, value) else {
            // If there are unanalysable uses, conservatively assume the value is live-in.
            return true;
        };

        if !self.sdom_tree[def_idx].contains(query_idx) || use_blocks.is_empty() {
            // If there's no use, or the definition doesn't dominate the query block,
            // then the value isn't live.
            return false;
        }

        // T(q, a) = T(q) intersect strict dominators of def(a).
        let t_q_a = &self.tq_sets[query_idx] & &self.sdom_tree[def_idx];

        // Section 4.1
        if self.is_reducible {
            // Find the node in t_q_a that dominates all others (Lemma 3).
            let all_dominator = t_q_a
                .iter()
                .reduce(|dom1, dom2| {
                    if self.sdom_tree[dom1].contains(dom2) {
                        dom1
                    } else {
                        dom2
                    }
                })
                .expect("t_q_a cannot be empty since it contains at least the query block itself");
            return !(&self.reduced_reachability[all_dominator] & &use_blocks).is_empty();
        }

        // Check if any block in T(q, a) reduced reaches a use block.
        t_q_a
            .iter()
            .any(|t_idx| !(&self.reduced_reachability[t_idx] & &use_blocks).is_empty())
    }

    fn is_live_out_of_block(
        &self,
        ctx: &Context,
        value: Value,
        query_block: Ptr<BasicBlock>,
    ) -> bool {
        let def_block = value
            .get_parent_block(ctx)
            .expect("Value definition must be in a block for liveness queries");

        assert!(
            query_block.deref(ctx).get_parent_region() == Some(self.region)
                && def_block.deref(ctx).get_parent_region() == Some(self.region),
            "Query and definition blocks must be in the same region for liveness queries"
        );

        let (Some(def_idx), Some(query_idx)) =
            (self.block_index(def_block), self.block_index(query_block))
        else {
            // Definition / Query block not found in the region's DFS traversal: not reachable.
            return false;
        };

        let Some(use_blocks) = self.use_blocks_in_region(ctx, value) else {
            // If there are unanalysable uses, conservatively assume the value is live-out.
            return true;
        };

        // If we're querying for live-out at the definition block,
        // the variable is live-out IFF there is least one use in a different block.
        if def_block == query_block {
            return use_blocks.iter().any(|u_idx| u_idx != query_idx);
        }

        if !self.sdom_tree[def_idx].contains(query_idx) || use_blocks.is_empty() {
            // If there's no use, or the definition doesn't dominate the query block,
            // then the value isn't live.
            return false;
        }

        // T(q, a) = T(q) intersect strict dominators of def(a).
        let mut t_q_a: BitSet = (&self.tq_sets[query_idx] & &self.sdom_tree[def_idx]).into();

        // If q is in t_q_a and q is not a back-edge target. This is a special case inside the loop
        // in the paper which we've moved outside for efficiency.
        if t_q_a.contains(query_idx) && !self.back_edge_targets.contains(query_idx) {
            let uses_m_a: BitSet =
                (&use_blocks - &[query_idx].into_iter().collect::<BitSet>()).into();
            if !(&self.reduced_reachability[query_idx] & &uses_m_a).is_empty() {
                return true;
            }
            t_q_a.remove(query_idx);
        }

        // Check if any block in T(q, a) reduced reaches a use block.
        t_q_a
            .iter()
            .any(|t_idx| !(&self.reduced_reachability[t_idx] & &use_blocks).is_empty())
    }
}

/// Answer liveness queries for values in a region.
pub trait RegionLiveness {
    /// Precompute information for `region` and return query interface.
    fn precompute(
        ctx: &Context,
        region: Ptr<Region>,
        dom_tree: &DomTree<Ptr<Region>, Context>,
    ) -> Self;

    /// Is `value` live-in at the start of `query_block`?
    /// `value`'s definition block and `query_block` must both be in `Self`'s region.
    /// May conservatively return "live" for [Value]s with uses outside the region.
    fn is_live_in_at_block(
        &self,
        ctx: &Context,
        value: Value,
        query_block: Ptr<BasicBlock>,
    ) -> bool;

    /// Is `value` live-out at the end of `query_block`?
    /// `value`'s definition block and `query_block` must both be in `Self`'s region.
    /// May conservatively return "live" for [Value]s with uses outside the region.
    fn is_live_out_of_block(
        &self,
        ctx: &Context,
        value: Value,
        query_block: Ptr<BasicBlock>,
    ) -> bool;
}

/// Fast answers liveness queries, caching liveness pre-computation for regions.
pub struct Liveness<T: RegionLiveness> {
    regions: HMap<Ptr<Region>, T>,
}

impl<T: RegionLiveness> Default for Liveness<T> {
    fn default() -> Self {
        Self {
            regions: HMap::default(),
        }
    }
}

impl<T: RegionLiveness + 'static> Analysis for Liveness<T> {
    fn name(&self) -> &str {
        "liveness"
    }

    fn compute(
        op: Ptr<crate::operation::Operation>,
        ctx: &Context,
        analyses: &mut AnalysisManager,
    ) -> Result<Self>
    where
        Self: Sized,
    {
        let mut liveness = Self::default();
        let mut dom_info = analyses.get_analysis_mut::<DomInfo>(op, ctx)?;
        // Precompute liveness for the top-level regions of the operation.
        for region in op.deref(ctx).regions() {
            liveness.get_region_info(ctx, &mut dom_info, region);
        }
        Ok(liveness)
    }
}

impl<T: RegionLiveness> Liveness<T> {
    fn get_region_info(
        &mut self,
        ctx: &Context,
        dom_info: &mut DomInfo,
        region: Ptr<Region>,
    ) -> &T {
        let dom_tree = dom_info.get_dom_tree(ctx, region);
        self.regions
            .entry(region)
            .or_insert_with(|| T::precompute(ctx, region, dom_tree))
    }

    fn has_use_in_region_subtree(ctx: &Context, value: Value, region: Ptr<Region>) -> bool {
        value
            .uses(ctx)
            .iter()
            .any(|r#use| find_ancestor_op_of_op_in_region(ctx, r#use.user_op(), region).is_some())
    }

    /// Are there any uses of `value` in the same block after `point`?
    /// The uses could be nested within regions inside the operations in the block.
    fn has_local_use_after_point(ctx: &Context, value: Value, point: OpInsertionPoint) -> bool {
        let point_block = point
            .get_insertion_block(ctx)
            .expect("Query point must be within a block for local use check");

        let user_ops_in_point_block: HSet<_> = value
            .uses(ctx)
            .iter()
            .filter_map(|r#use| find_ancestor_op_of_op_in_block(ctx, r#use.user_op(), point_block))
            .collect();

        let op_iter = match point {
            OpInsertionPoint::BeforeOperation(op) => Some(op),
            OpInsertionPoint::AfterOperation(op) => op.deref(ctx).get_next(),
            OpInsertionPoint::AtBlockStart(block) => block.deref(ctx).get_head(),
            OpInsertionPoint::AtBlockEnd(_block) => None,
            OpInsertionPoint::Unset => panic!("Insertion point must be set for local use check"),
        };

        core::iter::successors(op_iter, |op| op.deref(ctx).get_next())
            .any(|op| user_ops_in_point_block.contains(&op))
    }

    /// For a `point` in a region of `op`,
    /// and `value` defined in a region containing `op`,
    /// determine if `value` is live at `point`.
    ///
    /// Returns [None] if `op` does not implement [RegionBranchOpInterface].
    ///
    // `value` is reported as live at `point` if one of these is true:
    // 1. `value` has a use in the region that contains `point`, or in a region reachable from it.
    // 2. An edge from this region or a reachable region reads `value`.
    // 3. `value` is live after `op`.
    fn is_live_in_region_branch_op(
        &mut self,
        ctx: &Context,
        dom_info: &mut DomInfo,
        op_order: &mut OpOrderAnalysis,
        value: Value,
        point: OpInsertionPoint,
        op: Ptr<Operation>,
    ) -> Option<bool> {
        let op_dyn = Operation::get_op_dyn(op, ctx);
        let region_branch = op_cast::<dyn RegionBranchOpInterface>(op_dyn.as_ref())?;
        if !dom_info.value_strictly_dominates_op(ctx, op_order, value, op) {
            // If the value doesn't dominate the operation, it can't be live inside it.
            return Some(false);
        }
        let query_block = point
            .get_insertion_block(ctx)
            .expect("Query point must be within a block");

        // The region of `op` that contains `point`.
        let region = op
            .deref(ctx)
            .regions()
            .find(|&region| {
                find_ancestor_block_of_block_in_region(ctx, query_block, region).is_some()
            })
            .expect("`op` must contain the query point");

        let reachable_regions: Vec<_> = core::iter::once(region)
            .chain(region_branch.reachable_regions(ctx, region))
            .collect();

        // Rule 1: A use in `region`, or in a region reachable from it.
        if reachable_regions
            .iter()
            .any(|&reachable_region| Self::has_use_in_region_subtree(ctx, value, reachable_region))
        {
            return Some(true);
        }

        // Rule 2: An edge from this region or a reachable region reads `value`.
        if reachable_regions.iter().any(|&source_region| {
            region_branch
                .operands_read_from_region(ctx, source_region)
                .iter()
                .any(|operand| operand.get_def(ctx) == value)
        }) {
            return Some(true);
        }

        // Rule 3: Live after `op`.
        Some(self.is_live_at_point(
            ctx,
            dom_info,
            op_order,
            value,
            OpInsertionPoint::AfterOperation(op),
        ))
    }

    /// Is `value` live at a program point?
    pub fn is_live_at_point(
        &mut self,
        ctx: &Context,
        dom_info: &mut DomInfo,
        op_order: &mut OpOrderAnalysis,
        value: Value,
        point: OpInsertionPoint,
    ) -> bool {
        let Some(def_block) = value.get_parent_block(ctx) else {
            // If the definition is not in a block, the value can't be live anywhere that we can check.
            return false;
        };
        let Some(query_block) = point.get_insertion_block(ctx) else {
            // If we don't even know where the query point is, we can't answer the query
            return false;
        };

        let (Some(def_region), Some(query_region)) = (
            def_block.deref(ctx).get_parent_region(),
            query_block.deref(ctx).get_parent_region(),
        ) else {
            // The definition or the query is in an orphan block.

            // If the query block is the same as the definition block, we can check for local uses.
            if def_block == query_block {
                return Self::has_local_use_after_point(ctx, value, point);
            }

            // If query_block is nested within def_block, we can find its ancestor op
            // in def_block, and check for local uses from there.
            let mut query_ancestor_op_opt = query_block.deref(ctx).get_parent_op(ctx);
            while let Some(query_ancestor_op) = query_ancestor_op_opt {
                let query_ancestor_block_opt = query_ancestor_op.deref(ctx).get_parent_block();
                let Some(query_ancestor_block) = query_ancestor_block_opt else {
                    // The query block isn't nested within the definition block.
                    // There's no way to reach the query block from the definition.
                    return false;
                };
                if query_ancestor_block == def_block {
                    return Self::has_local_use_after_point(
                        ctx,
                        value,
                        OpInsertionPoint::BeforeOperation(query_ancestor_op),
                    );
                } else {
                    query_ancestor_op_opt = query_ancestor_op.deref(ctx).get_parent_op(ctx);
                }
            }
            // The query block isn't nested within the definition block.
            return false;
        };

        let point_in_def_region = {
            if query_region != def_region {
                let query_parent = query_region.deref(ctx).get_parent_op();
                let Some(query_op_in_def_region) =
                    find_ancestor_op_of_op_in_region(ctx, query_parent, def_region)
                else {
                    // If the query point is outside of our definition region,
                    // there is no path from the definition to the query block.
                    return false;
                };
                if let Some(live) = self.is_live_in_region_branch_op(
                    ctx,
                    dom_info,
                    op_order,
                    value,
                    point,
                    query_op_in_def_region,
                ) {
                    return live;
                }
                if Self::has_use_in_region_subtree(ctx, value, query_region) {
                    // A use inside a queried nested region implies, conservatively,
                    // that the value is live throughout that region.
                    return true;
                } else {
                    // We can treat the query as being right before this operation in the definition region.
                    // It is live at the original query point in the nested region IFF it is live here.
                    OpInsertionPoint::BeforeOperation(query_op_in_def_region)
                }
            } else {
                // Query point is in the same region as the definition, we can query directly.
                point
            }
        };

        match point_in_def_region {
            OpInsertionPoint::Unset => panic!("Insertion point must be set for liveness query"),
            OpInsertionPoint::AtBlockStart(query_block) => {
                let info = self.get_region_info(ctx, dom_info, def_region);
                info.is_live_in_at_block(ctx, value, query_block)
            }
            OpInsertionPoint::AtBlockEnd(query_block) => {
                let info = self.get_region_info(ctx, dom_info, def_region);
                info.is_live_out_of_block(ctx, value, query_block)
            }
            OpInsertionPoint::BeforeOperation(op) => {
                if !dom_info.value_strictly_dominates_op(ctx, op_order, value, op) {
                    // If the value doesn't dominate the operation, it can't be live before it
                    return false;
                }
                if Self::has_local_use_after_point(ctx, value, point_in_def_region) {
                    return true;
                }
                // It isn't used locally in this block, check for after the block.
                let info = self.get_region_info(ctx, dom_info, def_region);
                let query_block = op.deref(ctx).get_parent_block().expect(
                    "Operations in the definition region must be in blocks for liveness queries",
                );
                info.is_live_out_of_block(ctx, value, query_block)
            }
            OpInsertionPoint::AfterOperation(op) => {
                // Since the query is for liveness **after** this operation,
                // if **this** operation is defining the value, then it automatically
                // dominates the next operation (i.e., OpInsertionPoint::AfterOperation(op)).
                // Without this extra check, `value_strictly_dominates_op` would return false
                // and we would end up incorrectly reporting that the value is not live after.
                if let DefiningEntity::Op(value_def_op) = value.defining_entity()
                    && value_def_op != op
                    && !dom_info.value_strictly_dominates_op(ctx, op_order, value, op)
                {
                    // If the value doesn't dominate the operation, it can't be live after it
                    return false;
                }
                if Self::has_local_use_after_point(ctx, value, point_in_def_region) {
                    return true;
                }
                // It isn't used locally in this block, check for after the block.
                let info = self.get_region_info(ctx, dom_info, def_region);
                let query_block = op.deref(ctx).get_parent_block().expect(
                    "Operations in the definition region must be in blocks for liveness queries",
                );
                info.is_live_out_of_block(ctx, value, query_block)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analyses::{liveness::LivenessTq, relative_order::OpOrderAnalysis},
        basic_block::BasicBlock,
        builtin::{
            op_interfaces::{
                IsTerminatorInterface, OneRegionInterface, RegionBranchOpInterface,
                RegionBranchPoint, RegionEdge, RegionSuccessor, SingleBlockRegionInterface,
            },
            ops::{FuncOp, ModuleOp},
            types::{FunctionType, IntegerType, Signedness},
        },
        context::{Context, Ptr},
        derive::{op_interface_impl, pliron_op},
        graph::dominance::DomInfo,
        ident,
        irbuild::inserter::OpInsertionPoint,
        op::Op,
        operation::Operation,
        pass::AnalysisManager,
        region::Region,
        value::Value,
    };

    #[pliron_op(name = "test.liveness_node", format, verifier = "succ")]
    struct NodeOp;

    #[pliron_op(
        name = "test.liveness_br",
        format,
        interfaces = [IsTerminatorInterface],
        verifier = "succ",
    )]
    struct BrOp;

    fn new_test_func(ctx: &mut Context, name: &str) -> (FuncOp, Ptr<BasicBlock>) {
        let module = ModuleOp::new(ctx, ident!("test_liveness_mod"));
        let func_ty = FunctionType::get(ctx, vec![], vec![]);
        let func = FuncOp::new(ctx, name.try_into().unwrap(), func_ty);
        module.append_operation(ctx, func.get_operation(), 0);
        (func, func.get_entry_block(ctx))
    }

    fn append_block(ctx: &mut Context, func: &FuncOp) -> Ptr<BasicBlock> {
        let block = BasicBlock::new(ctx, None, vec![]);
        block.insert_at_back(func.get_region(ctx), ctx);
        block
    }

    fn insert_def(ctx: &mut Context, block: Ptr<BasicBlock>) -> (Ptr<Operation>, Value) {
        let i64_ty = IntegerType::get(ctx, 64, Signedness::Signed);
        let def_op = Operation::new(
            ctx,
            NodeOp::get_concrete_op_info(),
            vec![i64_ty.into()],
            vec![],
            vec![],
            0,
        );
        def_op.insert_at_back(block, ctx);
        let value = def_op.deref(ctx).get_result(0);
        (def_op, value)
    }

    fn insert_use(ctx: &mut Context, block: Ptr<BasicBlock>, value: Value) -> Ptr<Operation> {
        let use_op = Operation::new(
            ctx,
            NodeOp::get_concrete_op_info(),
            vec![],
            vec![value],
            vec![],
            0,
        );
        use_op.insert_at_back(block, ctx);
        use_op
    }

    fn insert_br(ctx: &mut Context, block: Ptr<BasicBlock>, succs: Vec<Ptr<BasicBlock>>) {
        let br_op = Operation::new(ctx, BrOp::get_concrete_op_info(), vec![], vec![], succs, 0);
        br_op.insert_at_back(block, ctx);
    }

    fn insert_region_holder_with_block(
        ctx: &mut Context,
        block: Ptr<BasicBlock>,
    ) -> (Ptr<Operation>, Ptr<Region>, Ptr<BasicBlock>) {
        let holder = Operation::new(
            ctx,
            NodeOp::get_concrete_op_info(),
            vec![],
            vec![],
            vec![],
            1,
        );
        holder.insert_at_back(block, ctx);
        let region = holder.deref(ctx).get_region(0);
        let inner_block = BasicBlock::new(ctx, None, vec![]);
        inner_block.insert_at_back(region, ctx);
        (holder, region, inner_block)
    }

    /// A loop
    /// - operand 0 is the initial value of body argument 0.
    /// - operand 1 is read on entry and after the exit region (it flows nowhere).
    /// - operand 2 is the initial value of body argument 1.
    ///   The op reads it again on the back edge.
    /// - The back edge also lists operand 0 of the body's tail terminator as a read.
    /// - The body's tail terminator passes its two operands back to the body arguments,
    ///   or enters the exit region.
    /// - The exit region's tail terminator exits the op.
    #[pliron_op(name = "test.liveness_loop", format, verifier = "succ")]
    struct LoopOp;

    /// An `if`
    /// - control enters one of its two regions
    /// - each region's tail terminator exits the op.
    /// - No values flow.
    /// - Operand 0 is read on entry.
    /// - Operand 1 is read only on the edge out of the first region.
    #[pliron_op(name = "test.liveness_if", format, verifier = "succ")]
    struct IfOp;

    /// The terminator of the last block of `region`.
    fn tail_terminator(ctx: &Context, region: Ptr<Region>) -> Ptr<Operation> {
        let tail = region.deref(ctx).get_tail().unwrap();
        tail.deref(ctx).get_tail().unwrap()
    }

    #[op_interface_impl]
    impl RegionBranchOpInterface for LoopOp {
        fn verify_region_edges_layout(&self, _ctx: &Context) -> crate::result::Result<()> {
            Ok(())
        }

        fn region_edges(&self, ctx: &Context) -> Vec<RegionEdge> {
            let op = self.get_operation();
            let body = op.deref(ctx).get_region(0);
            let exit = op.deref(ctx).get_region(1);
            let entry = body.deref(ctx).get_head().unwrap();
            let body_args = [
                entry.deref(ctx).get_argument(0),
                entry.deref(ctx).get_argument(1),
            ];
            let terminator = tail_terminator(ctx, body);
            // Pair operands of `user` with the body arguments.
            let flows_from = |user: Ptr<Operation>, operands: [usize; 2]| {
                operands
                    .into_iter()
                    .zip(body_args)
                    .map(|(operand, arg)| (user.deref(ctx).get_operand_as_use(operand), arg))
                    .collect()
            };
            vec![
                RegionEdge {
                    from: RegionBranchPoint::Parent,
                    to: RegionSuccessor::Region(body),
                    flows: flows_from(op, [0, 2]),
                    reads: vec![
                        op.deref(ctx).get_operand_as_use(0),
                        op.deref(ctx).get_operand_as_use(1),
                    ],
                },
                RegionEdge {
                    from: RegionBranchPoint::Parent,
                    to: RegionSuccessor::After,
                    flows: vec![],
                    reads: vec![
                        op.deref(ctx).get_operand_as_use(0),
                        op.deref(ctx).get_operand_as_use(1),
                    ],
                },
                RegionEdge {
                    from: RegionBranchPoint::Terminator(terminator),
                    to: RegionSuccessor::Region(body),
                    flows: flows_from(terminator, [0, 1]),
                    reads: vec![
                        op.deref(ctx).get_operand_as_use(2),
                        terminator.deref(ctx).get_operand_as_use(0),
                    ],
                },
                RegionEdge {
                    from: RegionBranchPoint::Terminator(terminator),
                    to: RegionSuccessor::Region(exit),
                    flows: vec![],
                    reads: vec![],
                },
                RegionEdge {
                    from: RegionBranchPoint::Terminator(tail_terminator(ctx, exit)),
                    to: RegionSuccessor::After,
                    flows: vec![],
                    reads: vec![op.deref(ctx).get_operand_as_use(1)],
                },
            ]
        }
    }

    #[op_interface_impl]
    impl RegionBranchOpInterface for IfOp {
        fn verify_region_edges_layout(&self, _ctx: &Context) -> crate::result::Result<()> {
            Ok(())
        }

        fn region_edges(&self, ctx: &Context) -> Vec<RegionEdge> {
            let op = self.get_operation();
            let mut edges = Vec::new();
            for region in op.deref(ctx).regions() {
                edges.push(RegionEdge {
                    from: RegionBranchPoint::Parent,
                    to: RegionSuccessor::Region(region),
                    flows: vec![],
                    reads: vec![op.deref(ctx).get_operand_as_use(0)],
                });
                edges.push(RegionEdge {
                    from: RegionBranchPoint::Terminator(tail_terminator(ctx, region)),
                    to: RegionSuccessor::After,
                    flows: vec![],
                    reads: if region == op.deref(ctx).get_region(0) {
                        vec![op.deref(ctx).get_operand_as_use(1)]
                    } else {
                        vec![]
                    },
                });
            }
            edges
        }
    }

    /// Compute liveness and dominance for `func`, and check `checks`.
    fn check_liveness(ctx: &Context, func: &FuncOp, checks: &[(Value, OpInsertionPoint, bool)]) {
        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");
        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();
        for (i, (value, point, expected)) in checks.iter().enumerate() {
            assert_eq!(
                liveness.is_live_at_point(ctx, &mut dom_info, &mut op_order, *value, *point),
                *expected,
                "check {i}"
            );
        }
    }

    /// Inside a loop body, a value must be live if
    /// - the body uses it (the body runs again),
    /// - an edge from the body or a reachable region reads it,
    /// - if it is used after the loop.
    ///
    /// A value that is only an initial value of the loop must not be live.
    #[test]
    fn liveness_region_branch_loop() {
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "region_branch_loop");
        let i64_ty = IntegerType::get(ctx, 64, Signedness::Signed);

        let (_, init) = insert_def(ctx, entry);
        let (_, bound) = insert_def(ctx, entry);
        let (_, reread_init) = insert_def(ctx, entry);
        let (_, in_body) = insert_def(ctx, entry);
        let (_, after) = insert_def(ctx, entry);

        let loop_op = Operation::new(
            ctx,
            LoopOp::get_concrete_op_info(),
            vec![],
            vec![init, bound, reread_init],
            vec![],
            2,
        );
        loop_op.insert_at_back(entry, ctx);
        let body = BasicBlock::new(ctx, None, vec![i64_ty.into(), i64_ty.into()]);
        body.insert_at_back(loop_op.deref(ctx).get_region(0), ctx);
        let body_args = body.deref(ctx).arguments().collect::<Vec<_>>();
        insert_use(ctx, body, in_body);
        let terminator = Operation::new(
            ctx,
            BrOp::get_concrete_op_info(),
            vec![],
            body_args.clone(),
            vec![],
            0,
        );
        terminator.insert_at_back(body, ctx);
        let exit = BasicBlock::new(ctx, None, vec![]);
        exit.insert_at_back(loop_op.deref(ctx).get_region(1), ctx);
        insert_br(ctx, exit, vec![]);
        insert_use(ctx, entry, after);

        let op_dyn = Operation::get_op_dyn(loop_op, ctx);
        <LoopOp as RegionBranchOpInterface>::verify(op_dyn.as_ref(), ctx).unwrap();
        let branch = op_cast::<dyn RegionBranchOpInterface>(op_dyn.as_ref()).unwrap();
        let read_values = |reads: Vec<crate::value::Use<Value>>| {
            reads
                .into_iter()
                .map(|operand| operand.get_def(ctx))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read_values(branch.operands_read_from(ctx, RegionBranchPoint::Parent)),
            vec![init, bound]
        );
        assert_eq!(
            read_values(branch.operands_read_from(ctx, RegionBranchPoint::Terminator(terminator))),
            vec![reread_init, body_args[0]]
        );
        assert_eq!(
            read_values(branch.operands_read_to(ctx, RegionSuccessor::After)),
            vec![init, bound]
        );
        assert_eq!(
            read_values(branch.operands_read_from_region(ctx, loop_op.deref(ctx).get_region(0))),
            vec![reread_init, body_args[0]]
        );

        let start = OpInsertionPoint::AtBlockStart(body);
        let end = OpInsertionPoint::BeforeOperation(terminator);
        check_liveness(
            ctx,
            &func,
            &[
                (init, start, false),
                // The bound is read after the reachable exit region.
                (bound, start, true),
                (bound, end, true),
                (bound, OpInsertionPoint::AtBlockStart(exit), true),
                (bound, OpInsertionPoint::AtBlockEnd(exit), true),
                (reread_init, OpInsertionPoint::AtBlockStart(exit), false),
                (in_body, OpInsertionPoint::AtBlockStart(exit), false),
                // It flows into the body, and the loop also reads it later.
                (reread_init, start, true),
                (in_body, start, true),
                // The use is before this point, but the body runs again.
                (in_body, end, true),
                (after, start, true),
            ],
        );
    }

    /// A use in one region of an `if` must not make a value live in the other region.
    #[test]
    fn liveness_region_branch_if() {
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "region_branch_if");

        let (_, in_else) = insert_def(ctx, entry);
        let (_, condition) = insert_def(ctx, entry);
        let (_, after_then) = insert_def(ctx, entry);

        let if_op = Operation::new(
            ctx,
            IfOp::get_concrete_op_info(),
            vec![],
            vec![condition, after_then],
            vec![],
            2,
        );
        if_op.insert_at_back(entry, ctx);
        let then_block = BasicBlock::new(ctx, None, vec![]);
        then_block.insert_at_back(if_op.deref(ctx).get_region(0), ctx);
        insert_br(ctx, then_block, vec![]);
        let else_block = BasicBlock::new(ctx, None, vec![]);
        else_block.insert_at_back(if_op.deref(ctx).get_region(1), ctx);
        insert_use(ctx, else_block, in_else);
        insert_br(ctx, else_block, vec![]);

        check_liveness(
            ctx,
            &func,
            &[
                (in_else, OpInsertionPoint::AtBlockStart(then_block), false),
                (in_else, OpInsertionPoint::AtBlockStart(else_block), true),
                (condition, OpInsertionPoint::AtBlockStart(then_block), false),
                (condition, OpInsertionPoint::AtBlockStart(else_block), false),
                (after_then, OpInsertionPoint::AtBlockStart(then_block), true),
                (
                    after_then,
                    OpInsertionPoint::AtBlockStart(else_block),
                    false,
                ),
            ],
        );
    }

    #[test]
    fn liveness_reducible_loop_blocks() {
        // CFG:
        // entry -> header
        // header -> body, exit
        // body -> header
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "reducible_loop");
        let header = append_block(ctx, &func);
        let body = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        insert_use(ctx, body, val);

        insert_br(ctx, entry, vec![header]);
        insert_br(ctx, header, vec![body, exit]);
        insert_br(ctx, body, vec![header]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(header)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(header)
        ));
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(exit)
        ));
    }

    #[test]
    fn liveness_insertion_points_and_def_block_live_out() {
        // Single block with local use only.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "single_block_local_use");

        let (def_op, val) = insert_def(ctx, entry);
        let use_op = insert_use(ctx, entry, val);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // Special-case in Algorithm 2: live-out at def block only if used outside def block.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(entry)
        ));

        // Before defining op is never live; after defining op it is live because of local use.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(def_op),
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(def_op),
        ));

        // Before use in same block, the value should be live.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(use_op),
        ));
    }

    #[test]
    fn liveness_irreducible_cfg_corner_case() {
        // Irreducible shape (multi-entry SCC {a, c}):
        // entry -> a, b
        // a -> c
        // b -> c
        // c -> a, exit
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "irreducible");
        let a = append_block(ctx, &func);
        let b = append_block(ctx, &func);
        let c = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        insert_use(ctx, c, val);

        insert_br(ctx, entry, vec![a, b]);
        insert_br(ctx, a, vec![c]);
        insert_br(ctx, b, vec![c]);
        insert_br(ctx, c, vec![a, exit]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // Dominated by entry and reaches use through irreducible SCC.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(b)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(b)
        ));

        // Use is not reachable from exit.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(exit)
        ));
    }

    #[test]
    fn liveness_self_loop_is_reducible() {
        // CFG with a self-loop on `header` (header -> header back edge).
        // This is reducible (target dominates source reflexively).
        // entry -> header -> exit
        //          header -> header  (self-loop)
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "self_loop");
        let header = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        insert_use(ctx, header, val);

        insert_br(ctx, entry, vec![header]);
        insert_br(ctx, header, vec![header, exit]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // val is defined in entry and used in header, so it is live-in at header.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(header)
        ));
        // Not live past header (no use in exit).
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(exit)
        ));

        // Verify the CFG was treated as reducible (fast path exercised).
        let def_region = entry.deref(ctx).get_parent_region().unwrap();
        let info = liveness.get_region_info(ctx, &mut dom_info, def_region);
        assert!(
            info.is_reducible,
            "Self-loop CFG must be classified as reducible"
        );
    }

    #[test]
    fn liveness_dead_value_no_uses() {
        // Val is defined but never used. All liveness queries must return false,
        // exercising the `use_blocks.is_empty()` early-exit path in the algorithms.
        // CFG: entry -> successor (so entry sdom-dominates successor)
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "dead_value");
        let successor = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        // No uses of `val`.

        insert_br(ctx, entry, vec![successor]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // query block is dominated by def block — exercises use_blocks.is_empty() path.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(successor)
        ));
        // def == query block, no uses anywhere.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(entry)
        ));
    }

    #[test]
    fn liveness_def_not_dominating_query_diamond() {
        // - Diamond CFG: entry -> {left, right} -> merge.
        // - Val is defined and used locally in `left`.
        // - Querying liveness at `right` and `entry` (neither of which is dominated by `left`)
        //   exercises the `!sdom_tree[def_idx].contains(query_idx)` early-exit path.
        // - `entry` also branches to 32 empty `extra` blocks.
        //   `union_all` (calling `hi_sparse_bitset`) must handle many sets.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "diamond");
        let left = append_block(ctx, &func);
        let right = append_block(ctx, &func);
        let merge = append_block(ctx, &func);
        let extras: Vec<_> = Vec::from_fn(32, |_| append_block(ctx, &func));

        let (_def_op, val) = insert_def(ctx, left);
        // Local use in `left` — SSA dominance is satisfied (def dominates its own block).
        insert_use(ctx, left, val);

        insert_br(
            ctx,
            entry,
            [left, right].into_iter().chain(extras.clone()).collect(),
        );
        insert_br(ctx, left, vec![merge]);
        insert_br(ctx, right, vec![merge]);
        for extra in extras {
            insert_br(ctx, extra, vec![merge]);
        }

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // `left` does not dominate `right` — early exit fires, must be false.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(right)
        ));
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(right)
        ));
        // `left` does not dominate `entry` — early exit fires, must be false.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(entry)
        ));
        // Local use only in `left`, not live-out past `left`.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(left)
        ));
    }

    #[test]
    fn liveness_live_out_false_when_only_use_at_query_block() {
        // CFG: entry -> a -> exit.
        // Val is defined in `entry` and used only in `a`.
        // is_live_out_block(val, a) must be false: exercises the branch where q ∈ T(q,a)
        // but q is NOT a back-edge target, so uses at q are stripped, leaving no reachable use.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "use_at_query_only");
        let a = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        insert_use(ctx, a, val);

        insert_br(ctx, entry, vec![a]);
        insert_br(ctx, a, vec![exit]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(a)
        ));
        // Only use is in `a` itself — not live-out past the end of `a`.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(a)
        ));
        // Also live-out at entry since `a` (a different block) uses it.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(entry)
        ));
    }

    #[test]
    fn liveness_loop_use_in_header_back_edge_target() {
        // CFG: entry -> header -> {body, exit}; body -> header.
        // Val is defined in `entry` and used in `header` (the loop header, which is a back-edge
        // target). This exercises the is_live_out_block path where q IS a back-edge target so
        // uses at q are NOT stripped — the only use is at the query block, but since q is a
        // loop header there is a non-trivial path from q back to itself, making val live-out.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "loop_header_use");
        let header = append_block(ctx, &func);
        let body = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        // Use is in `header` only (the back-edge target).
        insert_use(ctx, header, val);

        insert_br(ctx, entry, vec![header]);
        insert_br(ctx, header, vec![body, exit]);
        insert_br(ctx, body, vec![header]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(header)
        ));
        // val is live-in at body because body -> header and header uses val.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(body)
        ));
        // header is a back-edge target: live-out because the loop can re-execute header.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(header)
        ));
        // val is NOT live-in at exit since there's no use reachable from exit.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(exit)
        ));
    }

    #[test]
    fn liveness_nested_region_use_is_live_throughout_that_region() {
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "nested_region_use_live_throughout");

        let (_def_op, val) = insert_def(ctx, entry);

        let (_holder_1, _region_1, inner_1) = insert_region_holder_with_block(ctx, entry);
        let (_holder_2, _region_2, inner_2) = insert_region_holder_with_block(ctx, entry);

        let inner_use = insert_use(ctx, inner_1, val);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // Querying inside the nested region that contains a use should report live throughout.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(inner_1)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(inner_1)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(inner_use)
        ));

        // A sibling nested region with no uses should not be forced live.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(inner_2)
        ));
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(inner_2)
        ));
    }

    #[test]
    fn liveness_local_nested_use_in_def_block() {
        // Block layout: entry = [def_op, holder_op (inner_block: [use_op]), later_op, br]
        // The only use of `val` is inside a nested region (inner_block) owned by `holder_op`,
        // which itself lives in the def block. This exercises the improved
        // `has_local_use_after_point` which maps uses through `find_ancestor_op_of_op_in_block`.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "local_nested_use_def_block");
        let exit = append_block(ctx, &func);

        let (def_op, val) = insert_def(ctx, entry);
        let (holder_op, _region, inner_block) = insert_region_holder_with_block(ctx, entry);
        insert_use(ctx, inner_block, val);
        let later_op = insert_use(ctx, entry, val); // a second use after the holder, so there's something to query against
        insert_br(ctx, entry, vec![exit]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // Before the holder: val is live because the nested use is in the suffix.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(holder_op)
        ));
        // After def_op: val is live (nested use ahead).
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(def_op)
        ));
        // Before def_op: val is not yet defined, never live.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(def_op)
        ));
        // After holder_op: nested use has been consumed, but later_op still uses val directly.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(holder_op)
        ));
        // After later_op (the last use): val is dead.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(later_op)
        ));
    }

    #[test]
    fn liveness_local_nested_use_in_successor_block() {
        // CFG: entry -> a -> exit.
        // def in entry, only use inside a nested region owned by an op in `a`.
        // Exercises `has_local_use_after_point` when the query point is in a block other
        // than def_block, and the only local use is nested inside a later op in that block.
        let ctx = &mut Context::new();
        let (func, entry) = new_test_func(ctx, "local_nested_use_successor_block");
        let a = append_block(ctx, &func);
        let exit = append_block(ctx, &func);

        let (_def_op, val) = insert_def(ctx, entry);
        // In block `a`: op_before_holder, then holder (nested use inside), then br.
        let op_before_holder = insert_use(ctx, a, val); // a direct use — kept to have something at AtBlockStart
        let (holder_op, _region, inner_block) = insert_region_holder_with_block(ctx, a);
        insert_use(ctx, inner_block, val);
        insert_br(ctx, entry, vec![a]);
        insert_br(ctx, a, vec![exit]);

        let mut analysis_manager = AnalysisManager::default();
        analysis_manager
            .compute_analysis::<Liveness<LivenessTq>>(func.get_operation(), ctx)
            .expect("Liveness analysis must compute successfully");
        analysis_manager
            .compute_analysis::<DomInfo>(func.get_operation(), ctx)
            .expect("DomInfo analysis must compute successfully");

        let mut liveness = analysis_manager
            .try_get_analysis_mut::<Liveness<LivenessTq>>(func.get_operation())
            .unwrap();
        let mut dom_info = analysis_manager
            .try_get_analysis_mut::<DomInfo>(func.get_operation())
            .unwrap();
        let mut op_order = OpOrderAnalysis::default();

        // Live at start of `a` (uses exist in `a`'s subtree).
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(a)
        ));
        // Before holder: nested use is still in the suffix, so val is live.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(holder_op)
        ));
        // After op_before_holder: nested use (inside holder) is still ahead.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(op_before_holder)
        ));
        // After holder: the nested use (and the direct use in op_before_holder) are both
        // consumed; no further uses in `a`. val is dead.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(holder_op)
        ));
        // val is not live at start of exit (no reachable use from exit).
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(exit)
        ));
    }

    #[test]
    fn liveness_orphan_def_block_query_in_same_block() {
        // def_block is an orphan (not attached to any region).
        // Layout: def_block = [def_op, holder_op (inner: [use_op])]
        // Query points are all within def_block itself.
        let ctx = &mut Context::new();
        // Create an orphan block — not inserted into any region.
        let orphan_block = BasicBlock::new(ctx, None, vec![]);

        let (def_op, val) = insert_def(ctx, orphan_block);
        let (holder_op, _region, inner_block) = insert_region_holder_with_block(ctx, orphan_block);
        insert_use(ctx, inner_block, val);

        let mut liveness = Liveness::<LivenessTq>::default();
        let mut dom_info = DomInfo::default();
        let mut op_order = OpOrderAnalysis::default();

        // After def_op: holder_op (with its nested use) is still ahead.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(def_op)
        ));
        // Before holder_op: nested use is in the suffix.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::BeforeOperation(holder_op)
        ));
        // After holder_op: the only use has been consumed; val is dead.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(holder_op)
        ));
    }

    #[test]
    fn liveness_orphan_def_block_query_in_nested_block() {
        // def_block is an orphan (not attached to any region).
        // Layout: def_block = [def_op, holder_1 (inner_1: no uses), holder_2 (inner_2: [use_op])]
        // Query points are inside inner_1 and inner_2.
        let ctx = &mut Context::new();
        let orphan_block = BasicBlock::new(ctx, None, vec![]);

        let (_def_op, val) = insert_def(ctx, orphan_block);
        // holder_1 has no use of val inside it.
        let (_holder_1, _region_1, inner_1) = insert_region_holder_with_block(ctx, orphan_block);
        // holder_2 has a use of val inside it.
        let (_holder_2, _region_2, inner_2) = insert_region_holder_with_block(ctx, orphan_block);
        insert_use(ctx, inner_2, val);

        let mut liveness = Liveness::<LivenessTq>::default();
        let mut dom_info = DomInfo::default();
        let mut op_order = OpOrderAnalysis::default();

        // Query inside inner_1: val is live because holder_2's nested use comes after holder_1
        // in the orphan block, so `has_local_use_after_point(BeforeOperation(holder_1))` fires.
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(inner_1)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(inner_1)
        ));

        // Query inside inner_2: val is live (use is inside this very nested region).
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockStart(inner_2)
        ));
        assert!(liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AtBlockEnd(inner_2)
        ));

        // Sibling check: after holder_2 in the orphan block, val is dead.
        assert!(!liveness.is_live_at_point(
            ctx,
            &mut dom_info,
            &mut op_order,
            val,
            OpInsertionPoint::AfterOperation(_holder_2)
        ));
    }
}
