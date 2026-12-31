//! A journaled tree with every node open (BTREE-DESIGN§1.4): changes are appended to the
//! leaves they fall in, a leaf due for it compacts into fresh regions, and the inner nodes
//! above it are written whole up to the root, all beside the tree the committed root reaches.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    block::BtreeKind,
    block_device::BlockDevice,
    btree::{LeafFill, LoadedNode, WrittenNode, child_pointers, open_child, open_node, write_levels},
    error::StorageError,
    node_ptr::NodePtr,
    region::{Placer, Region, RegionKey, RegionParams, RunEntry, Value},
    root_pointer::BlockRef,
};

/// A node of the tree, in its level's key order.
struct TreeNode<K, N> {
    /// The key its parent holds it under; only a root may have none.
    separator: Option<K>,
    pointer: NodePtr,
    node: N,
    /// How many nodes of the level below are its children; 0 for a leaf.
    children: usize,
}

/// Where a tree lies: what its root slot names and every region its nodes take.
#[derive(Clone, Debug)]
pub struct TreeRegions {
    pub root: NodePtr,
    /// Each node's pointer and `region_size_log2`.
    pub nodes: Vec<(NodePtr, u8)>,
}

/// A tree of leaves under inner nodes, or of one leaf.
///
/// shortcut: every node's block 0 and run indexes are read when the tree is opened and stay in
/// memory; open leaves on first use once trees grow past thousands of leaves.
pub struct SplitTree<K> {
    leaves: Vec<TreeNode<K, LoadedNode<K>>>,
    /// The inner levels, the leaves' parents first and the root alone in the last; none when
    /// the root is a leaf.
    inner: Vec<Vec<TreeNode<K, Region>>>,
}

/// Reads the same regions, without the entries a failed [`SplitTree::apply`] left pending.
impl<K: RegionKey + Clone> Clone for SplitTree<K> {
    fn clone(&self) -> Self {
        let leaves = self.leaves.iter().map(|leaf| TreeNode {
            separator: leaf.separator.clone(),
            pointer: leaf.pointer.clone(),
            node: LoadedNode::over(leaf.node.region().clone()),
            children: 0,
        });
        let inner = self.inner.iter().map(|level| {
            level
                .iter()
                .map(|node| TreeNode {
                    separator: node.separator.clone(),
                    pointer: node.pointer.clone(),
                    node: node.node.clone(),
                    children: node.children,
                })
                .collect()
        });
        Self { leaves: leaves.collect(), inner: inner.collect() }
    }
}

impl<K: RegionKey + Clone> SplitTree<K> {
    /// Open the tree whose root `root` names, each node through `resolve`, with the checks and
    /// errors of [`tree_lookup`](crate::tree_lookup), as the root committed at `committed_lsn`
    /// left it: without the runs appended since ([`Region::drop_runs_after`]).
    pub fn open<'device, D: BlockDevice + 'device>(
        resolve: impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
        root: &NodePtr,
        kind: BtreeKind,
        committed_lsn: u64,
    ) -> Result<Self, StorageError> {
        let (device, region) = open_node(&resolve, root, kind)?;
        let mut level = vec![(None, root.clone(), device, region)];
        let mut inner = Vec::new();
        while level[0].3.header().level > 0 {
            let mut nodes = Vec::with_capacity(level.len());
            let mut below = Vec::new();
            for (separator, pointer, device, region) in level {
                let children = child_pointers::<D, K>(device, &region, root.replicas())?;
                nodes.push(TreeNode { separator, pointer, children: children.len(), node: region });
                let parent_level = nodes[nodes.len() - 1].node.header().level;
                for (index, (separator, pointer)) in children.into_iter().enumerate() {
                    let bound = (index > 0).then_some(&separator);
                    let (device, child) = open_child(&resolve, &pointer, kind, parent_level, bound)?;
                    below.push((Some(separator), pointer, device, child));
                }
            }
            if !below.is_sorted_by(|left, right| left.0 < right.0) {
                return Err(StorageError::RegionCorrupt("a level's separators are out of order"));
            }
            inner.push(nodes);
            level = below;
        }
        inner.reverse();
        let leaves = level
            .into_iter()
            .map(|(separator, pointer, _, mut region)| {
                region.drop_runs_after(committed_lsn);
                TreeNode { separator, pointer, node: LoadedNode::over(region), children: 0 }
            })
            .collect();
        Ok(Self { leaves, inner })
    }

