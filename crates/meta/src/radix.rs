//! One origin node's radix tree of object records (METADATA-DESIGN§1): positional page regions
//! (BTREE-DESIGN§1.7), 1 536 records to a leaf and one node pointer per child in the inner
//! nodes, the record of local id `n` at slot `n % 1536` of leaf `n / 1536`.

use std::collections::{BTreeMap, BTreeSet};

use bytemuck::{Pod, Zeroable};
use mimisbrunnr_storage::{
    BLOCK_SIZE, BlockDevice, BlockRef, BtreeKind, NODE_PTR_COPY_SIZE, NodePtr, StorageError, open_first_copy,
    page_region::{Page, PageRegion, zeroed_page},
    region::{Placer, RegionParams},
};
use static_assertions::const_assert_eq;

use crate::{
    error::MetaError,
    record::{OBJECT_RECORD_SIZE, ObjectRecord},
};

/// Most inner levels above the leaves: enough for every 48-bit local id at any R.
pub const MAX_LEVELS: u8 = 4;

/// `ObjectRecord` slots per leaf (METADATA-DESIGN§1 "Node capacities").
pub const LEAF_RECORDS: u64 = (NODE_BYTES / OBJECT_RECORD_SIZE) as u64;

const REGION_SIZE_LOG2: u8 = 18;
/// Record-array pages per node: ¾ of its blocks.
const NODE_PAGES: u16 = 48;
const NODE_BYTES: usize = NODE_PAGES as usize * BLOCK_SIZE;
const RECORDS_PER_PAGE: u64 = (BLOCK_SIZE / OBJECT_RECORD_SIZE) as u64;
const LOCAL_ID_SPACE: u64 = 1 << 48;

const_assert_eq!(LEAF_RECORDS, 1536);

/// Child slots per inner node at `replicas` copies per node (METADATA-DESIGN§1).
pub const fn inner_slots(replicas: usize) -> u64 {
    (NODE_BYTES / (NODE_PTR_COPY_SIZE * replicas)) as u64
}

/// The kind header of a radix node: where in the id space it belongs.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable, PartialEq, Eq)]
pub struct RadixNodeHeader {
    /// `[0..8]` the first local id under the node.
    pub first_local: u64,
    /// `[8..10]` the origin node whose records it holds.
    pub node_id: u16,
    /// `[10..16]` zero.
    pub _reserved: [u8; 6],
}

const_assert_eq!(core::mem::size_of::<RadixNodeHeader>(), 16);

#[derive(Clone, Debug)]
struct RadixNode {
    pointer: NodePtr,
    region: PageRegion,
}

/// The tree. A node at level `l` with index `i` holds the children `i × slots .. (i + 1) × slots`
/// of level `l − 1`; the leaf of a local id is `local / 1536`.
///
/// shortcut: every node's block 0 and page-run indexes are read when the tree is opened and
/// stay in memory; open leaves on first use once a pool holds many millions of objects.
#[derive(Clone, Debug)]
pub(crate) struct Radix {
    node_id: u16,
    /// Child slots per inner node.
    slots: u64,
    /// The nodes of each level by index, the leaves first and the root alone, at index 0, last.
    /// No levels when no leaf is left.
    levels: Vec<BTreeMap<u64, RadixNode>>,
}

impl Radix {
    /// An empty tree of `node_id`'s records.
    // TODO(ENGINE15): nodes written to R copies; until then every pointer names one.
    pub(crate) fn new(node_id: u16) -> Self {
        Self { node_id, slots: inner_slots(1), levels: Vec::new() }
    }

    /// Open the tree whose root `root` names, `root_level` inner levels above its leaves, each
    /// node through `resolve`, as the root committed at `committed_lsn` left it
    /// ([`PageRegion::open_as_of`]).
    pub(crate) fn open<'device, D: BlockDevice + 'device>(
        resolve: &impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
        node_id: u16,
        root: &NodePtr,
        root_level: u8,
        committed_lsn: u64,
    ) -> Result<Self, MetaError> {
        if root_level > MAX_LEVELS {
            return Err(StorageError::RegionCorrupt("an object radix is deeper than the id space").into());
        }
        let mut tree = Self { node_id, slots: inner_slots(root.replicas()), levels: Vec::new() };
        let mut level_nodes = BTreeMap::from([(0, tree.open_node(resolve, root, root_level, 0, committed_lsn)?)]);
        for level in (0..=root_level).rev() {
            let mut below = BTreeMap::new();
            if level > 0 {
                for (index, (device, node)) in &level_nodes {
                    for (slot, pointer) in child_pointers(*device, &node.region, root.replicas(), tree.slots)? {
                        let child = index * tree.slots + slot;
                        let opened = tree.open_node(resolve, &pointer, level - 1, child, committed_lsn)?;
                        below.insert(child, opened);
                    }
                }
            }
            tree.levels.push(level_nodes.into_iter().map(|(index, (_, node))| (index, node)).collect());
            level_nodes = below;
        }
        tree.levels.reverse();
        Ok(tree)
    }

