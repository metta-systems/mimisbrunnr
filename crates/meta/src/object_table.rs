//! The object table (METADATA-DESIGN§1): the record of every object, in one radix tree per
//! origin node (`radix.rs`), their roots and id high-waters in the `ObjectRoots` tree
//! (METADATA-DESIGN§1.4). Records stay on the device and are read through it
//! (ENGINE-DESIGN§2); memory holds those changed since the last flush.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use mimisbrunnr_storage::{
    BlockDevice, BtreeKind, NODE_PTR_COPY_SIZE, NodePtr, SplitTree, StorageError, TreeRegions,
    region::{FieldKind, Placer, RefCheck, RegionKey, RegionParams, RunEntry},
    write_tree,
};
use mimisbrunnr_types::ObjectId;
use static_assertions::const_assert_eq;

use crate::{
    error::MetaError,
    radix::{LEAF_RECORDS, Radix},
    record::ObjectRecord,
};

const REGION_SIZE_LOG2: u8 = 18;

/// `ObjectRoots` key: the origin node's `NodeId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OriginNode(u16);

impl RegionKey for OriginNode {
    const FIELDS: &'static [FieldKind] = &[FieldKind::Unsigned];

    fn field_values(&self, out: &mut [u64]) {
        out[0] = u64::from(self.0);
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let node_id = u16::try_from(fields[0]).map_err(|_| StorageError::RegionCorrupt("object roots node id out of range"))?;
        Ok(Self(node_id))
    }
}

/// The fixed part of an `ObjectRootEntry` (METADATA-DESIGN§1.4); the root's `NodePtr` follows,
/// all zero when the radix is empty.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ObjectRootHead {
    /// `[0..8]` one past the largest local id ever seen.
    next_local: u64,
    /// `[8..9]` inner levels above the leaves.
    root_level: u8,
    /// `[9..16]` zero.
    _reserved: [u8; 7],
}

const ROOT_HEAD_SIZE: usize = core::mem::size_of::<ObjectRootHead>();
const_assert_eq!(ROOT_HEAD_SIZE, 16);

/// One origin node's records.
struct Origin {
    next_local: u64,
    radix: Radix,
}

/// Every object's record, by raw `ObjectId`.
#[derive(Default)]
pub struct ObjectTable {
    origins: BTreeMap<u16, Origin>,
    /// Records changed since the last flush: only creation, content, state and replica
    /// changes touch records (METADATA-DESIGN§1 "COW write path").
    changed: BTreeMap<u64, ObjectRecord>,
    /// The `ObjectRoots` entries as last written or loaded.
    written_roots: Vec<(OriginNode, Vec<u8>)>,
    /// Where the `ObjectRoots` tree lies, once written or loaded.
    roots: Option<TreeRegions>,
    /// The device the radixes were read from or written to.
    device: Option<Arc<dyn BlockDevice>>,
}

impl std::fmt::Debug for ObjectTable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObjectTable")
            .field("origins", &self.origins.keys())
            .field("changed", &self.changed.len())
            .finish()
    }
}

