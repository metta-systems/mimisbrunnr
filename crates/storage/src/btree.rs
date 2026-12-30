//! Tree nodes over regions: descent through inner nodes, which hold the
//! first key of each child, whole, with the child's `NodePtr` as value
//! (BTREE-DESIGN§1.2), and a loaded node's pending entries, flushed as one
//! appended run (BTREE-DESIGN§1.3).

use std::{collections::BTreeMap, ops::Range};

use crate::{
    block::{BLOCK_SIZE, BtreeKind},
    block_device::BlockDevice,
    error::StorageError,
    journal_pin::JournalPin,
    node_ptr::{NODE_PTR_COPY_SIZE, NodePtr},
    region::{Region, RegionKey, RegionParams, RunEntry, Value, entries_blocks},
    root_pointer::BlockRef,
};

/// A node in memory (BTREE-DESIGN§1.3): its region's header and run
/// indexes, the entries not yet written to it, and the journal pin over them.
pub struct LoadedNode<K> {
    region: Region,
    /// `None` is a delete, written as a whiteout.
    pending: BTreeMap<K, Option<Vec<u8>>>,
    pin: JournalPin,
}

impl<K: RegionKey + Clone> LoadedNode<K> {
    /// A node in a new, empty region at byte `offset`.
    pub fn create<D: BlockDevice>(device: &D, offset: u64, params: RegionParams) -> Result<Self, StorageError> {
        Ok(Self::over(Region::create(device, offset, params, &[])?))
    }

    /// The node in the region at byte `offset`, which must belong to `kind`.
    pub fn open<D: BlockDevice>(device: &D, offset: u64, kind: BtreeKind) -> Result<Self, StorageError> {
        Ok(Self::over(Region::open(device, offset, kind)?))
    }

    /// A node over a region already read or written.
    pub fn over(region: Region) -> Self {
        Self { region, pending: BTreeMap::new(), pin: JournalPin::default() }
    }

    /// Set `key` to `value`, journaled at `lsn`.
    pub fn insert(&mut self, key: K, value: Vec<u8>, lsn: u64) {
        self.pending.insert(key, Some(value));
        self.pin.record(lsn);
    }

    /// Delete `key`, journaled at `lsn`.
    pub fn remove(&mut self, key: K, lsn: u64) {
        self.pending.insert(key, None);
        self.pin.record(lsn);
    }

    /// The value of `key`: the pending entries first, then the runs.
    pub fn lookup<D: BlockDevice>(&self, device: &D, key: &K) -> Result<Option<Vec<u8>>, StorageError> {
        match self.pending.get(key) {
            Some(pending) => Ok(pending.clone()),
            None => Ok(self.region.lookup(device, key)?.map(|value| value.to_vec())),
        }
    }

    /// The pin over the pending entries; inactive when there are none.
    pub fn pin(&self) -> &JournalPin {
        &self.pin
    }

    /// The node's region.
    pub fn region(&self) -> &Region {
        &self.region
    }