    fn open_node<'device, D: BlockDevice + 'device>(
        &self,
        resolve: &impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
        pointer: &NodePtr,
        level: u8,
        index: u64,
        committed_lsn: u64,
    ) -> Result<(&'device D, RadixNode), MetaError> {
        let expected = self.node_header(level, index)?;
        let (device, region) = open_first_copy(resolve, pointer, |device, offset| {
            let region = PageRegion::open_as_of(device, offset, BtreeKind::ObjectTable, committed_lsn)?;
            if region.header().level != level
                || region.logical_pages() != NODE_PAGES
                || region.kind_header() != bytemuck::bytes_of(&expected)
            {
                return Err(StorageError::RegionCorrupt("an object radix node is not the one its parent names"));
            }
            Ok(region)
        })?;
        Ok((device, RadixNode { pointer: pointer.clone(), region }))
    }

    /// The kind header of the node at `index` of `level`.
    fn node_header(&self, level: u8, index: u64) -> Result<RadixNodeHeader, MetaError> {
        let first_local = self
            .slots
            .checked_pow(u32::from(level))
            .and_then(|leaves| leaves.checked_mul(index)?.checked_mul(LEAF_RECORDS))
            .filter(|first_local| *first_local < LOCAL_ID_SPACE)
            .ok_or(StorageError::RegionCorrupt("an object radix node lies past the id space"))?;
        Ok(RadixNodeHeader { first_local, node_id: self.node_id, _reserved: [0; 6] })
    }

    /// The pointer to the root and the inner levels above the leaves; `None` when no leaf is
    /// left.
    pub(crate) fn root(&self) -> Option<(&NodePtr, u8)> {
        let root = self.levels.last()?.get(&0)?;
        Some((&root.pointer, (self.levels.len() - 1) as u8))
    }

    /// Every node's pointer and `region_size_log2`.
    pub(crate) fn regions(&self) -> impl Iterator<Item = (NodePtr, u8)> {
        self.levels.iter().flat_map(BTreeMap::values).map(|node| (node.pointer.clone(), REGION_SIZE_LOG2))
    }

    /// The indexes of the leaves, ascending.
    pub(crate) fn leaves(&self) -> impl Iterator<Item = u64> {
        self.levels.first().into_iter().flat_map(|leaves| leaves.keys().copied())
    }

    pub(crate) fn has_leaf(&self, index: u64) -> bool {
        self.levels.first().is_some_and(|leaves| leaves.contains_key(&index))
    }

    /// Whether a node left out runs newer than the committed root and must move.
    pub(crate) fn has_dropped_runs(&self) -> bool {
        self.levels.iter().flat_map(BTreeMap::values).any(|node| node.region.has_dropped_runs())
    }

    /// The record of `local`; `None` when its leaf does not exist or it was never allocated.
    pub(crate) fn record<D: BlockDevice>(&self, device: &D, local: u64) -> Result<Option<ObjectRecord>, MetaError> {
        let Some(leaf) = self.levels.first().and_then(|leaves| leaves.get(&(local / LEAF_RECORDS))) else {
            return Ok(None);
        };
        let page = leaf.region.read_page(device, page_of(local))?;
        decode_slot(&page, (local % RECORDS_PER_PAGE) as usize)
    }

    /// The allocated records of leaf `index`, ascending by local id.
    pub(crate) fn leaf_records<D: BlockDevice>(&self, device: &D, index: u64) -> Result<BTreeMap<u64, ObjectRecord>, MetaError> {
        self.records_with(device, index, &BTreeMap::new())
    }

    /// [`Self::leaf_records`] with the pages of `changed` in place of the leaf's own.
    fn records_with<D: BlockDevice>(
        &self,
        device: &D,
        index: u64,
        changed: &BTreeMap<u16, Page>,
    ) -> Result<BTreeMap<u64, ObjectRecord>, MetaError> {
        let leaf = self.levels.first().and_then(|leaves| leaves.get(&index));
        let mut records = BTreeMap::new();
        for page_no in 0..NODE_PAGES {
            let stored;
            let page = match (changed.get(&page_no), leaf) {
                (Some(page), _) => page,
                (None, Some(leaf)) => {
                    stored = leaf.region.read_page(device, page_no)?;
                    &stored
                }
                (None, None) => continue,
            };
            let first = index * LEAF_RECORDS + u64::from(page_no) * RECORDS_PER_PAGE;
            for slot in 0..RECORDS_PER_PAGE {
                if let Some(record) = decode_slot(page, slot as usize)? {
                    records.insert(first + slot, record);
                }
            }
        }
        Ok(records)
    }