impl ObjectTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Open the radixes the `ObjectRoots` tree at `roots` names on `device`, every copy a
    /// pointer names passing `check` before it is read, as the root committed at
    /// `committed_lsn` left them.
    pub fn load(device: &Arc<dyn BlockDevice>, check: &RefCheck<'_>, roots: &NodePtr, committed_lsn: u64) -> Result<Self, MetaError> {
        let resolve = |copy: &mimisbrunnr_storage::BlockRef| Ok((device, check(copy)?));
        let roots_tree = SplitTree::<OriginNode>::open(resolve, roots, BtreeKind::ObjectRoots, committed_lsn)?;
        let mut table = Self::new();
        for (origin, entry) in roots_tree.entries(device)? {
            let expected = ROOT_HEAD_SIZE + NODE_PTR_COPY_SIZE * roots.replicas();
            if entry.len() != expected {
                return Err(MetaError::BufferTooSmall { needed: expected, got: entry.len() });
            }
            let (head, pointer) = entry.split_at(ROOT_HEAD_SIZE);
            let head: ObjectRootHead = bytemuck::pod_read_unaligned(head);
            let radix = if pointer.iter().all(|byte| *byte == 0) {
                Radix::new(origin.0)
            } else {
                Radix::open(&resolve, origin.0, &NodePtr::decode(pointer, roots.replicas())?, head.root_level, committed_lsn)?
            };
            table.origins.insert(origin.0, Origin { next_local: head.next_local, radix });
            table.written_roots.push((origin, entry.to_vec()));
        }
        table.roots = Some(TreeRegions {
            root: roots.clone(),
            nodes: roots_tree.regions().map(|(pointer, region)| (pointer.clone(), region.header().region_size_log2)).collect(),
        });
        table.device = Some(Arc::clone(device));
        Ok(table)
    }

    /// Insert (or overwrite) the record of raw object id `oid`.
    pub fn insert(&mut self, oid: u64, record: ObjectRecord) {
        let (node_id, local) = parts(oid);
        let origin = self.origins.entry(node_id).or_insert_with(|| Origin { next_local: 0, radix: Radix::new(node_id) });
        origin.next_local = origin.next_local.max(local + 1);
        self.changed.insert(oid, record);
    }

    /// The record of raw object id `oid`; `None` when it was never allocated. Below its origin
    /// node's id high-water, an id whose leaf was dropped reads as [`ObjectRecord::cleared`]
    /// (METADATA-DESIGN§1 "Cleared leaves").
    pub fn get(&self, oid: u64) -> Result<Option<ObjectRecord>, MetaError> {
        if let Some(record) = self.changed.get(&oid) {
            return Ok(Some(*record));
        }
        let (node_id, local) = parts(oid);
        let Some(origin) = self.origins.get(&node_id).filter(|origin| local < origin.next_local) else {
            return Ok(None);
        };
        let leaf = local / LEAF_RECORDS;
        if origin.radix.has_leaf(leaf) {
            return match &self.device {
                Some(device) => origin.radix.record(device, local),
                None => Ok(None),
            };
        }
        let first = oid - local % LEAF_RECORDS;
        let leaf_begun = self.changed.range(first..first + LEAF_RECORDS).next().is_some();
        Ok((!leaf_begun).then(ObjectRecord::cleared))
    }

    /// Whether `oid` names an object: one allocated and not yet cleared.
    pub fn contains(&self, oid: u64) -> Result<bool, MetaError> {
        Ok(self.get(oid)?.is_some_and(|record| !record.is_cleared()))
    }

    /// The record of an object the table [contains](Self::contains), to change; it counts as
    /// changed.
    pub fn get_mut(&mut self, oid: u64) -> Result<Option<&mut ObjectRecord>, MetaError> {
        match self.get(oid)?.filter(|record| !record.is_cleared()) {
            Some(record) => Ok(Some(self.changed.entry(oid).or_insert(record))),
            None => Ok(None),
        }
    }

    /// Whether a record changed since the last flush or load.
    pub fn is_dirty(&self) -> bool {
        !self.changed.is_empty()
    }

    /// One past the largest local id ever seen of `node_id`'s objects.
    pub fn next_local(&self, node_id: u16) -> u64 {
        self.origins.get(&node_id).map_or(0, |origin| origin.next_local)
    }

    /// Call `visit` with every record the table holds, in ascending id order, reading one leaf
    /// at a time.
    pub fn for_each(&self, mut visit: impl FnMut(u64, &ObjectRecord)) -> Result<(), MetaError> {
        for (node_id, origin) in &self.origins {
            let first = ObjectId::from_parts(*node_id, 0).to_u64();
            let changed = self.changed.range(first..=ObjectId::from_parts(*node_id, u64::MAX).to_u64());
            let mut leaves: BTreeSet<u64> = origin.radix.leaves().collect();
            leaves.extend(changed.map(|(oid, _)| (oid - first) / LEAF_RECORDS));
            for leaf in leaves {
                let mut records = match &self.device {
                    Some(device) => origin.radix.leaf_records(device, leaf)?,
                    None => BTreeMap::new(),
                };
                let from = first + leaf * LEAF_RECORDS;
                records.extend(self.changed.range(from..from + LEAF_RECORDS).map(|(oid, record)| (oid - first, *record)));
                for (local, record) in &records {
                    visit(first + local, record);
                }
            }
        }
        Ok(())
    }

    /// How many records the table holds; reads every leaf.
    pub fn count(&self) -> Result<usize, MetaError> {
        let mut count = 0;
        self.for_each(|_, _| count += 1)?;
        Ok(count)
    }

    /// Write the changed records, journaled at or before `lsn`, into their radixes on `device`,
    /// always the same one ([`Radix::write`]), and, when a radix's root or high-water changed,
    /// the `ObjectRoots` tree whole into fresh regions from `place`: its changes have no
    /// journal ops (BTREE-DESIGN§1.2). On error the table is as before, and a later flush
    /// writes the same records.
    pub fn flush(&mut self, device: &Arc<dyn BlockDevice>, place: &mut Placer<'_>, lsn: u64) -> Result<(), MetaError> {
        let mut written = BTreeMap::new();
        let mut entries = Vec::with_capacity(self.origins.len());
        for (node_id, origin) in &self.origins {
            let first = ObjectId::from_parts(*node_id, 0).to_u64();
            let changed = self.changed.range(first..=ObjectId::from_parts(*node_id, u64::MAX).to_u64());
            let changes: Vec<(u64, ObjectRecord)> = changed.map(|(oid, record)| (oid - first, *record)).collect();
            let radix = if changes.is_empty() && !origin.radix.has_dropped_runs() {
                &origin.radix
            } else {
                let mut radix = origin.radix.clone();
                radix.write(device, &changes, origin.next_local, lsn, place)?;
                written.entry(*node_id).or_insert(radix)
            };
            entries.push((OriginNode(*node_id), root_entry(origin.next_local, radix)));
        }
        if entries != self.written_roots {
            self.roots = Some(write_roots(device, &entries, place)?);
            self.written_roots = entries;
        }
        for (node_id, radix) in written {
            if let Some(origin) = self.origins.get_mut(&node_id) {
                origin.radix = radix;
            }
        }
        self.changed.clear();
        self.device = Some(Arc::clone(device));
        Ok(())
    }

    /// Where the table lies, once written or loaded: the `ObjectRoots` root and every region of
    /// that tree and of the radixes.
    pub fn regions(&self) -> Option<TreeRegions> {
        self.roots.as_ref().map(|roots| {
            let mut nodes = roots.nodes.clone();
            nodes.extend(self.origins.values().flat_map(|origin| origin.radix.regions()));
            TreeRegions { root: roots.root.clone(), nodes }
        })
    }
}