    /// Append the pending entries, deletes as whiteouts, as one run at the
    /// region's next free block, with `journal_seq` the newest pending LSN,
    /// and clear the pin. Writes nothing when nothing is pending. Fails with
    /// [`StorageError::RegionFull`], keeping the entries pending, when the
    /// run does not fit: the node needs compaction (BTREE-DESIGN§1.4).
    pub fn flush<D: BlockDevice>(&mut self, device: &D) -> Result<usize, StorageError> {
        if self.pending.is_empty() {
            return Ok(0);
        }
        let entries: Vec<(K, RunEntry<'_>)> = self
            .pending
            .iter()
            .map(|(key, value)| (key.clone(), value.as_deref().map_or(RunEntry::Whiteout, RunEntry::Value)))
            .collect();
        self.region.append_entries(device, self.pin.lsn_max, &entries)?;
        let written = entries.len();
        drop(entries);
        self.pending.clear();
        self.pin = JournalPin::default();
        Ok(written)
    }

    /// Whether the node is due for compaction (BTREE-DESIGN§1.4); see [`Region::should_compact`].
    pub fn should_compact(&self) -> bool {
        self.region.should_compact()
    }

    /// Compact the node (BTREE-DESIGN§1.4): its live entries, the pending ones winning and
    /// pending deletes dropped, as one run in a fresh region from `place`, or, when that run
    /// would use more than half the region's blocks, split into the fewest leaves that each
    /// use at most half, the entries spread evenly. Every whiteout is dropped: the node's runs
    /// are all merged and no snapshot reads it yet (SNAPSHOTS-DESIGN§1.3). Returns the new
    /// nodes in key order, each one level, kind and size as this one with the next `node_seq`;
    /// the node itself is left as it was, its region freed by the owner once a checkpoint
    /// commits a root that no longer reaches it.
    pub fn compact<D: BlockDevice>(&self, device: &D, place: &mut NodePlacer<'_>) -> Result<Vec<WrittenNode<K>>, StorageError> {
        let mut merged: BTreeMap<K, Vec<u8>> =
            self.region.entries::<D, K>(device)?.into_iter().map(|(key, value)| (key, value.to_vec())).collect();
        for (key, pending) in &self.pending {
            match pending {
                Some(value) => merged.insert(key.clone(), value.clone()),
                None => merged.remove(key),
            };
        }
        let entries: Vec<(K, RunEntry<'_>)> = merged.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        let header = self.region.header();
        let params = RegionParams {
            kind: BtreeKind::from_u16(header.pre.kind)?,
            level: header.level,
            region_size_log2: header.region_size_log2,
            node_seq: header.node_seq + 1,
            created_lsn: 0,
        };
        let fill = if header.level == 0 { LeafFill::Half } else { LeafFill::Full };
        let journal_seq = self.region.journal_seq().max(self.pin.lsn_max);
        write_levels(device, params, fill, journal_seq, &entries, false, place)
    }
}

/// A fresh region a [`NodePlacer`] allocated for one node.
#[derive(Clone, Copy, Debug)]
pub struct PlacedNode {
    /// Byte offset of the region on the device the tree is written to.
    pub offset: u64,
    /// The journal LSN to record as the region's `created_lsn`.
    pub created_lsn: u64,
    /// The reference the node's parent, or its root slot, names it by.
    pub block_ref: BlockRef,
}

/// Where a tree's new nodes go: a freshly allocated region of the size `params` names, for a
/// node at `params.level`.
pub type NodePlacer<'a> = dyn FnMut(&RegionParams) -> Result<PlacedNode, StorageError> + 'a;

/// How full a write packs leaves (BTREE-DESIGN§1.2, BTREE-DESIGN§1.4); inner nodes are always
/// packed full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafFill {
    /// As many entries as the region holds: a tree written whole.
    Full,
    /// At most half the region's blocks, the entries spread evenly: a compacted leaf, which
    /// then has room for several runs.
    Half,
}

/// A node just written.
#[derive(Debug)]
pub struct WrittenNode<K> {
    /// Its smallest key, the separator its parent holds it under; `None` for the one empty
    /// leaf of an empty tree.
    pub first_key: Option<K>,
    /// The pointer its parent, or its root slot, holds.
    pub pointer: NodePtr,
    /// Its region, as written.
    pub region: Region,
}

/// Write a tree whole (BTREE-DESIGN§1.2): `entries` (ascending, distinct keys) in full leaves
/// of `params`'s kind and size, under full inner nodes up to one root, each node in a fresh
/// region from `place`. `params.level` must be 0 and `params.created_lsn` is taken from each
/// placement. The regions are placed before any is written, the root first and then each level
/// below it left to right, so a writer that must allocate them up front knows the root is the
/// first of [`tree_node_count`]. An empty tree is one empty leaf. Returns the root.
pub fn write_tree<D: BlockDevice, K: RegionKey + Clone>(
    device: &D,
    params: RegionParams,
    entries: &[(K, RunEntry<'_>)],
    place: &mut NodePlacer<'_>,
) -> Result<WrittenNode<K>, StorageError> {
    let mut top = write_levels(device, params, LeafFill::Full, 0, entries, true, place)?;
    top.pop().ok_or(StorageError::RegionCorrupt("a tree write yields one root"))
}

/// The nodes [`write_tree`] writes for `entries` in regions of `2^region_size_log2` bytes.
pub fn tree_node_count<K: RegionKey + Clone>(region_size_log2: u8, entries: &[(K, RunEntry<'_>)]) -> Result<usize, StorageError> {
    Ok(plan_levels(region_size_log2, LeafFill::Full, entries, true)?.iter().map(Vec::len).sum())
}

/// Copy the path above a child that moved (BTREE-DESIGN§1.4). `path` holds the inner nodes
/// from the root down to the child's parent, each with the separator it holds the next node
/// down under, the last one the moved child's; `children` replaced the child, in key order.
/// From the parent up, each node is written whole into fresh regions from `place`, the entry
/// it held the node below under replaced by the new nodes' entries, and split into full nodes
/// when they do not fit; a root that splits, or a moved root that split, gains an inner node
/// above it. An empty child is dropped from its parent. Returns the new root; the path's old
/// regions and the moved child's are the caller's to free once a checkpoint commits it.
pub fn rewrite_path<D: BlockDevice, K: RegionKey + Clone>(
    device: &D,
    path: &[(Region, K)],
    children: Vec<WrittenNode<K>>,
    place: &mut NodePlacer<'_>,
) -> Result<WrittenNode<K>, StorageError> {
    let mut replacement = children;
    if path.is_empty() && replacement.len() == 1 {
        return replacement.pop().ok_or(StorageError::RegionCorrupt("a tree write yields one root"));
    }
    let child_entries = |nodes: &[WrittenNode<K>]| -> Vec<(K, Vec<u8>)> {
        nodes.iter().filter_map(|node| node.first_key.clone().map(|key| (key, node.pointer.to_bytes()))).collect()
    };
    if path.is_empty() {
        let first = replacement.first().ok_or(StorageError::RegionCorrupt("a moved node yields at least one node"))?;
        let header = first.region.header();
        let params = RegionParams {
            kind: BtreeKind::from_u16(header.pre.kind)?,
            level: header.level + 1,
            region_size_log2: header.region_size_log2,
            node_seq: 0,
            created_lsn: 0,
        };
        let entries = child_entries(&replacement);
        let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        replacement = write_levels(device, params, LeafFill::Full, 0, &run, true, place)?;
    }
    for (depth, (node, separator)) in path.iter().enumerate().rev() {
        let mut entries: BTreeMap<K, Vec<u8>> =
            node.entries::<D, K>(device)?.into_iter().map(|(key, value)| (key, value.to_vec())).collect();
        if entries.remove(separator).is_none() {
            return Err(StorageError::RegionCorrupt("no child under the separator on the path"));
        }
        entries.extend(child_entries(&replacement));
        let header = node.header();
        let params = RegionParams {
            kind: BtreeKind::from_u16(header.pre.kind)?,
            level: header.level,
            region_size_log2: header.region_size_log2,
            node_seq: header.node_seq + 1,
            created_lsn: 0,
        };
        let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        replacement = write_levels(device, params, LeafFill::Full, 0, &run, depth == 0, place)?;
    }
    replacement.pop().ok_or(StorageError::RegionCorrupt("a tree write yields one root"))
}

/// Blocks after block 0 a node packed per `fill` may use in a region of `2^region_size_log2`
/// bytes.
fn node_capacity(region_size_log2: u8, fill: LeafFill) -> u64 {
    let total_blocks = 1u64 << region_size_log2.saturating_sub(12);
    match fill {
        LeafFill::Full => total_blocks - 1,
        LeafFill::Half => (total_blocks / 2).saturating_sub(1),
    }
}

/// `entries` cut into the fewest consecutive nodes whose runs use at most `capacity` blocks
/// each, as index ranges; with `spread`, the same number of nodes of even entry counts when
/// those fit. No entries make one empty node; an entry no node holds is
/// [`StorageError::RegionFull`].
fn pack<K: RegionKey>(entries: &[(K, RunEntry<'_>)], capacity: u64, spread: bool) -> Result<Vec<Range<usize>>, StorageError> {
    if entries.is_empty() {
        return Ok(vec![Range { start: 0, end: 0 }]);
    }
    let fits = |range: Range<usize>| -> Result<bool, StorageError> { Ok(entries_blocks(&entries[range])? <= capacity) };
    let mut nodes = Vec::new();
    let mut start = 0;
    while start < entries.len() {
        // The longest run of the remaining entries that fits: double its length until it does
        // not, then binary search, so each probe is at most twice the node's entries.
        let remaining = entries.len() - start;
        let (mut fitting, mut too_long) = (0, remaining + 1);
        let mut probe = 1;
        while probe <= remaining {
            if !fits(start..start + probe)? {
                too_long = probe;
                break;
            }
            fitting = probe;
            probe *= 2;
        }
        while fitting + 1 < too_long {
            let middle = (fitting + too_long) / 2;
            if fits(start..start + middle)? {
                fitting = middle;
            } else {
                too_long = middle;
            }
        }
        if fitting == 0 {
            return Err(StorageError::RegionFull {
                used: entries_blocks(&entries[start..=start])? * BLOCK_SIZE as u64,
                size: capacity * BLOCK_SIZE as u64,
            });
        }
        nodes.push(start..start + fitting);
        start += fitting;
    }
    if spread && nodes.len() > 1 {
        let count = nodes.len();
        let even: Vec<Range<usize>> =
            (0..count).map(|index| index * entries.len() / count..(index + 1) * entries.len() / count).collect();
        let mut all_fit = true;
        for range in &even {
            if !fits(range.clone())? {
                all_fit = false;
                break;
            }
        }
        if all_fit {
            return Ok(even);
        }
    }
    Ok(nodes)
}

/// The nodes of each level a write of `entries` builds, bottom first, as ranges of that
/// level's entries: the given level packed per `fill`, then — with `to_root` — full inner
/// levels until one node remains. An inner entry's value is a one-copy `NodePtr`, so its
/// level's layout is known before its children are placed.
fn plan_levels<K: RegionKey + Clone>(
    region_size_log2: u8,
    fill: LeafFill,
    entries: &[(K, RunEntry<'_>)],
    to_root: bool,
) -> Result<Vec<Vec<Range<usize>>>, StorageError> {
    let mut levels = vec![pack(entries, node_capacity(region_size_log2, fill), fill == LeafFill::Half)?];
    let mut first_keys: Vec<K> = levels[0].iter().filter_map(|range| entries.get(range.start).map(|(key, _)| key.clone())).collect();
    let placeholder = [0u8; NODE_PTR_COPY_SIZE];
    while to_root && first_keys.len() > 1 {
        let inner: Vec<(K, RunEntry<'_>)> = first_keys.iter().map(|key| (key.clone(), RunEntry::Value(&placeholder))).collect();
        let nodes = pack(&inner, node_capacity(region_size_log2, LeafFill::Full), false)?;
        first_keys = nodes.iter().map(|range| first_keys[range.start].clone()).collect();
        levels.push(nodes);
    }
    Ok(levels)
}

/// Write `entries` as nodes at `params.level` packed per `fill`, then — with `to_root` — the
/// inner levels above them (see [`plan_levels`]), each node in a fresh region from `place`,
/// its runs at `journal_seq`. Every node is placed before any is written: the top level first,
/// then each level below, left to right. Returns the top level's nodes in key order.
fn write_levels<D: BlockDevice, K: RegionKey + Clone>(
    device: &D,
    params: RegionParams,
    fill: LeafFill,
    journal_seq: u64,
    entries: &[(K, RunEntry<'_>)],
    to_root: bool,
    place: &mut NodePlacer<'_>,
) -> Result<Vec<WrittenNode<K>>, StorageError> {
    let levels = plan_levels(params.region_size_log2, fill, entries, to_root)?;
    let level_params = |height: usize| RegionParams { level: params.level + height as u8, ..params };
    let mut placements: Vec<Vec<PlacedNode>> = vec![Vec::new(); levels.len()];
    for (height, nodes) in levels.iter().enumerate().rev() {
        for _ in nodes {
            placements[height].push(place(&level_params(height))?);
        }
    }
    let write = |height: usize, run: &[(K, RunEntry<'_>)], placed: &PlacedNode| -> Result<WrittenNode<K>, StorageError> {
        let params = RegionParams { created_lsn: placed.created_lsn, ..level_params(height) };
        let mut region = Region::create(device, placed.offset, params, &[])?;
        region.append_entries(device, if height == 0 { journal_seq } else { 0 }, run)?;
        Ok(WrittenNode { first_key: run.first().map(|(key, _)| key.clone()), pointer: NodePtr::new(&[placed.block_ref])?, region })
    };
    let mut written: Vec<WrittenNode<K>> = levels[0]
        .iter()
        .zip(&placements[0])
        .map(|(range, placed)| write(0, &entries[range.clone()], placed))
        .collect::<Result<_, _>>()?;
    for (height, nodes) in levels.iter().enumerate().skip(1) {
        let children: Vec<(K, Vec<u8>)> =
            written.iter().filter_map(|node| node.first_key.clone().map(|key| (key, node.pointer.to_bytes()))).collect();
        let inner: Vec<(K, RunEntry<'_>)> = children.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        written = nodes
            .iter()
            .zip(&placements[height])
            .map(|(range, placed)| write(height, &inner[range.clone()], placed))
            .collect::<Result<_, _>>()?;
    }
    Ok(written)
}

/// The value stored for `key` in the tree whose root node `root` names, or
/// `None` when absent. `resolve` maps each copy a pointer names to its disk's
/// device and `bucket_size_log2`, after the dereference check
/// (ALLOCATION-DESIGN§1.3); `replicas` is `R` of every `NodePtr` in the tree.
///
/// Fails with [`StorageError::RegionCorrupt`] when a child's first key is
/// below its separator or its level is not one below its parent's, and with
/// `resolve`'s [`StorageError::StaleBlockRef`] when no copy of a node passes it.
pub fn tree_lookup<'device, D: BlockDevice + 'device, K: RegionKey>(
    resolve: impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    root: &NodePtr,
    kind: BtreeKind,
    replicas: usize,
    key: &K,
) -> Result<Option<Value>, StorageError> {
    let (mut device, mut node) = open_node(&resolve, root, kind)?;
    loop {
        let level = node.header().level;
        if level == 0 {
            return node.lookup(device, key);
        }
        // Every key of a child is at least its separator, so a key below the
        // first separator is in no child.
        let Some((separator, pointer)) = node.floor(device, key)? else {
            return Ok(None);
        };
        let child_pointer = NodePtr::decode(&pointer, replicas)?;
        let (child_device, child) = open_node(&resolve, &child_pointer, kind)?;
        if child.header().level + 1 != level {
            return Err(StorageError::RegionCorrupt("child level is not one below its parent's"));
        }
        if child.first_key::<K>()?.is_some_and(|first| first < separator) {
            return Err(StorageError::RegionCorrupt("child's first key is below its separator"));
        }
        (device, node) = (child_device, child);
    }
}

/// Every live entry of the tree whose root node `root` names, in key order, read leaf by leaf
/// through `resolve`, with the checks and errors of [`tree_lookup`].
pub fn tree_entries<'device, D: BlockDevice + 'device, K: RegionKey>(
    resolve: impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    root: &NodePtr,
    kind: BtreeKind,
    replicas: usize,
) -> Result<Vec<(K, Value)>, StorageError> {
    let (device, node) = open_node(&resolve, root, kind)?;
    let mut entries = Vec::new();
    collect_entries(&resolve, device, &node, kind, replicas, &mut entries)?;
    Ok(entries)
}

fn collect_entries<'device, D: BlockDevice + 'device, K: RegionKey>(
    resolve: &impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    device: &'device D,
    node: &Region,
    kind: BtreeKind,
    replicas: usize,
    out: &mut Vec<(K, Value)>,
) -> Result<(), StorageError> {
    let level = node.header().level;
    if level == 0 {
        out.extend(node.entries::<D, K>(device)?);
        return Ok(());
    }
    for (separator, pointer) in node.entries::<D, K>(device)? {
        let (child_device, child) = open_node(resolve, &NodePtr::decode(&pointer, replicas)?, kind)?;
        if child.header().level + 1 != level {
            return Err(StorageError::RegionCorrupt("child level is not one below its parent's"));
        }
        if child.first_key::<K>()?.is_some_and(|first| first < separator) {
            return Err(StorageError::RegionCorrupt("child's first key is below its separator"));
        }
        collect_entries(resolve, child_device, &child, kind, replicas, out)?;
    }
    Ok(())
}

/// Open the first copy of `pointer` that resolves and whose region loads; when none does and a
/// copy failed the dereference check, that is the error.
fn open_node<'device, D: BlockDevice + 'device>(
    resolve: &impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    pointer: &NodePtr,
    kind: BtreeKind,
) -> Result<(&'device D, Region), StorageError> {
    let mut stale = None;
    for copy in pointer.copies() {
        let (device, bucket_size_log2) = match resolve(copy) {
            Ok(resolved) => resolved,
            Err(error @ StorageError::StaleBlockRef { .. }) => {
                stale = Some(error);
                continue;
            }
            Err(_) => continue,
        };
        if let Ok(region) = Region::open(device, copy.byte_offset(bucket_size_log2), kind) {
            return Ok((device, region));
        }
    }
    Err(stale.unwrap_or(StorageError::NoReplicaVerified { replicas: pointer.replicas() }))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        FileBlockDevice,
        region::{FieldKind, RegionParams, RunEntry},
        root_pointer::BlockRef,
    };

    const BUCKET_SIZE_LOG2: u8 = 20;
    const REGION_SIZE: u64 = 256 * 1024;

    /// A key shaped like the term dictionary's: seven fields, 49 bytes unpacked.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct DictionaryShapedKey {
        kind: u8,
        key: u32,
        parent: u64,
        value: [u64; 2],
        term_id: u64,
        snapshot: u32,
    }

    impl RegionKey for DictionaryShapedKey {
        const FIELDS: &'static [FieldKind] = &[
            FieldKind::Unsigned,
            FieldKind::Unsigned,
            FieldKind::Unsigned,
            FieldKind::BigEndianBytes,
            FieldKind::BigEndianBytes,
            FieldKind::Unsigned,
            FieldKind::Unsigned,
        ];
        fn field_values(&self, out: &mut [u64]) {
            out.copy_from_slice(&[
                u64::from(self.kind),
                u64::from(self.key),
                self.parent,
                self.value[0],
                self.value[1],
                self.term_id,
                u64::from(self.snapshot),
            ]);
        }
        fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
            Ok(Self {
                kind: fields[0] as u8,
                key: fields[1] as u32,
                parent: fields[2],
                value: [fields[3], fields[4]],
                term_id: fields[5],
                snapshot: fields[6] as u32,
            })
        }
    }

    /// A 32-byte chunk hash as four big-endian fields.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct ChunkHash([u64; 4]);

    impl RegionKey for ChunkHash {
        const FIELDS: &'static [FieldKind] = &[FieldKind::BigEndianBytes; 4];
        fn field_values(&self, out: &mut [u64]) {
            out.copy_from_slice(&self.0);
        }
        fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
            Ok(Self([fields[0], fields[1], fields[2], fields[3]]))
        }
    }

    /// Lays regions out one after another on one device and builds a tree
    /// bottom-up: leaves of `per_leaf` keys, inner nodes of `fan_out` children.
    struct TreeBuilder {
        device: FileBlockDevice,
        next_offset: u64,
        kind: BtreeKind,
    }

    impl TreeBuilder {
        fn new(dir: &TempDir, kind: BtreeKind) -> Self {
            let device = FileBlockDevice::open(&dir.path().join("tree.img"), 64 << 20).unwrap();
            Self { device, next_offset: 1 << BUCKET_SIZE_LOG2, kind }
        }

        fn node<K: RegionKey + Copy>(&mut self, level: u8, entries: &[(K, Vec<u8>)]) -> NodePtr {
            let offset = self.next_offset;
            self.next_offset += REGION_SIZE;
            let params = RegionParams { kind: self.kind, level, region_size_log2: 18, node_seq: offset, created_lsn: 0 };
            let mut region = Region::create(&self.device, offset, params, &[]).unwrap();
            let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (*key, RunEntry::Value(value))).collect();
            region.append_entries(&self.device, 0, &run).unwrap();
            NodePtr::new(&[BlockRef::from_byte_offset(0, offset, BUCKET_SIZE_LOG2, 1).unwrap()]).unwrap()
        }

        /// Three levels over `keys` (sorted): returns the root.
        fn three_levels<K: RegionKey + Copy + core::fmt::Debug>(
            &mut self,
            keys: &[K],
            per_leaf: usize,
            fan_out: usize,
        ) -> NodePtr {
            let mut children: Vec<(K, NodePtr)> = keys
                .chunks(per_leaf)
                .map(|chunk| {
                    let entries: Vec<(K, Vec<u8>)> =
                        chunk.iter().enumerate().map(|(index, key)| (*key, value_for(index, key))).collect();
                    (chunk[0], self.node(0, &entries))
                })
                .collect();
            for level in 1..=2 {
                children = children
                    .chunks(fan_out)
                    .map(|chunk| {
                        let entries: Vec<(K, Vec<u8>)> =
                            chunk.iter().map(|(separator, pointer)| (*separator, pointer.to_bytes())).collect();
                        (chunk[0].0, self.node(level, &entries))
                    })
                    .collect();
            }
            assert_eq!(children.len(), 1, "the top level is one root");
            children.pop().unwrap().1
        }

        fn lookup<K: RegionKey>(&self, root: &NodePtr, key: &K) -> Result<Option<Value>, StorageError> {
            tree_lookup(|_| Ok((&self.device, BUCKET_SIZE_LOG2)), root, self.kind, 1, key)
        }
    }

    fn value_for<K: core::fmt::Debug>(_index: usize, key: &K) -> Vec<u8> {
        format!("{key:?}").into_bytes()
    }

    fn dictionary_key(index: u64) -> DictionaryShapedKey {
        DictionaryShapedKey {
            kind: 1,
            key: 7 + (index / 500) as u32,
            parent: 0,
            value: [index.wrapping_mul(0x9E37_79B9_7F4A_7C15), !index],
            term_id: (1 << 32) + index,
            snapshot: 0,
        }
    }

    fn chunk_hash(index: u64) -> ChunkHash {
        ChunkHash(spread(index))
    }

    /// Spread-out 256-bit values (splitmix64) standing in for hashes.
    fn spread(index: u64) -> [u64; 4] {
        let mut state = index.wrapping_add(0x9E37_79B9_7F4A_7C15);
        core::array::from_fn(|_| {
            state ^= state >> 30;
            state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            state ^= state >> 27;
            state = state.wrapping_mul(0x94D0_49BB_1331_11EB);
            state ^ (state >> 31)
        })
    }

    fn check_descent<K: RegionKey + Copy + core::fmt::Debug>(kind: BtreeKind, mut keys: Vec<K>, absent: &[K]) {
        keys.sort();
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, kind);
        // 1 000 keys: 20 leaves, 4 inner nodes, one root.
        let root = builder.three_levels(&keys, 50, 5);
        for key in &keys {
            let found = builder.lookup(&root, key).unwrap().expect("present key");
            assert_eq!(found.as_bytes(), value_for(0, key).as_slice(), "{key:?}");
        }
        for key in absent {
            assert!(builder.lookup(&root, key).unwrap().is_none(), "{key:?}");
        }
    }

    #[test]
    fn term_dictionary_keys_descend_correctly_across_three_levels() {
        let keys: Vec<DictionaryShapedKey> = (0..1_000).map(dictionary_key).collect();
        let below_all = DictionaryShapedKey { kind: 0, ..dictionary_key(0) };
        let between = DictionaryShapedKey { snapshot: 1, ..dictionary_key(10) };
        let above_all = DictionaryShapedKey { kind: 9, ..dictionary_key(0) };
        check_descent(BtreeKind::TermDictionary, keys, &[below_all, between, above_all]);
    }

    #[test]
    fn chunk_hashes_descend_correctly_across_three_levels() {
        let keys: Vec<ChunkHash> = (0..1_000).map(chunk_hash).collect();
        let absent: Vec<ChunkHash> = (1_000..1_050).map(chunk_hash).collect();
        check_descent(BtreeKind::ChunkIndex, keys, &absent);
    }

    #[test]
    fn a_child_whose_first_key_is_below_its_separator_is_corruption() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1]), (ChunkHash([5, 0, 0, 0]), vec![5])]);
        let root = builder.node(1, &[(ChunkHash([3, 0, 0, 0]), leaf.to_bytes())]);
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([5, 0, 0, 0])),
            Err(StorageError::RegionCorrupt("child's first key is below its separator"))
        ));
    }

    #[test]
    fn a_child_pointer_with_a_tampered_generation_fails_the_read_with_stale_block_ref() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        let mut tampered = leaf.copies()[0];
        tampered.generation = 2;
        let fresh_root = builder.node(1, &[(ChunkHash([1, 0, 0, 0]), leaf.to_bytes())]);
        let stale_root = builder.node(1, &[(ChunkHash([1, 0, 0, 0]), NodePtr::new(&[tampered]).unwrap().to_bytes())]);
        // Every bucket the builder wrote is at generation 1.
        let mut generations = crate::alloc::BucketAllocTable::new();
        for bucket_no in 0..64 {
            generations.insert(bucket_no, crate::alloc::BucketAllocEntry::new(1, crate::alloc::BucketKind::Node, 0, 0));
        }
        let checked = |copy: &BlockRef| generations.check(copy).map(|()| (&builder.device, BUCKET_SIZE_LOG2));
        let key = ChunkHash([1, 0, 0, 0]);
        assert_eq!(tree_lookup(checked, &fresh_root, builder.kind, 1, &key).unwrap().unwrap().as_bytes(), [1]);
        assert!(matches!(
            tree_lookup(checked, &stale_root, builder.kind, 1, &key),
            Err(StorageError::StaleBlockRef { expected: 2, actual: 1 })
        ));
    }

    #[test]
    fn a_child_at_the_wrong_level_is_corruption() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        let root = builder.node(2, &[(ChunkHash([1, 0, 0, 0]), leaf.to_bytes())]);
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([1, 0, 0, 0])),
            Err(StorageError::RegionCorrupt("child level is not one below its parent's"))
        ));
    }

    fn loaded_node(dir: &TempDir) -> (FileBlockDevice, LoadedNode<u64>) {
        let device = FileBlockDevice::open(&dir.path().join("node.img"), 1 << 20).unwrap();
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 18, node_seq: 1, created_lsn: 0 };
        let node = LoadedNode::create(&device, 0, params).unwrap();
        (device, node)
    }

    #[test]
    fn modifying_one_entry_of_a_1000_entry_node_appends_one_index_and_one_data_block() {
        let dir = TempDir::new().unwrap();
        let (device, mut node) = loaded_node(&dir);
        for key in 0..1_000u64 {
            node.insert(key, key.to_le_bytes().to_vec(), key + 1);
        }
        assert_eq!(node.pin().count, 1_000);
        node.flush(&device).unwrap();
        assert!(!node.pin().is_active());
        let before = node.region().next_block();

        node.insert(500, b"changed".to_vec(), 2_000);
        assert_eq!(node.flush(&device).unwrap(), 1);
        assert_eq!(node.region().next_block(), before + 2, "one index block and one data block");
        assert_eq!(node.flush(&device).unwrap(), 0, "nothing pending writes nothing");
        assert_eq!(node.region().next_block(), before + 2);

        let reopened = LoadedNode::<u64>::open(&device, 0, BtreeKind::Forward).unwrap();
        assert_eq!(reopened.lookup(&device, &500).unwrap(), Some(b"changed".to_vec()));
        assert_eq!(reopened.lookup(&device, &499).unwrap(), Some(499u64.to_le_bytes().to_vec()));
    }

    #[test]
    fn a_delete_survives_flush_and_reopen() {
        let dir = TempDir::new().unwrap();
        let (device, mut node) = loaded_node(&dir);
        for key in 0..10u64 {
            node.insert(key, vec![key as u8], key + 1);
        }
        node.flush(&device).unwrap();
        node.remove(3, 20);
        assert_eq!(node.lookup(&device, &3).unwrap(), None, "pending delete hides the flushed entry");
        assert_eq!(node.pin().lsn_max, 20);
        node.flush(&device).unwrap();

        let reopened = LoadedNode::<u64>::open(&device, 0, BtreeKind::Forward).unwrap();
        assert_eq!(reopened.lookup(&device, &3).unwrap(), None);
        let keys: Vec<u64> = reopened.region().entries::<_, u64>(&device).unwrap().into_iter().map(|(key, _)| key).collect();
        assert_eq!(keys, [0, 1, 2, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn a_run_that_does_not_fit_stays_pending() {
        let dir = TempDir::new().unwrap();
        let device = FileBlockDevice::open(&dir.path().join("small.img"), 1 << 20).unwrap();
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 13, node_seq: 1, created_lsn: 0 };
        let mut node = LoadedNode::<u64>::create(&device, 0, params).unwrap();
        for key in 0..2_000u64 {
            node.insert(key, vec![0; 64], 1);
        }
        assert!(matches!(node.flush(&device), Err(StorageError::RegionFull { .. })));
        assert!(node.pin().is_active());
        assert_eq!(node.lookup(&device, &1_999).unwrap(), Some(vec![0; 64]));
    }

    #[test]
    fn a_node_of_another_tree_is_not_read() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let root = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        builder.kind = BtreeKind::TermDictionary;
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([1, 0, 0, 0])),
            Err(StorageError::NoReplicaVerified { replicas: 1 })
        ));
    }

    // ----- Compaction and split trees -----

    /// Fresh regions one after another from `next`, each in its own place and with its own
    /// `created_lsn`, in buckets at generation 1.
    fn consecutive_nodes(next: &mut u64) -> impl FnMut(&RegionParams) -> Result<PlacedNode, StorageError> + '_ {
        move |params: &RegionParams| {
            let offset = *next;
            *next += 1 << params.region_size_log2;
            Ok(PlacedNode { offset, created_lsn: offset, block_ref: BlockRef::from_byte_offset(0, offset, BUCKET_SIZE_LOG2, 1)? })
        }
    }

    fn big_device(dir: &TempDir) -> FileBlockDevice {
        FileBlockDevice::open(&dir.path().join("split.img"), 64 << 20).unwrap()
    }

    fn lookup_in<K: RegionKey>(device: &FileBlockDevice, root: &NodePtr, kind: BtreeKind, key: &K) -> Option<Vec<u8>> {
        tree_lookup(|_| Ok((device, BUCKET_SIZE_LOG2)), root, kind, 1, key).unwrap().map(|value| value.to_vec())
    }

    fn value_of(key: u64, width: usize) -> Vec<u8> {
        let mut value = vec![key as u8; width];
        value[..8].copy_from_slice(&key.to_le_bytes());
        value
    }

    /// A forward-kind leaf in a fresh 256 KiB region at `offset`, holding `keys` with
    /// `width`-byte values, flushed as one run.
    fn leaf_of(device: &FileBlockDevice, offset: u64, keys: impl Iterator<Item = u64>, width: usize) -> LoadedNode<u64> {
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 18, node_seq: 3, created_lsn: offset };
        let mut node = LoadedNode::create(device, offset, params).unwrap();
        for key in keys {
            node.insert(key, value_of(key, width), key + 1);
        }
        node.flush(device).unwrap();
        node
    }

    #[test]
    fn a_node_is_due_for_compaction_past_four_runs_or_three_quarters_of_its_blocks() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        let mut node = leaf_of(&device, 0, 0..10, 16);
        for run in 1..4u64 {
            node.insert(run, vec![1; 16], 100 + run);
            node.flush(&device).unwrap();
        }
        assert_eq!(node.region().run_count(), 4);
        assert!(!node.should_compact(), "four runs over few blocks");
        node.insert(5, vec![2; 16], 200);
        node.flush(&device).unwrap();
        assert!(node.should_compact(), "a fifth run");

        // 64 blocks: 20 entries of 200 bytes per data block.
        let three_quarters = leaf_of(&device, 1 << 20, 0..20 * 50, 200);
        assert_eq!(three_quarters.region().run_count(), 1);
        assert_eq!(three_quarters.region().next_block(), 52);
        assert!(three_quarters.should_compact());
        let under = leaf_of(&device, 2 << 20, 0..20 * 46, 200);
        assert_eq!(under.region().next_block(), 48);
        assert!(!under.should_compact(), "exactly three quarters");
    }

    #[test]
    fn compaction_merges_every_run_and_pending_entry_into_one_run_without_whiteouts() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        let mut node = leaf_of(&device, 0, 0..100, 16);
        node.remove(0, 200);
        node.insert(50, vec![7; 16], 201);
        node.flush(&device).unwrap();
        node.remove(1, 202);
        node.insert(1_000, vec![8; 16], 203);
        assert_eq!(node.region().run_count(), 2);
        assert_eq!(node.region().first_key::<u64>().unwrap(), Some(0), "the whiteout of 0 is still a key");

        let mut next = 1 << 20;
        let compacted = node.compact(&device, &mut consecutive_nodes(&mut next)).unwrap();
        assert_eq!(compacted.len(), 1);
        let leaf = &compacted[0];
        assert_eq!(leaf.region.run_count(), 1, "one run");
        assert_eq!(leaf.region.header().node_seq, 4, "the next node_seq");
        assert_eq!(leaf.region.journal_seq(), 203, "the newest LSN merged");
        assert_eq!(leaf.first_key, Some(2), "whiteouts dropped: 0 and 1 are no longer keys");
        assert_eq!(leaf.region.first_key::<u64>().unwrap(), Some(2));
        let reopened = Region::open(&device, leaf.region.offset(), BtreeKind::Forward).unwrap();
        let entries: Vec<(u64, Vec<u8>)> =
            reopened.entries::<_, u64>(&device).unwrap().into_iter().map(|(key, value)| (key, value.to_vec())).collect();
        let mut expected: Vec<(u64, Vec<u8>)> = (2..100).map(|key| (key, value_of(key, 16))).collect();
        expected[48].1 = vec![7; 16];
        expected.push((1_000, vec![8; 16]));
        assert_eq!(entries, expected);
        assert_eq!(node.lookup(&device, &0).unwrap(), None, "the node itself is left as it was");
        assert_eq!(Region::open(&device, 0, BtreeKind::Forward).unwrap().run_count(), 2);
    }

    #[test]
    fn a_node_past_half_its_region_splits_into_even_leaves_at_most_half_full_under_a_new_root() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        let keys = 0..19 * 46;
        let node = leaf_of(&device, 0, keys.clone(), 200);
        let mut next = 1 << 20;
        let mut place = consecutive_nodes(&mut next);
        let leaves = node.compact(&device, &mut place).unwrap();
        assert_eq!(leaves.len(), 2, "the fewest leaves at most half full");
        let counts: Vec<usize> = leaves.iter().map(|leaf| leaf.region.entries::<_, u64>(&device).unwrap().len()).collect();
        assert!(counts[0].abs_diff(counts[1]) <= 1, "spread evenly: {counts:?}");
        for leaf in &leaves {
            assert!(leaf.region.next_block() <= 32, "{} of 64 blocks", leaf.region.next_block());
            assert_eq!(leaf.region.run_count(), 1);
            assert!(!leaf.region.should_compact());
        }

        let root = rewrite_path(&device, &[], leaves, &mut place).unwrap();
        assert_eq!(root.region.header().level, 1, "a moved root that split gains an inner node");
        for key in keys {
            assert_eq!(lookup_in(&device, &root.pointer, BtreeKind::Forward, &key), Some(value_of(key, 200)), "{key}");
        }
        assert_eq!(lookup_in::<u64>(&device, &root.pointer, BtreeKind::Forward, &10_000), None);

        // Every copy passes the dereference check against generation 1; a bucket reused since fails the read.
        let mut generations = crate::alloc::BucketAllocTable::new();
        for bucket_no in 0..64 {
            let generation = if bucket_no == 1 { 2 } else { 1 };
            generations.insert(bucket_no, crate::alloc::BucketAllocEntry::new(generation, crate::alloc::BucketKind::Node, 0, 0));
        }
        let checked = |copy: &BlockRef| generations.check(copy).map(|()| (&device, BUCKET_SIZE_LOG2));
        assert!(matches!(
            tree_lookup(checked, &root.pointer, BtreeKind::Forward, 1, &0u64),
            Err(StorageError::StaleBlockRef { expected: 1, actual: 2 })
        ));
    }

    #[test]
    fn a_moved_child_rewrites_its_parent_and_the_old_root_still_reads_the_old_tree() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        let entries: Vec<(u64, Vec<u8>)> = (0..19 * 200).map(|key| (key * 2, value_of(key * 2, 200))).collect();
        let run: Vec<(u64, RunEntry<'_>)> = entries.iter().map(|(key, value)| (*key, RunEntry::Value(value))).collect();
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        let mut next = 0;
        let mut place = consecutive_nodes(&mut next);
        let old_root = write_tree(&device, params, &run, &mut place).unwrap();
        assert_eq!(old_root.region.header().level, 1);
        let children = old_root.region.entries::<_, u64>(&device).unwrap();
        assert_eq!(children.len(), 4, "full leaves of about 1 200 entries");

        // The second leaf takes an insert, compacts, and splits.
        let (separator, pointer) = &children[1];
        let child_ref = NodePtr::decode(pointer, 1).unwrap().copies()[0];
        let mut child = LoadedNode::<u64>::open(&device, child_ref.byte_offset(BUCKET_SIZE_LOG2), BtreeKind::Forward).unwrap();
        child.insert(separator + 1, b"new".to_vec(), 500);
        let moved = child.compact(&device, &mut place).unwrap();
        assert_eq!(moved.len(), 3, "a full leaf of 1 241 entries splits into leaves of at most 600");
        let new_root = rewrite_path(&device, &[(old_root.region.clone(), *separator)], moved, &mut place).unwrap();
        assert_eq!(new_root.region.header().level, 1);
        assert_eq!(new_root.region.entries::<_, u64>(&device).unwrap().len(), 3 + 3);

        assert_eq!(lookup_in(&device, &new_root.pointer, BtreeKind::Forward, &(separator + 1)), Some(b"new".to_vec()));
        assert_eq!(lookup_in::<u64>(&device, &old_root.pointer, BtreeKind::Forward, &(separator + 1)), None, "the old root is untouched");
        for (key, value) in &entries {
            assert_eq!(lookup_in(&device, &new_root.pointer, BtreeKind::Forward, key).as_ref(), Some(value), "{key}");
            assert_eq!(lookup_in(&device, &old_root.pointer, BtreeKind::Forward, key).as_ref(), Some(value), "{key}");
        }
        let walked = tree_entries::<_, u64>(|_| Ok((&device, BUCKET_SIZE_LOG2)), &new_root.pointer, BtreeKind::Forward, 1).unwrap();
        assert_eq!(walked.len(), entries.len() + 1);
    }

    #[test]
    fn a_tree_whose_inner_entries_overflow_a_node_gains_a_level() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        // 16 KiB regions: three blocks after block 0, so four 1 500-byte values per leaf and
        // about 270 children per inner node.
        let keys: Vec<DictionaryShapedKey> = {
            let mut keys: Vec<DictionaryShapedKey> = (0..3_000).map(dictionary_key).collect();
            keys.sort();
            keys
        };
        let values: Vec<Vec<u8>> = (0..keys.len()).map(|index| vec![index as u8; 1_500]).collect();
        let run: Vec<(DictionaryShapedKey, RunEntry<'_>)> =
            keys.iter().zip(&values).map(|(key, value)| (*key, RunEntry::Value(value))).collect();
        let params = RegionParams { kind: BtreeKind::TermDictionary, level: 0, region_size_log2: 14, node_seq: 0, created_lsn: 0 };
        let count = tree_node_count(14, &run).unwrap();
        let mut next = 0;
        let root = write_tree(&device, params, &run, &mut consecutive_nodes(&mut next)).unwrap();
        assert_eq!(root.region.header().level, 2, "leaves, inner nodes, one root");
        assert_eq!(next, count as u64 * (1 << 14), "the count names every region written");
        assert_eq!(root.region.offset(), 0, "the root is placed first");
        for (key, value) in keys.iter().zip(&values) {
            assert_eq!(lookup_in(&device, &root.pointer, BtreeKind::TermDictionary, key).as_ref(), Some(value));
        }
    }

    #[test]
    fn an_empty_tree_is_one_empty_leaf() {
        let dir = TempDir::new().unwrap();
        let device = big_device(&dir);
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        assert_eq!(tree_node_count::<u64>(18, &[]).unwrap(), 1);
        let mut next = 0;
        let root = write_tree::<_, u64>(&device, params, &[], &mut consecutive_nodes(&mut next)).unwrap();
        assert_eq!((root.first_key, root.region.header().level, root.region.run_count()), (None, 0, 0));
        assert!(tree_entries::<_, u64>(|_| Ok((&device, BUCKET_SIZE_LOG2)), &root.pointer, BtreeKind::Forward, 1).unwrap().is_empty());
    }
}