    /// Record `changes`, by local id and journaled at or before `lsn`: each changed leaf gets
    /// its changed pages as one appended run, or moves to a fresh region from `place` when the
    /// run does not fit, and the inner nodes above a moved leaf take its new pointer the same
    /// way, a level added above a root whose range an id exceeds. A leaf wholly below
    /// `next_local` left with only `Cleared` records is dropped, and an inner node without
    /// children after it. A node opened without its newest runs moves, changed or not.
    ///
    /// On error the tree is unusable: the caller works on a copy.
    pub(crate) fn write<D: BlockDevice>(
        &mut self,
        device: &D,
        changes: &[(u64, ObjectRecord)],
        next_local: u64,
        lsn: u64,
        place: &mut Placer<'_>,
    ) -> Result<(), MetaError> {
        let old_root_level = self.levels.len().checked_sub(1);
        let mut by_leaf: BTreeMap<u64, Vec<&(u64, ObjectRecord)>> = BTreeMap::new();
        for index in self.with_dropped_runs(0) {
            by_leaf.entry(index).or_default();
        }
        for change in changes {
            by_leaf.entry(change.0 / LEAF_RECORDS).or_default().push(change);
        }

        // The children whose slot in the level above changes.
        let mut moved = BTreeSet::new();
        for (index, changed) in by_leaf {
            let mut pages: BTreeMap<u16, Page> = BTreeMap::new();
            let mut clears = false;
            for (local, record) in changed {
                let page = match pages.entry(page_of(*local)) {
                    std::collections::btree_map::Entry::Occupied(page) => page.into_mut(),
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(match self.levels.first().and_then(|leaves| leaves.get(&index)) {
                            Some(leaf) => leaf.region.read_page(device, page_of(*local))?,
                            None => zeroed_page(),
                        })
                    }
                };
                let at = (local % RECORDS_PER_PAGE) as usize * OBJECT_RECORD_SIZE;
                bytemuck::cast_slice_mut::<u64, u8>(&mut page[..])[at..at + OBJECT_RECORD_SIZE].copy_from_slice(record.as_bytes());
                clears |= record.is_cleared();
            }
            // Ids are still allocated under the leaf the high-water lies in.
            let settled = (index + 1) * LEAF_RECORDS <= next_local;
            if clears && settled && self.records_with(device, index, &pages)?.values().all(ObjectRecord::is_cleared) {
                if self.levels.first_mut().is_some_and(|leaves| leaves.remove(&index).is_some()) {
                    moved.insert(index);
                }
            } else if self.write_node(device, 0, index, &pages, lsn, place)? {
                moved.insert(index);
            }
        }