    /// Write a new tree of `entries` (ascending, distinct keys) into fresh regions from
    /// `place`, its leaves at most half full like compacted ones. `params` are the leaves'.
    pub fn write<D: BlockDevice>(
        device: &D,
        params: RegionParams,
        entries: &[(K, RunEntry<'_>)],
        place: &mut Placer<'_>,
    ) -> Result<Self, StorageError> {
        let leaves = write_levels(device, params, LeafFill::Half, 0, entries, false, place)?;
        let leaves: Vec<_> = leaves.into_iter().map(|written| leaf(written, None)).collect();
        let inner = write_up_to_root(device, params, child_entries(&leaves), place)?;
        Ok(Self { leaves, inner })
    }

    /// Record `changes` (`None` a delete), journaled at or before `lsn`: each changed leaf gets
    /// them as one appended run, or compacts into fresh regions from `place` when that run would
    /// leave it due ([`Region::should_compact`]), and the inner nodes above a compacted leaf are
    /// then written whole into fresh regions up to the root. A leaf opened without its newest
    /// runs compacts, changed or not:
    /// a later root would read them. On error the tree reads as before, but for leaves already
    /// appended to, and the same changes may be applied again.
    pub fn apply<D: BlockDevice>(
        &mut self,
        device: &D,
        changes: Vec<(K, Option<Vec<u8>>)>,
        lsn: u64,
        place: &mut Placer<'_>,
    ) -> Result<(), StorageError> {
        let with_dropped_runs = self.leaves.iter().enumerate().filter(|(_, leaf)| leaf.node.region().has_dropped_runs());
        let mut changed: BTreeSet<usize> = with_dropped_runs.map(|(index, _)| index).collect();
        for (key, value) in changes {
            let index = self.leaf_index(&key);
            let node = &mut self.leaves[index].node;
            match value {
                Some(value) => node.insert(key, value, lsn),
                None => node.remove(key, lsn),
            }
            changed.insert(index);
        }
        let mut moved = BTreeMap::new();
        for index in changed {
            let changed_leaf = &mut self.leaves[index];
            if changed_leaf.node.should_compact()? {
                let compacted = changed_leaf.node.compact(device, place)?;
                let separator = changed_leaf.separator.as_ref();
                moved.insert(index, compacted.into_iter().map(|written| leaf(written, separator)).collect::<Vec<_>>());
            } else {
                changed_leaf.node.flush(device)?;
            }
        }
        if moved.is_empty() {
            return Ok(());
        }

        // Every new node is written before the tree in memory changes.
        let mut below = child_entries(&self.leaves);
        let mut replaced: BTreeMap<usize, Vec<ChildEntry<K>>> =
            moved.iter().map(|(index, leaves)| (*index, child_entries(leaves))).collect();
        let mut rewritten = Vec::with_capacity(self.inner.len());
        for level in &self.inner {
            let mut nodes = BTreeMap::new();
            let mut first_child = 0;
            for (index, node) in level.iter().enumerate() {
                let range = first_child..first_child + node.children;
                first_child = range.end;
                if replaced.range(range.clone()).next().is_none() {
                    continue;
                }
                let children: Vec<ChildEntry<K>> =
                    range.flat_map(|child| replaced.get(&child).cloned().unwrap_or_else(|| vec![below[child].clone()])).collect();
                nodes.insert(index, write_inner(device, node.node.successor_params()?, &children, place)?);
            }
            below = child_entries(level);
            replaced = nodes.iter().map(|(index, nodes)| (*index, child_entries(nodes))).collect();
            rewritten.push(nodes);
        }
        // The root is its level's only node, and it was rewritten.
        let roots = replaced.remove(&0).unwrap_or_default();
        let params = self.inner.last().map_or_else(|| self.leaves[0].node.region(), |level| &level[0].node).successor_params()?;
        let above = write_up_to_root(device, params, roots, place)?;

        splice(&mut self.leaves, moved);
        for (level, nodes) in self.inner.iter_mut().zip(rewritten) {
            splice(level, nodes);
        }
        self.inner.extend(above);
        Ok(())
    }

    /// The leaf `key` descends into. The first separator bounds nothing (BTREE-DESIGN§1.2).
    fn leaf_index(&self, key: &K) -> usize {
        self.leaves[1..].partition_point(|leaf| leaf.separator.as_ref().is_some_and(|separator| separator <= key))
    }

    /// The value stored for `key`.
    pub fn lookup<D: BlockDevice>(&self, device: &D, key: &K) -> Result<Option<Value>, StorageError> {
        self.leaves[self.leaf_index(key)].node.region().lookup(device, key)
    }

    /// The live entries in `start..=end`, ascending.
    pub fn range<D: BlockDevice>(&self, device: &D, start: &K, end: &K) -> Result<Vec<(K, Value)>, StorageError> {
        if start > end {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for leaf in &self.leaves[self.leaf_index(start)..=self.leaf_index(end)] {
            entries.extend(leaf.node.region().range(device, start, end)?);
        }
        Ok(entries)
    }

    /// Every live entry, ascending.
    pub fn entries<D: BlockDevice>(&self, device: &D) -> Result<Vec<(K, Value)>, StorageError> {
        let mut entries = Vec::new();
        for leaf in &self.leaves {
            entries.extend(leaf.node.region().entries(device)?);
        }
        Ok(entries)
    }

    /// The pointer the tree's root slot takes.
    pub fn root(&self) -> &NodePtr {
        self.inner.last().map_or(&self.leaves[0].pointer, |level| &level[0].pointer)
    }

    /// Every node's region, leaves first.
    pub fn regions(&self) -> impl Iterator<Item = (&NodePtr, &Region)> {
        let leaves = self.leaves.iter().map(|leaf| (&leaf.pointer, leaf.node.region()));
        leaves.chain(self.inner.iter().flatten().map(|node| (&node.pointer, &node.node)))
    }

    /// Runs in the leaves.
    pub fn run_count(&self) -> usize {
        self.leaves.iter().map(|leaf| leaf.node.region().run_count()).sum()
    }
}

type ChildEntry<K> = (Option<K>, NodePtr);

fn child_entries<K: Clone, N>(nodes: &[TreeNode<K, N>]) -> Vec<ChildEntry<K>> {
    nodes.iter().map(|node| (node.separator.clone(), node.pointer.clone())).collect()
}

/// A leaf just written; an empty one keeps the `separator` of the leaf it replaced.
fn leaf<K: RegionKey + Clone>(written: WrittenNode<K>, separator: Option<&K>) -> TreeNode<K, LoadedNode<K>> {
    TreeNode {
        separator: written.first_key.or_else(|| separator.cloned()),
        pointer: written.pointer,
        node: LoadedNode::over(written.region),
        children: 0,
    }
}

/// Write `children` as full inner nodes at `params.level`.
fn write_inner<D: BlockDevice, K: RegionKey + Clone>(
    device: &D,
    params: RegionParams,
    children: &[ChildEntry<K>],
    place: &mut Placer<'_>,
) -> Result<Vec<TreeNode<K, Region>>, StorageError> {
    let entries = children
        .iter()
        .map(|(separator, pointer)| {
            let separator = separator.clone().ok_or(StorageError::RegionCorrupt("a child has no separator"))?;
            Ok((separator, pointer.to_bytes()))
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
    let written = write_levels(device, params, LeafFill::Full, 0, &run, false, place)?;
    Ok(written
        .into_iter()
        .map(|node| TreeNode { separator: node.first_key, pointer: node.pointer, node: node.region, children: node.entry_count })
        .collect())
}

/// The inner levels above `nodes`, at `params.level`, until one node is the root; none when
/// `nodes` is one already.
fn write_up_to_root<D: BlockDevice, K: RegionKey + Clone>(
    device: &D,
    params: RegionParams,
    mut nodes: Vec<ChildEntry<K>>,
    place: &mut Placer<'_>,
) -> Result<Vec<Vec<TreeNode<K, Region>>>, StorageError> {
    let mut levels = Vec::new();
    let mut params = RegionParams { node_seq: 0, ..params };
    while nodes.len() > 1 {
        params.level += 1;
        let level = write_inner(device, params, &nodes, place)?;
        nodes = child_entries(&level);
        levels.push(level);
    }
    Ok(levels)
}

/// Put `replacements` in the places of the nodes at their indexes.
fn splice<T>(nodes: &mut Vec<T>, mut replacements: BTreeMap<usize, Vec<T>>) {
    for (index, node) in std::mem::take(nodes).into_iter().enumerate() {
        match replacements.remove(&index) {
            Some(replacement) => nodes.extend(replacement),
            None => nodes.push(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{FileBlockDevice, region::sequential_placer, tree_entries, tree_lookup};

    const KIND: BtreeKind = BtreeKind::Forward;
    const BUCKET_SIZE_LOG2: u8 = 20;

    fn device(dir: &TempDir) -> FileBlockDevice {
        FileBlockDevice::open(&dir.path().join("split.img"), 4 << 30).unwrap()
    }

    fn params(region_size_log2: u8) -> RegionParams {
        RegionParams { kind: KIND, level: 0, region_size_log2, node_seq: 0, created_lsn: 0 }
    }

    fn value_of(key: u64, round: u8) -> Vec<u8> {
        let mut value = vec![round; 200];
        value[..8].copy_from_slice(&key.to_le_bytes());
        value
    }

    fn write(device: &FileBlockDevice, log2: u8, model: &BTreeMap<u64, Vec<u8>>, place: &mut Placer<'_>) -> SplitTree<u64> {
        let run: Vec<(u64, RunEntry<'_>)> = model.iter().map(|(key, value)| (*key, RunEntry::Value(value))).collect();
        SplitTree::write(device, params(log2), &run, place).unwrap()
    }

    /// The tree reads as `model`: in memory, reopened from its root, and by the descent of
    /// `tree_lookup`.
    fn check(device: &FileBlockDevice, tree: &SplitTree<u64>, model: &BTreeMap<u64, Vec<u8>>) {
        let resolve = |_: &BlockRef| Ok((device, BUCKET_SIZE_LOG2));
        let owned = |entries: Vec<(u64, Value)>| -> BTreeMap<u64, Vec<u8>> {
            entries.into_iter().map(|(key, value)| (key, value.to_vec())).collect()
        };
        assert_eq!(&owned(tree.entries(device).unwrap()), model);
        let reopened = SplitTree::<u64>::open(resolve, tree.root(), KIND, u64::MAX).unwrap();
        assert_eq!(reopened.regions().count(), tree.regions().count());
        assert_eq!(&owned(reopened.entries(device).unwrap()), model);
        assert_eq!(&owned(tree_entries(resolve, tree.root(), KIND, 1).unwrap()), model);
        for (key, value) in model.iter().step_by(37) {
            assert_eq!(tree.lookup(device, key).unwrap().unwrap().as_bytes(), value);
            assert_eq!(tree_lookup(resolve, tree.root(), KIND, 1, key).unwrap().unwrap().as_bytes(), value);
        }
    }

    fn apply(
        device: &FileBlockDevice,
        tree: &mut SplitTree<u64>,
        model: &mut BTreeMap<u64, Vec<u8>>,
        changes: Vec<(u64, Option<Vec<u8>>)>,
        place: &mut Placer<'_>,
    ) {
        for (key, value) in &changes {
            match value {
                Some(value) => model.insert(*key, value.clone()),
                None => model.remove(key),
            };
        }
        tree.apply(device, changes, 7, place).unwrap();
    }

    #[test]
    fn a_leaf_that_splits_rewrites_the_path_above_it_and_the_old_root_still_reads_the_old_tree() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        let mut model: BTreeMap<u64, Vec<u8>> = (0..3_000).map(|key| (key * 2, value_of(key, 0))).collect();
        let mut tree = write(&device, 18, &model, &mut place);
        assert_eq!((tree.leaves.len(), tree.inner.len()), (5, 1), "leaves of at most 600 entries under one root");
        let (old_root, old_model) = (tree.root().clone(), model.clone());
        let untouched = tree.leaves[4].pointer.clone();

        // One run of 700 entries does not fit beside the 600 the second leaf holds.
        let start = tree.leaves[1].separator.unwrap();
        let changes = (0..700).map(|index| (start + index, Some(value_of(index, 1)))).collect();
        apply(&device, &mut tree, &mut model, changes, &mut place);
        assert!(tree.leaves.len() > 5);
        assert_ne!(tree.root(), &old_root);
        assert_eq!(tree.leaves.last().unwrap().pointer, untouched, "the other leaves stay");
        check(&device, &tree, &model);
        let old = SplitTree::<u64>::open(|_| Ok((&device, BUCKET_SIZE_LOG2)), &old_root, KIND, u64::MAX).unwrap();
        check(&device, &old, &old_model);
    }

    #[test]
    fn keys_below_the_smallest_are_found_whether_appended_or_compacted() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        let mut model: BTreeMap<u64, Vec<u8>> = (10_000..13_000).map(|key| (key, value_of(key, 0))).collect();
        let mut tree = write(&device, 18, &model, &mut place);
        let root = tree.root().clone();
        apply(&device, &mut tree, &mut model, vec![(5, Some(value_of(5, 1)))], &mut place);
        assert_eq!(tree.root(), &root, "appended to the first leaf");
        check(&device, &tree, &model);
        apply(&device, &mut tree, &mut model, (100..800).map(|key| (key, Some(value_of(key, 2)))).collect(), &mut place);
        assert_eq!(tree.leaves[0].separator, Some(5), "the rewritten parent holds the new smallest key");
        check(&device, &tree, &model);
    }

    #[test]
    fn a_leaf_compacts_instead_of_taking_a_fifth_run() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        let mut model: BTreeMap<u64, Vec<u8>> = (0..3_000).map(|key| (key, value_of(key, 0))).collect();
        let mut tree = write(&device, 18, &model, &mut place);
        let (root, untouched) = (tree.root().clone(), tree.leaves[1].pointer.clone());
        for round in 1..4 {
            apply(&device, &mut tree, &mut model, vec![(1, Some(value_of(1, round)))], &mut place);
        }
        assert_eq!((tree.root(), tree.leaves[0].node.region().run_count()), (&root, 4), "appended in place");
        apply(&device, &mut tree, &mut model, vec![(1, None)], &mut place);
        assert_ne!(tree.root(), &root);
        assert_eq!(tree.leaves[0].node.region().run_count(), 1);
        assert_eq!(tree.leaves[1].pointer, untouched, "the other leaves stay");
        check(&device, &tree, &model);
    }

    #[test]
    fn random_changes_keep_a_three_level_tree_equal_to_a_map() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        // 32 KiB regions of 1 500-byte values: four entries to a compacted leaf, about a
        // thousand children to an inner node.
        let wide = |key: u64, round: u8| {
            let mut value = value_of(key, round);
            value.resize(1_500, round);
            value
        };
        let mut model = BTreeMap::new();
        let mut tree = write(&device, 15, &model, &mut place);
        assert_eq!((tree.leaves.len(), tree.inner.len()), (1, 0));
        let mut state = 1u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..40 {
            let changes: BTreeMap<u64, Option<Vec<u8>>> = (0..300)
                .map(|_| {
                    let key = next() % 100_000;
                    (key, (next() % 5 != 0).then(|| wide(key, round)))
                })
                .collect();
            apply(&device, &mut tree, &mut model, changes.into_iter().collect(), &mut place);
        }
        assert_eq!(tree.inner.len(), 2, "inner nodes split under a new root");
        assert!(tree.inner[0].len() > 1);
        check(&device, &tree, &model);

        // Emptied leaves keep their places; the tree still takes every key.
        let all: Vec<u64> = model.keys().copied().collect();
        for _ in 0..4 {
            apply(&device, &mut tree, &mut model, all.iter().map(|key| (*key, None)).collect(), &mut place);
        }
        check(&device, &tree, &model);
        apply(&device, &mut tree, &mut model, all.iter().map(|key| (*key, Some(wide(*key, 9)))).collect(), &mut place);
        check(&device, &tree, &model);
    }

    #[test]
    fn an_apply_that_fails_leaves_the_tree_and_the_same_changes_apply_again() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        let mut model: BTreeMap<u64, Vec<u8>> = (0..3_000).map(|key| (key * 2, value_of(key, 0))).collect();
        let mut tree = write(&device, 18, &model, &mut place);
        let root = tree.root().clone();
        let changes: Vec<(u64, Option<Vec<u8>>)> = (0..700).map(|key| (key, Some(value_of(key, 1)))).collect();
        // The leaves find regions, the root does not.
        let mut no_root = |params: &RegionParams| {
            if params.level > 0 { Err(StorageError::RegionFull { used: 0, size: 0 }) } else { place(params) }
        };
        assert!(tree.apply(&device, changes.clone(), 7, &mut no_root).is_err());
        assert_eq!(tree.root(), &root);
        check(&device, &tree, &model);
        apply(&device, &mut tree, &mut model, changes, &mut place);
        check(&device, &tree, &model);
    }

    #[test]
    fn a_child_pointer_with_a_stale_generation_fails_the_open() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let model: BTreeMap<u64, Vec<u8>> = (0..3_000).map(|key| (key, value_of(key, 0))).collect();
        let tree = write(&device, 18, &model, &mut sequential_placer(0));
        let stale = tree.leaves[2].pointer.copies()[0];
        let check = |copy: &BlockRef| {
            if *copy == stale {
                return Err(StorageError::StaleBlockRef { expected: 1, actual: 2 });
            }
            Ok((&device, BUCKET_SIZE_LOG2))
        };
        let opened = SplitTree::<u64>::open(check, tree.root(), KIND, u64::MAX);
        assert!(matches!(opened.err(), Some(StorageError::StaleBlockRef { expected: 1, actual: 2 })));
    }

    #[test]
    fn runs_newer_than_the_root_are_left_out_and_never_come_back() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut place = sequential_placer(0);
        let resolve = |_: &BlockRef| Ok((&device, BUCKET_SIZE_LOG2));
        let mut model: BTreeMap<u64, Vec<u8>> = (0..3_000).map(|key| (key, value_of(key, 0))).collect();
        let mut tree = write(&device, 18, &model, &mut place);
        let root = tree.root().clone();
        tree.apply(&device, vec![(1, Some(value_of(1, 1)))], 10, &mut place).unwrap();
        model.insert(1, value_of(1, 1));
        // The root commits at 20; then two runs of one entry each, all one size.
        for lsn in 21..23 {
            tree.apply(&device, vec![(1, Some(value_of(1, lsn as u8)))], lsn, &mut place).unwrap();
        }
        assert_eq!(tree.root(), &root, "appended in place");

        let mut reopened = SplitTree::<u64>::open(resolve, &root, KIND, 20).unwrap();
        let entries = |tree: &SplitTree<u64>| -> BTreeMap<u64, Vec<u8>> {
            tree.entries(&device).unwrap().into_iter().map(|(key, value)| (key, value.to_vec())).collect()
        };
        assert_eq!(entries(&reopened), model, "as committed");

        // No change at all still moves the leaf: a root at 30 would take the old runs in.
        reopened.apply(&device, Vec::new(), 0, &mut place).unwrap();
        assert_ne!(reopened.root(), &root);
        check(&device, &reopened, &model);
        let moved = reopened.root().clone();
        reopened.apply(&device, Vec::new(), 0, &mut place).unwrap();
        assert_eq!(reopened.root(), &moved, "once");
    }

    #[test]
    fn an_entry_larger_than_half_a_region_takes_a_leaf_alone() {
        let dir = TempDir::new().unwrap();
        let device = device(&dir);
        let mut model: BTreeMap<u64, Vec<u8>> = (0..100).map(|key| (key, value_of(key, 0))).collect();
        model.insert(50, vec![5; 200 * 1024]);
        let tree = write(&device, 18, &model, &mut sequential_placer(0));
        assert_eq!(tree.leaves.len(), 3);
        check(&device, &tree, &model);
    }
}