/// The origin node and local id of raw object id `oid`.
fn parts(oid: u64) -> (u16, u64) {
    let oid = ObjectId::from_u64(oid);
    (oid.node_id(), oid.local_seq())
}

fn root_entry(next_local: u64, radix: &Radix) -> Vec<u8> {
    let (pointer, root_level) = match radix.root() {
        Some((pointer, root_level)) => (pointer.to_bytes(), root_level),
        // TODO(ENGINE15): as wide as R copies.
        None => (vec![0; NODE_PTR_COPY_SIZE], 0),
    };
    let head = ObjectRootHead { next_local, root_level, _reserved: [0; 7] };
    [bytemuck::bytes_of(&head), &pointer].concat()
}

fn write_roots(device: &Arc<dyn BlockDevice>, entries: &[(OriginNode, Vec<u8>)], place: &mut Placer<'_>) -> Result<TreeRegions, MetaError> {
    let params = RegionParams {
        kind: BtreeKind::ObjectRoots,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    };
    let run: Vec<(OriginNode, RunEntry<'_>)> = entries.iter().map(|(origin, entry)| (*origin, RunEntry::Value(entry))).collect();
    let mut nodes = Vec::new();
    let mut record_placed = |params: &RegionParams| {
        let placed = place(params)?;
        nodes.push((NodePtr::new(&[placed.block_ref])?, params.region_size_log2));
        Ok(placed)
    };
    let root = write_tree(device, params, &run, &mut record_placed)?.pointer;
    Ok(TreeRegions { root, nodes })
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::{
        FileBlockDevice,
        region::{bare_check, sequential_placer},
    };
    use tempfile::TempDir;

    use super::*;

    fn fresh_device() -> (TempDir, Arc<dyn BlockDevice>) {
        let dir = TempDir::new().unwrap();
        let device = FileBlockDevice::open(&dir.path().join("object_table.img"), 1 << 30).unwrap();
        (dir, Arc::new(device))
    }

    fn rec(id: u64) -> ObjectRecord {
        let mut record = ObjectRecord::new();
        assert!(record.set_inline(&id.to_le_bytes(), [(id & 0xff) as u8; 32]));
        record.created_ns = 1_700_000_000_000_000_000;
        record
    }

    fn oid(node_id: u16, local: u64) -> u64 {
        ObjectId::from_parts(node_id, local).to_u64()
    }

    fn reload(device: &Arc<dyn BlockDevice>, table: &ObjectTable, committed_lsn: u64) -> ObjectTable {
        ObjectTable::load(device, &bare_check, &table.regions().unwrap().root, committed_lsn).unwrap()
    }

    fn levels(table: &ObjectTable, node_id: u16) -> Option<u8> {
        table.origins[&node_id].radix.root().map(|(_, root_level)| root_level)
    }

    #[test]
    fn five_thousand_records_of_two_origin_nodes_with_equal_local_ids_round_trip() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        // Dense from 1, then spread over the id space, to its last id; leaves far apart cost a
        // region each, so one node's only.
        let mut locals: Vec<u64> = (1..=2_000).chain((1..500).map(|step| step * ((1 << 48) / 500))).collect();
        locals.push((1 << 48) - 1);
        for local in &locals {
            table.insert(oid(1, *local), rec(oid(1, *local)));
        }
        for local in 1..=2_500 {
            table.insert(oid(7, local), rec(oid(7, local)));
        }
        assert_eq!(table.count().unwrap(), 5_000);
        table.flush(&device, &mut place, 1).unwrap();
        assert_eq!((levels(&table, 1), levels(&table, 7)), (Some(3), Some(1)));
        for table in [&table, &reload(&device, &table, 1)] {
            for id in locals.iter().map(|local| oid(1, *local)).chain((1..=2_500).map(|local| oid(7, local))) {
                assert_eq!(table.get(id).unwrap(), Some(rec(id)));
            }
            assert_eq!(table.count().unwrap(), 5_000);
            assert_eq!((table.next_local(1), table.next_local(7), table.next_local(2)), (1 << 48, 2_501, 0));
            assert_eq!(table.get(oid(7, 2_501)).unwrap(), None);
            assert_eq!(table.get(oid(2, 1)).unwrap(), None);
        }
    }

    #[test]
    fn a_far_id_grows_the_root_and_the_old_root_stays_its_first_child() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        for local in 0..LEAF_RECORDS {
            table.insert(oid(1, local), rec(local));
        }
        table.flush(&device, &mut place, 1).unwrap();
        assert_eq!(levels(&table, 1), Some(0));
        let first_leaf = table.origins[&1].radix.root().unwrap().0.clone();
        // Two levels at once.
        let far = LEAF_RECORDS * 12_288 * 3 + 5;
        table.insert(oid(1, far), rec(far));
        table.flush(&device, &mut place, 2).unwrap();
        assert_eq!(levels(&table, 1), Some(2));
        assert!(table.regions().unwrap().nodes.iter().any(|(pointer, _)| *pointer == first_leaf), "not rewritten");
        let back = reload(&device, &table, 2);
        assert_eq!(back.count().unwrap(), 1_537);
        assert_eq!(back.get(oid(1, 1_535)).unwrap(), Some(rec(1_535)));
        assert_eq!(back.get(oid(1, far)).unwrap(), Some(rec(far)));
    }

    #[test]
    fn slots_never_allocated_in_a_leaf_read_as_absent_before_and_after_a_reload() {
        let (_dir, device) = fresh_device();
        let mut table = ObjectTable::new();
        for local in [5, 1_535, 1_536] {
            table.insert(oid(1, local), rec(local));
        }
        let check = |table: &ObjectTable| {
            for (local, present) in [(4, false), (5, true), (6, false), (1_534, false), (1_535, true), (1_536, true)] {
                assert_eq!(table.get(oid(1, local)).unwrap().is_some(), present, "{local}");
            }
        };
        check(&table);
        table.flush(&device, &mut sequential_placer(0), 1).unwrap();
        check(&table);
        check(&reload(&device, &table, 1));
    }

    #[test]
    fn a_changed_record_appends_one_page_and_a_full_leaf_moves_with_its_parent_s_slot() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        for local in 0..LEAF_RECORDS * 2 {
            table.insert(oid(1, local), rec(local));
        }
        table.flush(&device, &mut place, 1).unwrap();
        let regions = |table: &ObjectTable| table.regions().unwrap().nodes.into_iter().map(|(pointer, _)| pointer).collect::<Vec<_>>();
        let before = regions(&table);
        // Block 0 and a run of 48 pages leave 14 blocks: seven runs of one page.
        for round in 1..=7 {
            table.get_mut(oid(1, 3)).unwrap().unwrap().modified_ns = round;
            table.flush(&device, &mut place, 1 + round as u64).unwrap();
            assert_eq!(regions(&table), before, "round {round} appends");
        }
        table.get_mut(oid(1, 3)).unwrap().unwrap().modified_ns = 8;
        table.flush(&device, &mut place, 9).unwrap();
        let after = regions(&table);
        let kept = after.iter().filter(|pointer| before.contains(pointer)).count();
        assert_eq!((after.len(), kept), (4, 3), "one leaf moved, its parent took the slot in a page run");
        let back = reload(&device, &table, 9);
        assert_eq!(back.get(oid(1, 3)).unwrap().unwrap().modified_ns, 8);
        assert_eq!(back.get(oid(1, LEAF_RECORDS + 3)).unwrap(), Some(rec(LEAF_RECORDS + 3)));
        assert_eq!(back.count().unwrap(), 3_072);
    }

    #[test]
    fn a_leaf_of_cleared_records_is_dropped_and_its_ids_read_as_cleared() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        let next = LEAF_RECORDS + 10;
        for local in 0..next {
            table.insert(oid(1, local), rec(local));
        }
        table.flush(&device, &mut place, 1).unwrap();
        for local in 0..LEAF_RECORDS - 1 {
            table.insert(oid(1, local), ObjectRecord::cleared());
        }
        table.flush(&device, &mut place, 2).unwrap();
        assert_eq!(table.origins[&1].radix.leaves().collect::<Vec<_>>(), [0, 1], "one record is left");
        table.insert(oid(1, LEAF_RECORDS - 1), ObjectRecord::cleared());
        table.flush(&device, &mut place, 3).unwrap();
        assert_eq!(table.origins[&1].radix.leaves().collect::<Vec<_>>(), [1]);
        // The leaf the next id falls in stays, cleared or not.
        for local in LEAF_RECORDS..next {
            table.insert(oid(1, local), ObjectRecord::cleared());
        }
        table.flush(&device, &mut place, 4).unwrap();
        let mut back = reload(&device, &table, 4);
        assert_eq!(back.get(oid(1, 7)).unwrap(), Some(ObjectRecord::cleared()));
        assert!(!back.contains(oid(1, 7)).unwrap() && back.get_mut(oid(1, 7)).unwrap().is_none());
        assert_eq!((back.next_local(1), back.get(oid(1, next)).unwrap()), (next, None));

        // Every leaf dropped: an empty radix keeps the high-water, and grows again.
        for local in next..LEAF_RECORDS * 2 {
            back.insert(oid(1, local), ObjectRecord::cleared());
        }
        back.flush(&device, &mut place, 5).unwrap();
        assert_eq!(levels(&back, 1), None);
        assert_eq!(back.regions().unwrap().nodes.len(), 1, "the object roots alone");
        let mut back = reload(&device, &back, 5);
        assert_eq!(back.next_local(1), LEAF_RECORDS * 2);
        assert_eq!(back.get(oid(1, LEAF_RECORDS)).unwrap(), Some(ObjectRecord::cleared()));
        back.insert(oid(1, LEAF_RECORDS * 2), rec(1));
        back.flush(&device, &mut place, 6).unwrap();
        let back = reload(&device, &back, 6);
        assert_eq!((back.count().unwrap(), levels(&back, 1)), (1, Some(1)));
    }

    #[test]
    fn page_runs_newer_than_the_root_are_left_out_at_every_level() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        for local in 0..LEAF_RECORDS * 2 {
            table.insert(oid(1, local), rec(local));
        }
        table.flush(&device, &mut place, 10).unwrap();
        let committed = table.regions().unwrap().root;
        // Nothing commits again: the first leaf takes runs until it moves, its parent a new slot.
        for lsn in 21..30 {
            table.get_mut(oid(1, 3)).unwrap().unwrap().modified_ns = lsn;
            table.flush(&device, &mut place, lsn as u64).unwrap();
        }
        let mut back = ObjectTable::load(&device, &bare_check, &committed, 20).unwrap();
        assert_eq!(back.get(oid(1, 3)).unwrap(), Some(rec(3)));
        assert!(back.origins[&1].radix.has_dropped_runs() && !back.is_dirty());
        back.flush(&device, &mut place, 40).unwrap();
        let back = reload(&device, &back, 40);
        assert!(!back.origins[&1].radix.has_dropped_runs());
        assert_eq!(back.get(oid(1, 3)).unwrap(), Some(rec(3)));
        assert_eq!(back.count().unwrap(), 3_072);
    }

    #[test]
    fn a_flush_that_fails_leaves_the_records_changed_and_the_next_writes_them() {
        let (_dir, device) = fresh_device();
        let mut place = sequential_placer(0);
        let mut table = ObjectTable::new();
        for local in 0..LEAF_RECORDS * 2 {
            table.insert(oid(1, local), rec(local));
        }
        // The leaves find regions, their parent does not.
        let mut no_parent =
            |params: &RegionParams| if params.level > 0 { Err(StorageError::RegionFull { used: 0, size: 0 }) } else { place(params) };
        assert!(table.flush(&device, &mut no_parent, 1).is_err());
        assert!(table.is_dirty() && table.regions().is_none());
        assert_eq!(table.get(oid(1, 9)).unwrap(), Some(rec(9)));
        table.flush(&device, &mut place, 1).unwrap();
        assert_eq!(reload(&device, &table, 1).count().unwrap(), 3_072);
    }

    #[test]
    fn a_node_another_parent_or_origin_should_name_fails_the_load() {
        let (_dir, device) = fresh_device();
        let mut table = ObjectTable::new();
        table.insert(oid(1, 1), rec(1));
        table.flush(&device, &mut sequential_placer(0), 1).unwrap();
        let root = table.origins[&1].radix.root().unwrap().0.clone();
        let resolve = |copy: &mimisbrunnr_storage::BlockRef| Ok((&device, bare_check(copy)?));
        assert!(Radix::open(&resolve, 1, &root, 0, 1).is_ok());
        for (node_id, root_level) in [(2, 0), (1, 1), (1, 5)] {
            let opened = Radix::open(&resolve, node_id, &root, root_level, 1);
            assert!(matches!(opened, Err(MetaError::Storage(StorageError::RegionCorrupt(_)))), "{node_id} {root_level}");
        }
    }
}