        let last_leaf = self.leaves().last().unwrap_or(0);
        let mut root_level = old_root_level.unwrap_or(0);
        while last_leaf / self.slots.pow(root_level as u32) != 0 {
            root_level += 1;
        }
        for level in 1..=root_level {
            let mut parents: BTreeSet<u64> = moved.iter().map(|child| child / self.slots).collect();
            parents.extend(self.with_dropped_runs(level));
            if old_root_level.is_some_and(|old_root_level| level > old_root_level) {
                // The old root becomes a new root's first child, moved or not.
                parents.insert(0);
            }
            let mut moved_here = BTreeSet::new();
            for index in parents {
                let children = index * self.slots..(index + 1) * self.slots;
                let node = self.levels.get(level).and_then(|nodes| nodes.get(&index));
                let mut below = self.levels.get(level - 1).into_iter().flat_map(|nodes| nodes.range(children.clone())).peekable();
                if below.peek().is_none() {
                    if self.levels.get_mut(level).is_some_and(|nodes| nodes.remove(&index).is_some()) {
                        moved_here.insert(index);
                    }
                    continue;
                }
                let mut image = vec![0u8; NODE_BYTES];
                let slot_size = NODE_BYTES / self.slots as usize;
                let slot_range = |child: u64| {
                    let at = (child - children.start) as usize * slot_size;
                    at..at + slot_size
                };
                let mut written_slots = Vec::new();
                for (child, below) in below {
                    below.pointer.encode_into(&mut image[slot_range(*child)])?;
                    if node.is_none() {
                        written_slots.push(slot_range(*child));
                    }
                }
                written_slots.extend(moved.range(children.clone()).map(|child| slot_range(*child)));
                let page_nos: BTreeSet<usize> =
                    written_slots.iter().flat_map(|range| range.start / BLOCK_SIZE..=(range.end - 1) / BLOCK_SIZE).collect();
                let pages = page_nos
                    .into_iter()
                    .map(|page_no| {
                        let mut page = zeroed_page();
                        bytemuck::cast_slice_mut::<u64, u8>(&mut page[..])
                            .copy_from_slice(&image[page_no * BLOCK_SIZE..(page_no + 1) * BLOCK_SIZE]);
                        (page_no as u16, page)
                    })
                    .collect();
                if self.write_node(device, level, index, &pages, lsn, place)? {
                    moved_here.insert(index);
                }
            }
            moved = moved_here;
        }
        if self.levels.last().is_some_and(BTreeMap::is_empty) {
            self.levels.clear();
        }
        Ok(())
    }

    /// The nodes of `level` that must move.
    fn with_dropped_runs(&self, level: usize) -> Vec<u64> {
        let nodes = self.levels.get(level).into_iter().flatten();
        nodes.filter(|(_, node)| node.region.has_dropped_runs()).map(|(index, _)| *index).collect()
    }

    /// Write the changed `pages` of the node at `index` of `level`, new or not; returns whether
    /// it lies in a fresh region now.
    fn write_node<D: BlockDevice>(
        &mut self,
        device: &D,
        level: usize,
        index: u64,
        pages: &BTreeMap<u16, Page>,
        lsn: u64,
        place: &mut Placer<'_>,
    ) -> Result<bool, MetaError> {
        let header = self.node_header(level as u8, index)?;
        if self.levels.len() <= level {
            self.levels.resize_with(level + 1, BTreeMap::new);
        }
        let nodes = &mut self.levels[level];
        let pages: Vec<(u16, &Page)> = pages.iter().map(|(page_no, page)| (*page_no, page)).collect();
        let node_seq = match nodes.get_mut(&index) {
            Some(node) if node.region.has_room_for(pages.len()) => {
                node.region.write_pages(device, lsn, &pages)?;
                return Ok(false);
            }
            Some(node) => node.region.header().node_seq + 1,
            None => 0,
        };
        let mut params = RegionParams {
            kind: BtreeKind::ObjectTable,
            level: level as u8,
            region_size_log2: REGION_SIZE_LOG2,
            node_seq,
            created_lsn: 0,
        };
        let placed = place(&params)?;
        params.created_lsn = placed.created_lsn;
        let region = match nodes.get(&index) {
            Some(node) => node.region.compact_into(device, placed.offset, params, lsn, &pages)?,
            None => {
                let mut region =
                    PageRegion::create(device, placed.offset, params, NODE_PAGES, false, bytemuck::bytes_of(&header))?;
                region.write_pages(device, lsn, &pages)?;
                region
            }
        };
        nodes.insert(index, RadixNode { pointer: NodePtr::new(&[placed.block_ref])?, region });
        Ok(true)
    }
}

/// The page of its leaf that holds the record of `local`.
fn page_of(local: u64) -> u16 {
    (local % LEAF_RECORDS / RECORDS_PER_PAGE) as u16
}

/// The record in `slot` of a leaf page; `None` for one never allocated.
fn decode_slot(page: &Page, slot: usize) -> Result<Option<ObjectRecord>, MetaError> {
    let bytes: &[u8] = bytemuck::cast_slice(&page[..]);
    let bytes = &bytes[slot * OBJECT_RECORD_SIZE..(slot + 1) * OBJECT_RECORD_SIZE];
    if bytes.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    ObjectRecord::decode(bytes).map(Some)
}

/// The occupied slots of an inner node and the child each names.
fn child_pointers<D: BlockDevice>(
    device: &D,
    region: &PageRegion,
    replicas: usize,
    slots: u64,
) -> Result<Vec<(u64, NodePtr)>, MetaError> {
    let mut image = Vec::with_capacity(NODE_BYTES);
    for page_no in 0..NODE_PAGES {
        image.extend_from_slice(bytemuck::cast_slice(&region.read_page(device, page_no)?[..]));
    }
    let occupied = (0..slots).zip(image.chunks_exact(NODE_BYTES / slots as usize)).filter(|(_, slot)| slot.iter().any(|byte| *byte != 0));
    let children = occupied.map(|(slot, bytes)| Ok((slot, NodePtr::decode(bytes, replicas)?))).collect::<Result<Vec<_>, MetaError>>()?;
    if children.is_empty() {
        return Err(StorageError::RegionCorrupt("an inner object radix node has no children").into());
    }
    Ok(children)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_inner_levels_reach_every_local_id_at_every_replica_count() {
        assert_eq!((inner_slots(1), inner_slots(2), inner_slots(4)), (12_288, 6_144, 3_072));
        let last_leaf = (LOCAL_ID_SPACE - 1) / LEAF_RECORDS;
        for (replicas, levels) in [(1, 3), (2, 3), (3, 4), (4, 4)] {
            assert_eq!(last_leaf / inner_slots(replicas).pow(levels), 0, "R = {replicas}");
            assert_ne!(last_leaf / inner_slots(replicas).pow(levels - 1), 0, "R = {replicas}");
        }
    }
}
